//! Wayland wiring: one `wlr-layer-shell` surface on the OVERLAY layer, fed
//! by a single calloop event loop (PLAN.md §2).
//!
//! M1 scope: the surface is created lazily on `Show` and destroyed on `Hide`
//! (idle RSS ≈ 0). A Unix-socket IPC source feeds show/hide/toggle commands
//! into the core state machine.

use std::error::Error;
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::platform::Key;
use slint::platform::WindowAdapter;
use slint::ComponentHandle;
use smithay_client_toolkit::compositor::{
    CompositorHandler, CompositorState, FrameCallbackData, Region,
};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::calloop::timer::{TimeoutAction, Timer};
use smithay_client_toolkit::reexports::calloop::{
    EventLoop, LoopHandle, LoopSignal, RegistrationToken,
};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::reexports::client::globals::registry_queue_init;
use smithay_client_toolkit::reexports::client::protocol::{wl_output, wl_shm, wl_surface};
use smithay_client_toolkit::reexports::client::{Connection, QueueHandle};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shm::slot::{Buffer, SlotPool};
use smithay_client_toolkit::shm::{Shm, ShmHandler};

use crate::audio;
use crate::core::{self, Command, Event, Mode as CoreMode};
use crate::ipc;
use crate::notify::{self, Change, Notification};
use crate::power;
use crate::wl::platform::{Argb8888, OverlayWindow};
use calloop::generic::Generic;
use calloop::{Interest, Mode, PostAction};

/// Guard against *premature surface teardown*: the toast slides over 15 steps
/// (≈250 ms at 60 Hz) and the surface must not be destroyed until the final
/// frame has been committed. A calloop timer advances the position and forces
/// a buffer commit every step, so neither Slint's animation clock nor sparse
/// `wl_surface.frame` callbacks can collapse the motion into one jump.
const TOAST_SLIDE_STEPS: u32 = 15;
const TOAST_SLIDE_STEP: Duration = Duration::from_millis(16);
/// Safety net for a surface that never becomes configurable.
const TOAST_SLIDE_FALLBACK: Duration = Duration::from_millis(2000);
/// Defer the cue until the surface is shown and the entrance has painted.
/// Audio player startup must never delay the toast's appearance.
const NOTIFICATION_SOUND_DELAY: Duration = Duration::from_millis(80);

/// What to do when a slide finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToastSlideEnd {
    /// Just stop at the final position (used by the entrance slide).
    None,
    /// Hide the surface after the card has left the screen.
    HideSurface,
    /// Present the notification already promoted in `Center`. This gives every
    /// queued item its own exit and entrance animation.
    PromoteNext,
}

/// One in-flight toast slide. `from`/`to` are positions in 0..=1 where 0 is
/// fully on-screen and 1 is fully off the right edge.
struct ToastSlide {
    from: f32,
    to: f32,
    /// How many steps have been committed since the slide started.
    step: u32,
    /// Wall-clock deadline guard; the visual steps are timer-driven.
    started: Instant,
    /// Completion action, applied on the last committed frame.
    end: ToastSlideEnd,
}

pub struct App {
    // sctk state. Kept alive for M1, which destroys and recreates the
    // surface on hide/show (PLAN.md §2).
    _compositor: CompositorState,
    /// Kept for M1, which destroys and recreates the surface on hide/show.
    _layer_shell: LayerShell,
    shm: Shm,
    registry_state: RegistryState,
    /// Needed because `wl_surface` events carry `wl_output` enter/leave;
    /// output hotplug handling arrives in M2 (PLAN.md).
    output_state: OutputState,
    /// Configuration loaded from disk (M5).
    config: crate::config::Config,
    /// The output the visible surface was last seen on (`surface_enter`).
    /// Used to answer "how big is the screen?" with the output the overlay
    /// is actually displayed on.
    active_output: Option<wl_output::WlOutput>,
    /// Size last requested from the compositor via `set_size`. The
    /// configure fallback ("your requested size wins") uses exactly this.
    requested_size: (u32, u32),

    /// `None` when hidden (surface + buffers freed for ~0% CPU / minimal RSS).
    layer: Option<LayerSurface>,
    pool: Option<SlotPool>,
    buffer: Option<Buffer>,

    /// Slint component, kept alive across show/hide cycles. `None` only
    /// transiently during construction.
    ui: Option<crate::Overlay>,
    /// The Slint window adapter (shared with the platform).
    window: Rc<OverlayWindow>,
    /// Set once the compositor has configured the surface; drawing before
    /// that has no buffer size to work with.
    configured: bool,
    /// A `wl_surface.frame` request is in flight; it clears when the
    /// callback fires. Prevents piling up callbacks.
    frame_pending: bool,

    qh: QueueHandle<App>,
    loop_handle: LoopHandle<'static, App>,
    /// calloop source for Slint's timers (`duration_until_next_timer_update`).
    timer: Option<RegistrationToken>,
    signal: LoopSignal,
    /// calloop registration token for the IPC socket source.
    ipc_token: Option<RegistrationToken>,
    /// calloop registration token for the inotify gamepad hotplug source.
    pad_hotplug: Option<RegistrationToken>,
    /// Fallback polling timer used when inotify is unavailable.
    pad_timer: Option<RegistrationToken>,
    /// calloop registration token for the once-per-second clock refresh.
    clock_timer: Option<RegistrationToken>,
    /// Gamepad manager (M2). Enumerates /dev/input, opens gamepads, dispatches
    /// pad events into the core state machine.
    pad_manager: crate::pad::PadManager,
    /// Compiled-in overlay modules (M4). Gated by Cargo features.
    modules: crate::modules::ModuleRegistry,
    /// The platform-independent state machine (PLAN.md §1).
    state: core::State,
    /// Index of the currently focused bottom-bar button
    /// (0 = home, 1 = speaker/volume, 2 = power, 3 = close).
    /// Reset to 0 whenever the overlay is shown.
    focused_button: u8,
    /// Whether the speaker/volume submenu is open.
    speaker_submenu_open: bool,
    /// Volume level 0..=100 shown in the submenu slider (synced to the OS).
    volume_level: i32,
    /// Mute state of the default sink, mirrored from `wpctl`.
    volume_muted: bool,
    /// Speaker submenu row: 0 = slider, 1 = mute button.
    volume_focus: i32,
    /// Whether the power submenu is open.
    power_submenu_open: bool,
    /// Selected power entry: 0 = shutdown, 1 = reboot.
    power_selection: i32,
    /// Visible + pending notifications (docs/notifications.md §3).
    notifications: notify::Center,
    /// Best-effort audible cue when a toast is presented.
    sound: audio::NotificationSound,
    /// calloop timer registration for the visible notification's expiry.
    notify_timer: Option<RegistrationToken>,
    /// Generation guard so a stale timer callback cannot expire a newer toast.
    notify_generation: u64,
    /// True while the toast card is logically on screen.
    toast_visible: bool,
    /// Guards the one-shot reveal timers and in-flight slides against a
    /// replacement.
    toast_generation: u64,
    /// Current slide position: 0 = on-screen, 1 = off-screen right.
    toast_progress: f32,
    /// The in-flight slide, if any.
    toast_slide: Option<ToastSlide>,
    /// calloop repeating timer that advances and commits `toast_progress`.
    toast_slide_timer: Option<RegistrationToken>,
    /// Deferred notification cue, so audio startup cannot delay the slide.
    sound_timer: Option<RegistrationToken>,
    /// Invalidates deferred cues without being touched by slide generation.
    sound_generation: u64,
    /// The surface was created for a menu show and has not run its entrance
    /// animation yet.
    menu_entrance_pending: bool,
}

/// Connect, bind protocols, install the Slint platform, bind the IPC socket
/// and run the single event loop. Starts in Hidden state (no surface).
pub fn run() -> Result<(), Box<dyn Error>> {
    let mut event_loop: EventLoop<'static, App> = EventLoop::try_new()?;
    let loop_handle = event_loop.handle();
    let signal = event_loop.get_signal();

    // Fall back to the standard socket name when WAYLAND_DISPLAY is unset or
    // empty (e.g. started from systemd/SSH without the session environment).
    if std::env::var_os("WAYLAND_DISPLAY").is_none_or(|v| v.is_empty()) {
        std::env::set_var("WAYLAND_DISPLAY", "wayland-0");
    }
    let conn = Connection::connect_to_env()?;
    let (globals, event_queue) = registry_queue_init::<App>(&conn)?;
    let qh = event_queue.handle();
    WaylandSource::new(conn.clone(), event_queue).insert(loop_handle.clone())?;

    let compositor = CompositorState::bind(&globals, &qh)
        .map_err(|e| format!("wl_compositor unavailable: {e}"))?;
    let layer_shell = LayerShell::bind(&globals, &qh)
        .map_err(|e| format!("zwlr_layer_shell_v1 unavailable: {e}"))?;
    let shm = Shm::bind(&globals, &qh).map_err(|e| format!("wl_shm unavailable: {e}"))?;
    let output_state = OutputState::new(&globals, &qh);

    // --- Slint: embedded font, custom platform, component ----------------
    let window = crate::wl::platform::install()?;
    // Do NOT show yet: we start Hidden. `show()` is called on first Show.
    let ui = Some(crate::Overlay::new()?);

    // --- IPC socket ------------------------------------------------------
    let listener = ipc::bind_socket()?;
    // Non-blocking so accept() in the calloop callback never blocks.
    listener.set_nonblocking(true)?;

    let config = crate::config::load().unwrap_or_default();
    let requested_size = (config.panel.width, config.panel.height);
    let mut app = App {
        _compositor: compositor,
        _layer_shell: layer_shell,
        shm,
        registry_state: RegistryState::new(&globals),
        output_state,
        config,
        active_output: None,
        requested_size,
        layer: None,
        pool: None,
        buffer: None,
        ui,
        window,
        configured: false,
        frame_pending: false,
        qh: qh.clone(),
        loop_handle: loop_handle.clone(),
        timer: None,
        signal,
        ipc_token: None,
        pad_hotplug: None,
        pad_timer: None,
        clock_timer: None,
        pad_manager: crate::pad::PadManager::new(),
        modules: crate::modules::ModuleRegistry::new(),
        state: core::State::new(),
        focused_button: 0,
        speaker_submenu_open: false,
        volume_level: 50,
        volume_muted: false,
        volume_focus: 0,
        power_submenu_open: false,
        power_selection: 0,
        notifications: notify::Center::new(),
        sound: audio::NotificationSound::new(),
        notify_timer: None,
        notify_generation: 0,
        toast_visible: false,
        toast_generation: 0,
        toast_progress: 1.0,
        toast_slide: None,
        toast_slide_timer: None,
        sound_timer: None,
        sound_generation: 0,
        menu_entrance_pending: false,
    };

    app.sync_slint_timer();

    // --- Register compiled-in modules (M4) -------------------------------
    #[cfg(feature = "mod-menu")]
    crate::modules::register_modules(&mut app.modules);

    // --- IPC source: accept connections, read lines, dispatch commands -----
    let ipc_token = loop_handle.insert_source(
        Generic::new(listener, Interest::READ, Mode::Level),
        move |_readiness, listener, app: &mut App| {
            // Accept all pending connections (non-blocking listener).
            loop {
                match listener.accept() {
                    Ok((stream, _addr)) => {
                        if let Err(e) = ipc::handle_client(stream, app) {
                            eprintln!("overlayd: ipc client error: {e}");
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => {
                        eprintln!("overlayd: ipc accept error: {e}");
                        break;
                    }
                }
            }
            Ok(PostAction::Continue)
        },
    )?;
    app.ipc_token = Some(ipc_token);

    // --- Gamepad enumeration + hotplug (M2) -----------------------------
    // Install the inotify watch first so a pad appearing between watch setup
    // and the initial enumeration is not missed.
    match crate::pad::PadManager::watch_hotplug(&loop_handle) {
        Ok(token) => app.pad_hotplug = Some(token),
        Err(e) => {
            // inotify can be unavailable in restricted environments; keep
            // hotplug working with a low-frequency re-enumeration instead.
            eprintln!(
                "[overlayd] pad: inotify hotplug unavailable ({e}); falling back to 2s polling"
            );
            let pad_timer = loop_handle.insert_source(
                Timer::from_duration(std::time::Duration::from_secs(2)),
                move |_, _, app: &mut App| {
                    let opened = app.pad_manager.enumerate(&app.loop_handle);
                    if !opened.is_empty() {
                        eprintln!("[overlayd] pad: {} gamepad(s) opened", opened.len());
                    }
                    TimeoutAction::ToDuration(std::time::Duration::from_secs(2))
                },
            )?;
            app.pad_timer = Some(pad_timer);
        }
    }

    let opened = app.pad_manager.enumerate(&loop_handle);
    if !opened.is_empty() {
        eprintln!("[overlayd] pad: {} gamepad(s) opened", opened.len());
    }

    // Wall-clock timer: poll once per second so the top-right clock rolls
    // over promptly at the minute boundary. update_clock() only redraws when
    // the rendered text actually changes.
    let clock_timer = loop_handle.insert_source(
        Timer::from_duration(Duration::from_secs(1)),
        move |_, _, app: &mut App| {
            app.update_clock();
            TimeoutAction::ToDuration(Duration::from_secs(1))
        },
    )?;
    app.clock_timer = Some(clock_timer);

    event_loop.run(None, &mut app, |_| {})?;

    // Cleanup: remove socket file on shutdown.
    let _ = ipc::cleanup_socket();
    Ok(())
}

impl App {
    /// Handle an IPC message: route menu changes to the core state machine,
    /// notifications through the queue, and platform-level actions directly.
    ///
    /// Returns `Err` only when a notification was accepted by the queue but
    /// could not be given a working expiry timer; the caller then responds
    /// `err ...` (docs/notifications.md §7).
    pub(crate) fn handle_ipc(&mut self, msg: ipc::IpcMsg) -> Result<(), String> {
        match msg {
            ipc::IpcMsg::ShowMenu => {
                self.modules.activate("menu");
                self.dispatch_core(Event::Show(core::Mode::Interactive));
            }
            ipc::IpcMsg::ShowHud => {
                self.dispatch_core(Event::Show(core::Mode::Hud));
            }
            ipc::IpcMsg::Hide => {
                // Explicit hide clears notifications and the menu.
                self.hide_overlay();
            }
            ipc::IpcMsg::Toggle => {
                // Toggle from a toast-only Hidden state may open the menu
                // again; make sure its module is active before applying it.
                let opening = self.state.mode() == core::Mode::Hidden;
                if opening && self.state.last_visible() == core::Mode::Interactive {
                    self.modules.activate("menu");
                }
                self.dispatch_core(Event::Toggle);
                if !opening {
                    self.modules.deactivate();
                }
            }
            ipc::IpcMsg::Notify(notification) => {
                self.push_notification(notification)?;
            }
            ipc::IpcMsg::Quit => {
                self.signal.stop();
            }
        }
        Ok(())
    }

    /// Gamepad Guide button: toggle the interactive menu.
    ///
    /// This deliberately does not use `Event::Toggle`, which restores
    /// `last_visible` (possibly passive `Hud`). A gamepad summon must always
    /// reach `Interactive` so `apply_menu()` takes the EVIOCGRAB.
    pub(crate) fn handle_gamepad_summon(&mut self) {
        match gamepad_summon_event(self.state.mode()) {
            Event::Show(CoreMode::Interactive) => {
                self.modules.activate("menu");
                self.dispatch_core(Event::Show(CoreMode::Interactive));
            }
            Event::Hide => self.hide_menu(),
            _ => unreachable!("gamepad_summon_event only returns Show/Hide"),
        }
    }

    /// Handle a normalized pad event: route through active module first (M4),
    /// then to the core state machine. When in Interactive mode and a module
    /// is active, the module gets first crack at the event.
    pub(crate) fn handle_pad_event(&mut self, ev: core::Event) {
        let is_interactive = self.state.mode() == core::Mode::Interactive;

        // Give the active module first crack at pad events when Interactive.
        if is_interactive {
            if let core::Event::Pad(_pad) = &ev {
                if let Some(module) = self.modules.active_module() {
                    let (handled, cmd) = module.on_event(&ev);
                    if handled == crate::modules::Handled::Yes {
                        self.execute_module_command(cmd);
                        return; // module consumed the event
                    }
                }
            }
        }

        // Gamepad navigation of the bottom bar buttons when the overlay is visible.
        // The D-pad hat (ABS_HAT0X, 0x10) and the left analog stick X axis
        // (ABS_X, 0x00) both move focus left/right; BTN_SOUTH activates.
        let is_visible = self.state.mode() != core::Mode::Hidden;
        if is_visible {
            if let core::Event::Pad(pad) = &ev {
                match pad.kind {
                    core::PadEventKind::AxisMoved(code, value) => {
                        // Power submenu: up/down moves the selection between
                        // "Shutdown" and "Reboot". ABS_HAT0Y (0x11) is already
                        // -1/0/1; ABS_Y (0x01) is normalized and needs the dead
                        // zone.
                        if self.power_submenu_open && (code == 0x11 || code == 0x01) {
                            let dir = if code == 0x01 {
                                analog_direction(value)
                            } else {
                                value
                            };
                            if let Some(pressed) =
                                self.pad_manager
                                    .check_axis_transition(pad.device_index, code, dir)
                            {
                                if pressed && dir != 0 {
                                    self.power_selection = if dir < 0 { 0 } else { 1 };
                                    let _ = self
                                        .ui
                                        .as_ref()
                                        .map(|u| u.set_power_selection(self.power_selection));
                                    self.request_frame_if_dirty();
                                }
                            }
                            return; // consumed while the power submenu is open
                        }
                        // Speaker submenu: up/down switches between the slider
                        // and the mute button (left/right still adjusts volume
                        // while the slider has focus).
                        if self.speaker_submenu_open && (code == 0x11 || code == 0x01) {
                            let dir = if code == 0x01 {
                                analog_direction(value)
                            } else {
                                value
                            };
                            if let Some(pressed) =
                                self.pad_manager
                                    .check_axis_transition(pad.device_index, code, dir)
                            {
                                if pressed && dir != 0 {
                                    self.volume_focus = if dir < 0 { 0 } else { 1 };
                                    let _ = self
                                        .ui
                                        .as_ref()
                                        .map(|u| u.set_volume_focus(self.volume_focus));
                                    self.request_frame_if_dirty();
                                }
                            }
                            return; // consumed while the speaker submenu is open
                        }
                        if code == 0x10 || code == 0x00 {
                            // Hat values are already -1/0/1; the analog stick
                            // is normalized to -127..=127 and needs a dead zone
                            // so resting jitter does not scroll the bar.
                            let dir = if code == 0x00 {
                                analog_direction(value)
                            } else {
                                value
                            };
                            if let Some(pressed) =
                                self.pad_manager
                                    .check_axis_transition(pad.device_index, code, dir)
                            {
                                if pressed {
                                    // The power submenu only uses up/down; swallow
                                    // left/right so focus (and the popup) stays put.
                                    if self.power_submenu_open {
                                        self.request_frame_if_dirty();
                                        return; // consumed
                                    }
                                    // When the speaker submenu is open, left/right
                                    // adjusts the volume slider while it has focus;
                                    // with the mute button focused it is consumed
                                    // so the bottom bar does not move.
                                    if self.speaker_submenu_open {
                                        if self.volume_focus == 0 {
                                            let step = 10;
                                            let new_level = if dir < 0 {
                                                self.volume_level.saturating_sub(step)
                                            } else {
                                                self.volume_level.saturating_add(step).min(100)
                                            };
                                            if new_level != self.volume_level {
                                                // Clamp to 0..=100 so the slider never
                                                // renders off-track (negative or >100).
                                                let level = new_level.clamp(0, 100);
                                                self.volume_level = level;
                                                let _ = self
                                                    .ui
                                                    .as_ref()
                                                    .map(|u| u.set_volume_level(level));
                                                // Persist to the OS.
                                                audio::set_volume(level);
                                            }
                                        }
                                        self.request_frame_if_dirty();
                                        return; // consumed by the speaker submenu
                                    }

                                    if dir < 0 {
                                        // Left: previous button (wrap around).
                                        self.focused_button = if self.focused_button == 0 {
                                            3
                                        } else {
                                            self.focused_button - 1
                                        };
                                    } else {
                                        // Right: next button (wrap around).
                                        self.focused_button = (self.focused_button + 1) % 4;
                                    }
                                    let _ = self
                                        .ui
                                        .as_ref()
                                        .map(|u| u.set_focused_button(self.focused_button as i32));
                                    self.request_frame_if_dirty();
                                    return; // consumed for navigation
                                }
                            }
                        }
                    }
                    core::PadEventKind::ButtonPressed(0x130)
                        if self.focused_button == 2 && self.power_submenu_open =>
                    {
                        // Power submenu open: confirm the selected action.
                        let action = if self.power_selection == 0 {
                            power::Action::Shutdown
                        } else {
                            power::Action::Reboot
                        };
                        self.power_submenu_open = false;
                        let _ = self.ui.as_ref().map(|u| u.set_power_submenu_open(false));
                        power::perform(action);
                        self.hide_menu();
                        return; // consumed
                    }
                    core::PadEventKind::ButtonPressed(code)
                        if (code == 0x131 || code == 0x134)
                            && (self.power_submenu_open || self.speaker_submenu_open) =>
                    {
                        // BTN_EAST (B, 0x131; some pads report BTN_WEST/Y,
                        // 0x134) cancels an open submenu without acting.
                        self.power_submenu_open = false;
                        self.speaker_submenu_open = false;
                        self.volume_focus = 0;
                        if let Some(ui) = self.ui.as_ref() {
                            let _ = ui.set_power_submenu_open(false);
                            let _ = ui.set_speaker_submenu_open(false);
                            let _ = ui.set_volume_focus(0);
                        }
                        self.request_frame_if_dirty();
                        return; // consumed
                    }
                    core::PadEventKind::ButtonPressed(0x130) if self.focused_button == 3 => {
                        // Close button: hide the menu, keep any active toast.
                        self.hide_menu();
                        return; // consumed
                    }
                    core::PadEventKind::ButtonPressed(0x130)
                        if self.speaker_submenu_open && self.volume_focus == 1 =>
                    {
                        // Mute button focused: toggle the sink's mute state.
                        if let Some(muted) = audio::toggle_mute() {
                            self.volume_muted = muted;
                            let _ = self.ui.as_ref().map(|u| u.set_volume_muted(muted));
                        }
                        self.request_frame_if_dirty();
                        return; // consumed by the mute button
                    }
                    core::PadEventKind::ButtonPressed(0x130) if self.focused_button == 1 => {
                        // Speaker/volume button: toggle the submenu.
                        self.speaker_submenu_open = !self.speaker_submenu_open;
                        let _ = self
                            .ui
                            .as_ref()
                            .map(|u| u.set_speaker_submenu_open(self.speaker_submenu_open));
                        // When opening, reflect the real OS state and start on
                        // the slider row.
                        if self.speaker_submenu_open {
                            self.volume_focus = 0;
                            let _ = self.ui.as_ref().map(|u| u.set_volume_focus(0));
                            if let Some(level) = audio::get_volume() {
                                let level = level.clamp(0, 100);
                                self.volume_level = level;
                                let _ = self.ui.as_ref().map(|u| u.set_volume_level(level));
                            }
                            if let Some(muted) = audio::is_muted() {
                                self.volume_muted = muted;
                                let _ = self.ui.as_ref().map(|u| u.set_volume_muted(muted));
                            }
                        }
                        self.request_frame_if_dirty();
                        return; // consumed
                    }
                    core::PadEventKind::ButtonPressed(0x130) if self.focused_button == 2 => {
                        // Power button: open the submenu, starting on Shutdown.
                        self.power_submenu_open = true;
                        self.power_selection = 0;
                        if let Some(ui) = self.ui.as_ref() {
                            let _ = ui.set_power_submenu_open(true);
                            let _ = ui.set_power_selection(0);
                        }
                        self.request_frame_if_dirty();
                        return; // consumed
                    }
                    core::PadEventKind::ButtonPressed(0x130) => {
                        // BTN_SOUTH on non-close button: consumed, no action.
                        return; // consumed
                    }
                    _ => {}
                }
            }
        }

        // Translate pad events to Slint key events when Interactive.
        if is_interactive {
            if let core::Event::Pad(pad) = &ev {
                match pad.kind {
                    core::PadEventKind::ButtonPressed(code)
                    | core::PadEventKind::ButtonReleased(code) => {
                        let pressed = matches!(pad.kind, core::PadEventKind::ButtonPressed(_));
                        self.translate_button(code, pressed);
                    }
                    core::PadEventKind::AxisMoved(code, value) => {
                        self.translate_axis(code, value, pad.device_index);
                    }
                }
            }
        }

        self.dispatch_core(ev);
    }

    /// Execute a command returned by a module.
    fn execute_module_command(&mut self, cmd: crate::modules::ModuleCommand) {
        match cmd {
            crate::modules::ModuleCommand::SwitchTo(id) => {
                self.switch_module(id);
            }
            crate::modules::ModuleCommand::Hide => {
                // Closing the menu must not dismiss a visible notification.
                self.hide_menu();
            }
            crate::modules::ModuleCommand::None => {}
        }
    }

    /// Translate an evdev button code to a Slint key event.
    fn translate_button(&self, code: u16, pressed: bool) {
        let key = match code {
            // Xbox/PlayStation cross button → Return (activate)
            0x130 => Key::Return, // BTN_SOUTH
            // Circle/B → Escape (back). 0x131 = BTN_EAST/B; 0x134 is kept for
            // pads that report the back button as BTN_WEST/Y.
            0x131 | 0x134 => Key::Escape,
            // Start → Return
            0x13b => Key::Return, // BTN_START
            _ => return,
        };
        self.window.dispatch_key(key, pressed);
    }

    /// Translate an evdev absolute axis to directional key events.
    fn translate_axis(&mut self, code: u16, value: i8, device_index: u8) {
        let (key, _active) = match code {
            0x10 => {
                // ABS_HAT0X
                if value < 0 {
                    (Key::LeftArrow, true)
                } else if value > 0 {
                    (Key::RightArrow, true)
                } else {
                    (Key::LeftArrow, false)
                }
            }
            0x11 => {
                // ABS_HAT0Y
                if value < 0 {
                    (Key::UpArrow, true)
                } else if value > 0 {
                    (Key::DownArrow, true)
                } else {
                    (Key::UpArrow, false)
                }
            }
            _ => return,
        };
        // Only send press/release on state transitions.
        if let Some(pressed) = self
            .pad_manager
            .check_axis_transition(device_index, code, value)
        {
            if pressed {
                self.window.dispatch_key(key, true);
            } else {
                self.window.dispatch_key(key, false);
            }
        }
    }

    pub(crate) fn pad_manager_mut(&mut self) -> &mut crate::pad::PadManager {
        &mut self.pad_manager
    }

    /// Cloneable handle to the event loop, used by pad hotplug callbacks that
    /// must add/remove sources while borrowing the pad manager.
    pub(crate) fn loop_handle(&self) -> &LoopHandle<'static, App> {
        &self.loop_handle
    }

    /// Switch to a module by ID. Used by Ctx from Module::on_event.
    pub(crate) fn switch_module(&mut self, id: &str) {
        if !self.modules.activate(id) {
            return;
        }
        if self.state.mode() != core::Mode::Interactive {
            self.dispatch_core(Event::Show(core::Mode::Interactive));
        } else {
            // The surface is already up; refresh menu state for the new module.
            self.apply_menu(core::Mode::Interactive);
        }
    }

    /// Hide the menu while leaving notifications untouched. Used by the close
    /// button, module `Hide`, and power confirmation.
    pub(crate) fn hide_menu(&mut self) {
        self.modules.deactivate();
        self.dispatch_core(Event::Hide);
    }

    /// Explicit hide (IPC `hide`): clear the queue and hide the menu.
    pub(crate) fn hide_overlay(&mut self) {
        self.clear_notifications();
        self.modules.deactivate();
        self.dispatch_core(Event::Hide);
    }

    /// Feed one event to the core state machine and execute the commands it
    /// returns. Commands are ordered ShowSurface, ApplyMenu, HideSurface.
    fn dispatch_core(&mut self, ev: core::Event) {
        for cmd in self.state.handle(&ev) {
            match cmd {
                Command::ShowSurface => {
                    if let Err(e) = self.ensure_surface() {
                        eprintln!("overlayd: surface: {e}");
                    }
                }
                Command::HideSurface => {
                    self.destroy_surface();
                }
                Command::ApplyMenu(mode) => {
                    self.apply_menu(mode);
                }
            }
        }
    }

    /// Size of the output the overlay is (or will be) shown on, in logical
    /// pixels. Prefers the output the surface has actually entered; falls
    /// back to the first output the compositor advertised.
    fn current_output_size(&self) -> Option<(u32, u32)> {
        let output = self
            .active_output
            .clone()
            .or_else(|| self.output_state.outputs().next())?;
        self.output_size(&output)
    }

    /// One output's size: xdg-output's `logical_size` when the compositor
    /// provides it, otherwise the current mode corrected for transform and
    /// scale factor. Queried on every show so a resolution change made while
    /// the overlay was hidden is picked up (PLAN.md fullscreen requirement).
    fn output_size(&self, output: &wl_output::WlOutput) -> Option<(u32, u32)> {
        let info = self.output_state.info(output)?;
        if let Some((w, h)) = info.logical_size {
            if w > 0 && h > 0 {
                return Some((w as u32, h as u32));
            }
        }
        let mode = info
            .modes
            .iter()
            .find(|m| m.current)
            .or_else(|| info.modes.first())?;
        Some(logical_size_from_mode(
            mode.dimensions,
            info.transform,
            info.scale_factor,
        ))
    }

    /// Re-query the target output's size and resize the visible surface if
    /// it changed (resolution switch while the overlay is already up).
    fn refit_surface(&mut self) {
        if self.layer.is_none() {
            return; // Hidden: the next ensure_surface() re-queries anyway.
        }
        let Some(size) = self.current_output_size() else {
            return;
        };
        if size == self.requested_size {
            return;
        }
        self.requested_size = size;
        let layer = self.layer.as_ref().expect("layer");
        layer.set_size(size.0, size.1);
        layer.commit();
    }

    /// Create the Wayland layer surface if missing and mark Slint visible.
    /// The actual render happens on the next `configure` callback.
    fn ensure_surface(&mut self) -> Result<(), Box<dyn Error>> {
        if self.layer.is_some() {
            return Ok(());
        }

        // The surface is shared by the menu and the toast. `menu_visible`
        // decides whether menu chrome paints; a toast-only surface must stay
        // transparent apart from the card.
        let menu = self.state.mode() != CoreMode::Hidden;
        self.menu_entrance_pending = menu;
        if let Some(ui) = self.ui.as_ref() {
            ui.set_menu_visible(menu);
            if menu {
                ui.set_show_animation(false);
            }
        }

        // Keep the Slint component alive while visible.
        self.ui
            .as_ref()
            .expect("ui component")
            .window()
            .show()
            .map_err(|e| format!("slint show: {e}"))?;

        // Make sure the clock is current the moment the overlay appears.
        self.update_clock();

        // --- create the overlay surface ---------------------------------
        // Query the screen size right now (not from config): the user may
        // have changed resolution while the overlay was hidden.
        let size = self
            .current_output_size()
            .unwrap_or((self.config.panel.width, self.config.panel.height));
        self.requested_size = size;
        let surface = self._compositor.create_surface(&self.qh);
        let layer = self._layer_shell.create_layer_surface(
            &self.qh,
            surface,
            Layer::Overlay,
            Some("overlayd"),
            None,
        );
        layer.set_anchor(Anchor::TOP | Anchor::LEFT);
        layer.set_size(size.0, size.1);
        // Passive surface: no keyboard focus and an empty input region so
        // pointer/touch events pass through to the app below. Never replace
        // the empty region with `None` (that means the whole surface).
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        let input_region = Region::new(&self._compositor).map_err(|e| format!("region: {e}"))?;
        layer.set_input_region(Some(input_region.wl_region()));
        drop(input_region);
        layer.commit();

        self.layer = Some(layer);
        self.request_frame_if_dirty();
        Ok(())
    }

    /// Apply menu chrome for `mode`: focus/submenu state, clock, entrance
    /// animation and pad grabbing. Never touches notification state or its
    /// timer.
    fn apply_menu(&mut self, mode: CoreMode) {
        let menu = mode != CoreMode::Hidden;

        if let Some(ui) = self.ui.as_ref() {
            ui.set_menu_visible(menu);
        }

        if menu {
            self.reset_menu_state();
            self.update_clock();

            if self.menu_entrance_pending {
                self.menu_entrance_pending = false;
                // Start the bottom bar off-screen and flip the flag after the
                // first frame so Slint actually animates the entrance.
                if let Some(ui) = self.ui.as_ref() {
                    ui.set_show_animation(false);
                }
                let _ = self.loop_handle.insert_source(
                    Timer::from_duration(Duration::from_millis(50)),
                    move |_, _, app: &mut App| {
                        let _ = app.ui.as_ref().map(|u| u.set_show_animation(true));
                        app.slint_tick();
                        TimeoutAction::Drop
                    },
                );
            } else if let Some(ui) = self.ui.as_ref() {
                // Surface already exists (e.g. toast-only, or Hud -> Interactive):
                // show the bar without the deferred flip.
                ui.set_show_animation(true);
            }

            // Grab only for the interactive menu; Hud and toast-only surfaces
            // must leave gamepad input with the game.
            if mode == CoreMode::Interactive {
                if let Err(e) = self.pad_manager.grab_all() {
                    eprintln!("overlayd: pad: grab failed: {e}");
                }
            } else {
                self.pad_manager.ungrab_all();
            }
        } else {
            self.reset_menu_state();
            self.pad_manager.ungrab_all();
            if let Some(ui) = self.ui.as_ref() {
                ui.set_show_animation(false);
            }
        }

        self.request_frame_if_dirty();
    }

    /// Reset transient menu state so the next show starts clean.
    fn reset_menu_state(&mut self) {
        self.focused_button = 0;
        self.speaker_submenu_open = false;
        self.volume_focus = 0;
        self.power_submenu_open = false;
        self.power_selection = 0;
        if let Some(ui) = self.ui.as_ref() {
            let _ = ui.set_focused_button(0);
            let _ = ui.set_speaker_submenu_open(false);
            let _ = ui.set_volume_focus(0);
            let _ = ui.set_power_submenu_open(false);
            let _ = ui.set_power_selection(0);
        }
    }

    /// Destroy the Wayland surface and free shm buffers (~0% CPU, minimal
    /// RSS while hidden, PLAN.md §1). Notification data/props are untouched;
    /// callers clear the toast first.
    fn destroy_surface(&mut self) {
        self.layer = None;
        self.pool = None;
        self.buffer = None;
        self.configured = false;
        self.frame_pending = false;
        self.menu_entrance_pending = false;
        // Release Slint's extra strong reference on the component.
        if let Some(ui) = self.ui.as_ref() {
            let _ = ui.window().hide();
            // Reset so the next show re-runs the entrance animation.
            let _ = ui.set_show_animation(false);
        }
    }

    // --- notifications ---------------------------------------------------

    /// Accept a validated notification: update the queue and the visible card,
    /// then arm its expiry timer. Returns `Err` when the timer could not be
    /// registered, in which case the failure policy has already cleared the
    /// queue (docs/notifications.md §5).
    fn push_notification(&mut self, notification: Notification) -> Result<(), String> {
        match self.notifications.push(notification) {
            Change::Activated | Change::ReplacedCurrent => {
                let current = self
                    .notifications
                    .current()
                    .cloned()
                    .expect("push leaves a current notification");
                self.present_notification(&current);

                // The first activation also has to make the surface exist.
                // `NotificationVisible(true)` is idempotent when already true.
                self.dispatch_core(Event::NotificationVisible(true));

                if let Err(e) = self.restart_notify_timer(current.duration) {
                    self.notify_timer_failed(&e);
                    return Err(format!("timer unavailable: {e}"));
                }
            }
            Change::ReplacedPending | Change::Queued | Change::QueuedDroppedOldest => {}
        }
        Ok(())
    }

    /// Write a slide position without scheduling a redraw. The slide timer
    /// commits immediately after calling this, so a normal `request_redraw`
    /// would only add a redundant (and frame-callback-gated) draw.
    fn write_toast_progress(&mut self, progress: f32) {
        self.toast_progress = progress;
        if let Some(ui) = self.ui.as_ref() {
            ui.set_toast_slide(progress);
        }
    }

    /// Push a new slide position into Slint and request a normal redraw.
    fn set_toast_progress(&mut self, progress: f32) {
        self.write_toast_progress(progress);
        self.request_frame_if_dirty();
    }

    /// Stop any in-flight slide and its timer. A new notification calls this
    /// so a mid-exit replacement slides back in from its current position.
    fn cancel_toast_slide(&mut self) {
        if let Some(token) = self.toast_slide_timer.take() {
            self.loop_handle.remove(token);
        }
        self.toast_slide = None;
        self.toast_generation = self.toast_generation.wrapping_add(1);
    }

    /// Cancel a cue that has not fired yet, so rapid replacements beep once.
    fn cancel_notification_sound(&mut self) {
        if let Some(token) = self.sound_timer.take() {
            self.loop_handle.remove(token);
        }
    }

    /// Schedule the cue on a later event-loop turn. By the time it fires the
    /// surface exists and the first slide frame has been committed, so even a
    /// slow audio-server connection cannot hold up the toast's appearance.
    fn schedule_notification_sound(&mut self) {
        self.cancel_notification_sound();
        let generation = self.sound_generation;
        match self.loop_handle.insert_source(
            Timer::from_duration(NOTIFICATION_SOUND_DELAY),
            move |_, _, app: &mut App| {
                app.sound_timer = None;
                if app.sound_generation == generation {
                    app.sound.play();
                }
                TimeoutAction::Drop
            },
        ) {
            Ok(token) => self.sound_timer = Some(token),
            Err(e) => {
                eprintln!("overlayd: sound timer unavailable: {e}; playing cue now");
                self.sound.play();
            }
        }
    }

    /// Start a slide to `to` (0 = on-screen, 1 = off-screen). A calloop timer
    /// writes an explicit position and commits a fresh buffer every 16 ms, so
    /// the motion does not depend on Slint's animation clock or on
    /// `wl_surface.frame` callbacks. `end` is applied on the final frame.
    fn start_toast_slide(&mut self, to: f32, end: ToastSlideEnd) {
        self.cancel_toast_slide();
        let generation = self.toast_generation;
        if std::env::var_os("OVERLAYD_DEBUG").is_some() {
            eprintln!("overlayd: toast slide started to={to:.3} end={end:?}");
        }
        self.toast_slide = Some(ToastSlide {
            from: self.toast_progress,
            to,
            step: 0,
            started: Instant::now(),
            end,
        });
        let inserted = self.loop_handle.insert_source(
            Timer::from_duration(TOAST_SLIDE_STEP),
            move |_, _, app: &mut App| app.tick_toast_slide(generation),
        );
        match inserted {
            Ok(token) => self.toast_slide_timer = Some(token),
            Err(e) => {
                eprintln!("overlayd: toast slide timer unavailable: {e}");
                self.write_toast_progress(to);
                if let Err(e) = self.commit_slide_frame() {
                    eprintln!("overlayd: slide draw failed: {e}");
                }
                self.toast_slide = None;
                self.complete_toast_slide(end);
            }
        }
    }

    /// One timer step of the slide. Cubic ease-out for the entrance and cubic
    /// ease-in for the exit make the two directions exact time reverses. The
    /// new position is committed immediately instead of waiting for a frame
    /// callback, which is what KWin was starving.
    fn tick_toast_slide(&mut self, generation: u64) -> TimeoutAction {
        if self.toast_generation != generation {
            self.toast_slide = None;
            self.toast_slide_timer = None;
            return TimeoutAction::Drop;
        }
        let Some(slide) = self.toast_slide.as_ref() else {
            self.toast_slide_timer = None;
            return TimeoutAction::Drop;
        };
        let (from, to, step, started, end) =
            (slide.from, slide.to, slide.step, slide.started, slide.end);

        // Bounded safety net: if the surface never becomes configurable, do
        // not leave a toast-owned surface around forever.
        if started.elapsed() >= TOAST_SLIDE_FALLBACK {
            self.write_toast_progress(to);
            if let Err(e) = self.commit_slide_frame() {
                eprintln!("overlayd: slide draw failed: {e}");
            }
            self.toast_slide = None;
            self.toast_slide_timer = None;
            self.complete_toast_slide(end);
            return TimeoutAction::Drop;
        }
        // Nothing to paint yet; keep waiting rather than consuming a step.
        if !self.configured || self.layer.is_none() {
            return TimeoutAction::ToDuration(TOAST_SLIDE_STEP);
        }

        let next_step = step + 1;
        let t = (next_step as f32 / TOAST_SLIDE_STEPS as f32).min(1.0);
        let eased = if to < from {
            1.0 - (1.0 - t).powi(3) // ease-out, travelling 1 → 0
        } else {
            t.powi(3) // ease-in, travelling 0 → 1
        };
        let progress = from + (to - from) * eased;
        if std::env::var_os("OVERLAYD_DEBUG").is_some() {
            eprintln!("overlayd: toast slide step {next_step}/{TOAST_SLIDE_STEPS} x={progress:.3}");
        }
        self.write_toast_progress(progress);
        if let Err(e) = self.commit_slide_frame() {
            eprintln!("overlayd: slide draw failed: {e}");
            self.signal.stop();
            return TimeoutAction::Drop;
        }

        if t >= 1.0 {
            self.toast_slide = None;
            self.toast_slide_timer = None;
            self.complete_toast_slide(end);
            TimeoutAction::Drop
        } else {
            if let Some(slide) = self.toast_slide.as_mut() {
                slide.step = next_step;
            }
            TimeoutAction::ToDuration(TOAST_SLIDE_STEP)
        }
    }

    /// Apply a slide's completion action after its final frame is committed.
    fn complete_toast_slide(&mut self, end: ToastSlideEnd) {
        match end {
            ToastSlideEnd::None => {}
            ToastSlideEnd::HideSurface => self.finish_toast_slide_out(),
            ToastSlideEnd::PromoteNext => {
                if std::env::var_os("OVERLAYD_DEBUG").is_some() {
                    eprintln!("overlayd: queue promotion slide-out finished");
                }
                // `Center` already promoted this item when the timer fired.
                // Read it again so an in-place replacement during the slide
                // wins, then give it its own entrance animation and timer.
                let Some(next) = self.notifications.current().cloned() else {
                    self.finish_toast_slide_out();
                    return;
                };
                self.present_notification(&next);
                if let Err(e) = self.restart_notify_timer(next.duration) {
                    self.notify_timer_failed(&e);
                }
            }
        }
    }

    /// Finalize a slide-out: drop the text (no longer visible) and let the
    /// core destroy the surface when the menu is hidden too.
    fn finish_toast_slide_out(&mut self) {
        if let Some(token) = self.toast_slide_timer.take() {
            self.loop_handle.remove(token);
        }
        self.toast_slide = None;
        if std::env::var_os("OVERLAYD_DEBUG").is_some() {
            eprintln!("overlayd: toast slide-out finished");
        }
        if let Some(ui) = self.ui.as_ref() {
            ui.set_toast_title("".into());
            ui.set_toast_description("".into());
        }
        self.dispatch_core(Event::NotificationVisible(false));
    }

    /// Set the Slint toast properties and run the one-shot reveal slide when
    /// the card was not already on screen.
    fn present_notification(&mut self, notification: &Notification) {
        // A notification arriving during the slide-out must keep the surface
        // alive and reuse the card instead of letting the stale timer hide it.
        self.cancel_toast_slide();
        // Separate from `toast_generation`: starting a slide invalidates that
        // counter, but must not cancel a cue that is already deferred.
        self.sound_generation = self.sound_generation.wrapping_add(1);

        if let Some(ui) = self.ui.as_ref() {
            ui.set_toast_kind(notification.kind_index());
            ui.set_toast_level(notification.level_index());
            ui.set_toast_title(notification.title.as_str().into());
            ui.set_toast_description(notification.description.as_str().into());
        }

        if self.toast_visible {
            self.request_frame_if_dirty();
            // No new entrance to wait for, but still keep audio work off the
            // current redraw turn.
            self.schedule_notification_sound();
            return;
        }

        self.toast_visible = true;
        self.toast_generation = self.toast_generation.wrapping_add(1);
        let generation = self.toast_generation;

        // A genuinely hidden toast starts off-screen. A notification arriving
        // mid-exit keeps the card's current position and slides back from it.
        if self.toast_progress >= 0.999 {
            self.set_toast_progress(1.0);
        }
        let inserted = self.loop_handle.insert_source(
            Timer::from_duration(Duration::from_millis(50)),
            move |_, _, app: &mut App| {
                if app.toast_generation == generation && app.toast_visible {
                    app.start_toast_slide(0.0, ToastSlideEnd::None);
                }
                TimeoutAction::Drop
            },
        );
        if inserted.is_err() {
            self.set_toast_progress(0.0);
        }
        // Deferred so the surface show and first slide frame happen first.
        self.schedule_notification_sound();
    }

    /// Slide the card out and only then hide the surface. The core
    /// notification flag stays set during the slide, so `destroy_surface`
    /// cannot truncate the reverse motion. If nothing was visible, hide now.
    fn clear_toast(&mut self) {
        let was_visible = self.toast_visible;
        // A toast being dismissed should not beep afterwards.
        self.cancel_notification_sound();
        self.sound_generation = self.sound_generation.wrapping_add(1);
        // Invalidate a reveal that has not fired yet.
        self.toast_generation = self.toast_generation.wrapping_add(1);
        self.toast_visible = false;

        if !was_visible || !self.state.notification_visible() {
            self.set_toast_progress(1.0);
            self.finish_toast_slide_out();
            return;
        }

        if std::env::var_os("OVERLAYD_DEBUG").is_some() {
            eprintln!("overlayd: toast slide-out started");
        }
        // Keep title/description during the slide so the exit is the exact
        // reverse of the entrance rather than an empty box sliding out.
        self.start_toast_slide(1.0, ToastSlideEnd::HideSurface);
    }

    /// Cancel the expiry timer and invalidate its callback.
    fn cancel_notify_timer(&mut self) {
        if let Some(token) = self.notify_timer.take() {
            self.loop_handle.remove(token);
        }
        self.notify_generation = self.notify_generation.wrapping_add(1);
    }

    /// (Re)arm the expiry timer for the visible notification.
    fn restart_notify_timer(&mut self, duration: Duration) -> Result<(), Box<dyn Error>> {
        self.cancel_notify_timer();
        let generation = self.notify_generation;
        let token = self.loop_handle.insert_source(
            Timer::from_duration(duration),
            move |_, _, app: &mut App| {
                app.on_notify_timeout(generation);
                TimeoutAction::Drop
            },
        )?;
        self.notify_timer = Some(token);
        Ok(())
    }

    /// Timer callback: promote the next pending item or hide the toast.
    fn on_notify_timeout(&mut self, generation: u64) {
        if generation != self.notify_generation {
            return; // stale callback
        }
        self.notify_timer = None;

        match self.notifications.advance() {
            Some(_next) => {
                // The next item is already current in `Center`, but keep its
                // content off the card until the outgoing toast has finished
                // sliding away. Its own entrance and timer start afterwards.
                self.toast_visible = false;
                if std::env::var_os("OVERLAYD_DEBUG").is_some() {
                    eprintln!("overlayd: queue promotion: slide current out first");
                }
                self.start_toast_slide(1.0, ToastSlideEnd::PromoteNext);
            }
            None => {
                // `clear_toast` plays the reverse animation and dispatches
                // `NotificationVisible(false)` when it finishes.
                self.clear_toast();
            }
        }
    }

    /// Timer registration failed: never leave a toast visible without a
    /// working expiry. Clear current and pending in one shot instead of
    /// recursively draining the queue through the expiry path.
    fn notify_timer_failed(&mut self, error: &dyn std::fmt::Display) {
        eprintln!("overlayd: notification timer unavailable: {error}");
        self.cancel_notify_timer();
        self.notifications.clear();
        self.clear_toast();
    }

    /// Explicitly clear current and pending notifications (IPC `hide`).
    fn clear_notifications(&mut self) {
        self.notifications.clear();
        self.cancel_notify_timer();
        self.clear_toast();
    }

    /// Advance Slint's timers/animations and turn resulting dirtiness into a
    /// draw plus a frame-callback request. Toast slides bypass this path and
    /// commit directly from their own timer.
    fn slint_tick(&mut self) {
        slint::platform::update_timers_and_animations();
        self.request_frame_if_dirty();
        self.sync_slint_timer();
    }

    /// Refresh the top-right clock text from the system time. Only triggers a
    /// redraw when the text actually changes (once per minute for `HH:MM`).
    fn update_clock(&mut self) {
        let text = local_clock_text();
        if let Some(ui) = self.ui.as_ref() {
            if ui.get_clock_text().as_str() != text.as_str() {
                ui.set_clock_text(text.as_str().into());
                self.request_frame_if_dirty();
            }
        }
    }

    /// Draw the Slint window into an attached buffer and commit it if dirty.
    ///
    /// Every commit carried here attaches a fresh buffer plus damage, so KWin
    /// (and other compositors that only deliver frame callbacks after a
    /// buffer-bearing commit) will reliably fire the `wl_surface.frame`
    /// callback, which `CompositorHandler::frame` turns into the next `draw()`.
    /// When a frame callback is already in flight we return early: the
    /// `frame()` handler will call `draw()` once the callback arrives.
    fn request_frame_if_dirty(&mut self) {
        if !self.configured || self.layer.is_none() || !self.window.needs_redraw() {
            return;
        }
        // DEBUG-ONLY: temporary validation logging for KWin; enable with
        // OVERLAYD_DEBUG=1. Remove once the redraw path is confirmed.
        let debug = std::env::var_os("OVERLAYD_DEBUG").is_some();
        if self.frame_pending {
            if debug {
                eprintln!("overlayd: redraw skipped: frame callback pending");
            }
            return;
        }
        if debug {
            eprintln!("overlayd: redraw: drawing directly with attached buffer");
        }
        if let Err(e) = self.draw() {
            eprintln!("overlayd: draw failed: {e}");
            self.signal.stop();
        }
    }

    /// Commit one animation step immediately. Unlike the normal redraw path,
    /// this ignores `frame_pending` and does not request another frame
    /// callback: the slide timer is the clock, so a sparse or wedged compositor
    /// callback must not be able to stall or collapse the motion.
    fn commit_slide_frame(&mut self) -> Result<(), Box<dyn Error>> {
        // This commit supersedes any earlier callback wait. Clearing the flag
        // also keeps normal redraws unblocked if KWin never fires that old
        // callback; a late callback is harmless (it just draws again).
        self.frame_pending = false;
        self.draw_inner(false)
    }

    /// Render the window if dirty. Called from `configure()`, the frame
    /// callback, and directly from `request_frame_if_dirty()`.
    fn draw(&mut self) -> Result<(), Box<dyn Error>> {
        self.draw_inner(true)
    }

    fn draw_inner(&mut self, request_frame_callback: bool) -> Result<(), Box<dyn Error>> {
        if !self.window.needs_redraw() {
            return Ok(());
        }
        let size = self.window.size();
        if size.width == 0 || size.height == 0 {
            return Ok(());
        }
        let (w, h) = (size.width as i32, size.height as i32);

        // (Re)create the shm pool + buffer when missing (size changes are
        // handled by dropping them in the configure handler).
        if self.buffer.is_none() {
            let stride = w * 4;
            let mut pool = SlotPool::new((stride * h) as usize, &self.shm)
                .map_err(|e| format!("wl_shm pool: {e}"))?;
            let (buffer, _) = pool
                .create_buffer(w, h, stride, wl_shm::Format::Argb8888)
                .map_err(|e| format!("wl_shm buffer: {e}"))?;
            self.pool = Some(pool);
            self.buffer = Some(buffer);
        }

        // Reuse the current buffer only if the compositor has released it;
        // otherwise allocate a fresh one. That guarantees every commit below
        // carries a buffer plus damage, which is what KWin needs in order to
        // deliver the `wl_surface.frame` callback.
        let can_reuse = {
            let buffer = self.buffer.as_ref().expect("buffer just created");
            let pool = self.pool.as_mut().expect("pool just created");
            buffer.canvas(pool).is_some()
        };
        if !can_reuse {
            let pool = self.pool.as_mut().expect("pool just created");
            let (new_buffer, _) = pool
                .create_buffer(w, h, w * 4, wl_shm::Format::Argb8888)
                .map_err(|e| format!("wl_shm buffer: {e}"))?;
            self.buffer = Some(new_buffer);
        }

        let buffer = self.buffer.as_ref().expect("buffer");
        let pool = self.pool.as_mut().expect("pool");
        let canvas = buffer.canvas(pool).expect("buffer is free after fallback");
        let stride = w as usize;
        // SAFETY: SlotPool aligns slots for the buffer format
        // (Argb8888 → 4 bytes) and the canvas is exactly
        // w*h pixels of Argb8888 (repr(transparent) over u32).
        let pixels = unsafe {
            std::slice::from_raw_parts_mut(
                canvas.as_mut_ptr().cast::<Argb8888>(),
                stride * h as usize,
            )
        };

        let surface = self.layer.as_ref().expect("layer").wl_surface().clone();
        let drew = self.window.draw_if_needed(|renderer| {
            let region = renderer.render(pixels, stride);
            for (pos, sz) in region.iter() {
                surface.damage_buffer(pos.x, pos.y, sz.width as i32, sz.height as i32);
            }
        });
        if drew {
            if request_frame_callback {
                surface.frame(&self.qh, FrameCallbackData(surface.clone()));
                self.frame_pending = true;
            }
            buffer.attach_to(&surface)?;
            self.layer.as_ref().expect("layer").commit();
        }
        Ok(())
    }

    /// (Re)arm the calloop timer that drives Slint's `Timer`s.
    fn sync_slint_timer(&mut self) {
        if let Some(token) = self.timer.take() {
            self.loop_handle.remove(token);
        }
        let Some(next) = slint::platform::duration_until_next_timer_update() else {
            return;
        };
        let next = next.max(Duration::from_millis(1));
        let token = self
            .loop_handle
            .insert_source(Timer::from_duration(next), |_, _, app: &mut Self| {
                app.timer = None;
                app.slint_tick();
                TimeoutAction::Drop
            })
            .expect("insert Slint timer source");
        self.timer = Some(token);
    }
}

// --- sctk handler traits ---------------------------------------------------

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_factor: i32,
    ) {
        // Integer scale only for now (PLAN.md §2).
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        // DEBUG-ONLY: temporary validation logging for KWin; enable with
        // OVERLAYD_DEBUG=1. Remove once the redraw path is confirmed.
        if std::env::var_os("OVERLAYD_DEBUG").is_some() {
            eprintln!("overlayd: frame callback fired");
        }
        if !self.configured {
            return;
        }
        self.frame_pending = false;
        self.slint_tick();
        if let Err(e) = self.draw() {
            eprintln!("overlayd: draw failed: {e}");
            self.signal.stop();
        }
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) {
        // First time the surface lands on an output we know its real size;
        // re-fit in case the size was queried before outputs were bound.
        self.active_output = Some(output.clone());
        self.refit_surface();
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl LayerShellHandler for App {
    fn closed(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _layer: &LayerSurface) {
        // Compositor wants the surface gone (e.g. output removed).
        self.signal.stop();
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _layer: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _serial: u32,
    ) {
        // (0, 0) means "your requested size wins" — the size we last asked
        // for via set_size (queried from the output at show/refit time).
        let (w, h) = if configure.new_size.0 == 0 || configure.new_size.1 == 0 {
            (self.requested_size.0 as i32, self.requested_size.1 as i32)
        } else {
            (configure.new_size.0 as i32, configure.new_size.1 as i32)
        };
        let new_size = slint::PhysicalSize::new(w as u32, h as u32);
        if self.window.size() != new_size {
            // Old buffers don't fit the new size; draw() recreates them.
            self.pool = None;
            self.buffer = None;
        }
        self.configured = true;
        self.window.window().set_size(new_size);
        self.window.window().request_redraw();
        // sctk has already sent ack_configure; commit applies it.
        self.layer.as_ref().expect("layer").commit();
        // Kick off the initial render directly: KWin (and some compositors)
        // only deliver frame callbacks once a buffer has been attached.
        let _ = self.draw();
        self.slint_tick();
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        // Resolution/mode changed while visible: re-fit the surface.
        if self.active_output.as_ref() == Some(&output) {
            self.refit_surface();
        }
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        if self.active_output.as_ref() == Some(&output) {
            self.active_output = None;
        }
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    smithay_client_toolkit::registry_handlers![OutputState];
}

smithay_client_toolkit::delegate_dispatch2!(App);
smithay_client_toolkit::delegate_registry!(App);

/// Current local time formatted as `HH:MM` for the top-right overlay clock.
///
/// Uses `localtime_r` so the clock follows the system timezone (and `TZ`)
/// without pulling in a date/time crate. `nix` re-exports `libc` for this.
fn local_clock_text() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as nix::libc::time_t;
    let mut tm: nix::libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `localtime_r` fills `tm` from `secs` and does not retain the
    // pointer. It is the thread-safe variant of `localtime`.
    unsafe {
        nix::libc::localtime_r(&secs, &mut tm);
    }
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

/// Target for the gamepad Guide button. Unlike IPC `Toggle`, this never
/// restores `last_visible`: hidden opens the interactive menu (and therefore
/// takes the pad grab), any visible mode hides it.
fn gamepad_summon_event(mode: CoreMode) -> Event {
    if mode == CoreMode::Hidden {
        Event::Show(CoreMode::Interactive)
    } else {
        Event::Hide
    }
}

/// Map a normalized analog-stick value (−127..=127) to a discrete direction.
/// Values inside the dead zone are treated as centered so small resting jitter
/// does not move the focus.
fn analog_direction(value: i8) -> i8 {
    const DEAD_ZONE: i8 = 30;
    if value > DEAD_ZONE {
        1
    } else if value < -DEAD_ZONE {
        -1
    } else {
        0
    }
}

/// Pure `wl_output` mode → logical size math (unit-tested): quarter-turn
/// transforms swap width/height, then the integer scale factor divides.
fn logical_size_from_mode(
    dimensions: (i32, i32),
    transform: wl_output::Transform,
    scale_factor: i32,
) -> (u32, u32) {
    use wl_output::Transform;
    let (mut w, mut h) = dimensions;
    if matches!(
        transform,
        Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270
    ) {
        std::mem::swap(&mut w, &mut h);
    }
    let scale = scale_factor.max(1);
    ((w / scale).max(0) as u32, (h / scale).max(0) as u32)
}

#[cfg(test)]
mod tests {
    use super::analog_direction;
    use super::gamepad_summon_event;
    use super::local_clock_text;
    use super::logical_size_from_mode;
    use super::wl_output::Transform;
    use crate::core::{Event, Mode};

    #[test]
    fn clock_text_is_hh_mm() {
        let text = local_clock_text();
        assert_eq!(text.len(), 5, "clock text should be HH:MM, got {text:?}");
        let (hour, minute) = text.split_once(':').expect("clock text has a colon");
        assert!(hour.parse::<u32>().unwrap() < 24);
        assert!(minute.parse::<u32>().unwrap() < 60);
    }

    #[test]
    fn analog_direction_applies_dead_zone() {
        assert_eq!(analog_direction(0), 0);
        assert_eq!(analog_direction(30), 0);
        assert_eq!(analog_direction(-30), 0);
        assert_eq!(analog_direction(31), 1);
        assert_eq!(analog_direction(-31), -1);
        assert_eq!(analog_direction(127), 1);
        assert_eq!(analog_direction(-127), -1);
    }

    #[test]
    fn gamepad_summon_always_opens_interactive() {
        assert_eq!(
            gamepad_summon_event(Mode::Hidden),
            Event::Show(Mode::Interactive)
        );
    }

    #[test]
    fn gamepad_summon_hides_any_visible_mode() {
        for mode in [Mode::Hud, Mode::Interactive] {
            assert_eq!(gamepad_summon_event(mode), Event::Hide);
        }
    }

    #[test]
    fn plain_mode_is_logical_size() {
        assert_eq!(
            logical_size_from_mode((1920, 1080), Transform::Normal, 1),
            (1920, 1080)
        );
    }

    #[test]
    fn quarter_turns_swap_dimensions() {
        for t in [
            Transform::_90,
            Transform::_270,
            Transform::Flipped90,
            Transform::Flipped270,
        ] {
            assert_eq!(logical_size_from_mode((1920, 1080), t, 1), (1080, 1920));
        }
        // Half turn and plain flip keep the dimensions.
        for t in [Transform::_180, Transform::Flipped] {
            assert_eq!(logical_size_from_mode((1920, 1080), t, 1), (1920, 1080));
        }
    }

    #[test]
    fn scale_factor_divides() {
        assert_eq!(
            logical_size_from_mode((3840, 2160), Transform::Normal, 2),
            (1920, 1080)
        );
        assert_eq!(
            logical_size_from_mode((3840, 2160), Transform::_90, 2),
            (1080, 1920)
        );
    }

    #[test]
    fn zero_scale_does_not_divide_by_zero() {
        assert_eq!(
            logical_size_from_mode((1920, 1080), Transform::Normal, 0),
            (1920, 1080)
        );
    }
}
