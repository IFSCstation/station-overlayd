//! Platform-independent core (PLAN.md §1): the menu state machine, the
//! notification visibility flag, and the `Event`/`Command` types that cross
//! the platform boundary.
//!
//! This module must stay free of Wayland, evdev and Slint dependencies so it
//! can be unit-tested on any desktop.
//!
//! Menu mode (`Hidden | Hud | Interactive`) and notification visibility are
//! independent dimensions. The layer surface is needed whenever either one
//! requires it (docs/notifications.md §4).

/// Visibility mode of the overlay menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// No menu; the surface may still exist for a visible notification.
    Hidden,
    /// Passive, click-through surface (FPS counter, ...).
    Hud,
    /// Full menu: gamepads grabbed.
    Interactive,
}

/// Gamepad input, normalized (M2, PLAN.md §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PadEvent {
    pub device_index: u8,
    pub kind: PadEventKind,
}

/// Kind of normalized pad event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PadEventKind {
    /// A button was pressed (value 1).
    ButtonPressed(u16),
    /// A button was released (value 0).
    ButtonReleased(u16),
    /// An absolute axis moved (normalized -127..=127 for hats/sticks).
    AxisMoved(u16, i8),
}

/// IPC message from the unix socket (M1, PLAN.md §5).
///
/// Kept as part of the platform-facing event vocabulary: `App` translates the
/// richer `ipc::IpcMsg` into `Event::Show/Hide/Toggle`, but the core still
/// accepts these aliases (and covers them in its transition tests).
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcMsg {
    ShowMenu,
    ShowHud,
    Hide,
    Toggle,
    /// Shut down the daemon (platform-level, not a core command).
    Quit,
}

/// Input into the core. The platform layers translate their native events
/// into this enum; the core never talks back in platform types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Pad(PadEvent),
    #[allow(dead_code)]
    Ipc(IpcMsg),
    /// Periodic tick (timers, animation frames).
    #[allow(dead_code)]
    Tick,
    /// The layer surface received its first configure.
    #[allow(dead_code)]
    SurfaceConfigured,
    /// IPC `toggle`: switch between Hidden and the last visible mode.
    Toggle,
    /// IPC `show menu` / `show hud`.
    Show(Mode),
    /// Menu hide. It does not clear notifications; explicit IPC `hide` does.
    Hide,
    /// Whether a notification is currently visible.
    NotificationVisible(bool),
}

/// What the platform layer must do in response to events (PLAN.md §1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Ensure the Wayland surface and Slint window exist.
    ShowSurface,
    /// Destroy the surface and buffers; neither menu nor toast needs them.
    HideSurface,
    /// Apply menu chrome, submenus, focus and pad grabbing for this mode.
    ApplyMenu(Mode),
}

/// The menu state machine plus the independent notification flag.
#[derive(Debug)]
pub struct State {
    mode: Mode,
    /// Mode to return to on `toggle` while hidden.
    last_visible: Mode,
    /// A notification is currently visible.
    notification: bool,
}

impl State {
    pub fn new() -> Self {
        Self {
            mode: Mode::Hidden,
            last_visible: Mode::Hud,
            notification: false,
        }
    }

    pub const fn mode(&self) -> Mode {
        self.mode
    }

    pub const fn notification_visible(&self) -> bool {
        self.notification
    }

    /// Mode restored by `toggle` when the menu is currently hidden.
    pub const fn last_visible(&self) -> Mode {
        self.last_visible
    }

    /// The surface must exist while the menu is visible *or* a notification is
    /// visible.
    pub const fn surface_needed(&self) -> bool {
        !matches!(self.mode, Mode::Hidden) || self.notification
    }

    /// Feed one event; returns the commands the platform layer must execute.
    /// Transitions are idempotent: repeating the current state yields no work.
    pub fn handle(&mut self, ev: &Event) -> Vec<Command> {
        let old_needed = self.surface_needed();

        let target = match ev {
            Event::Show(mode) => Some(*mode),
            Event::Hide | Event::Ipc(IpcMsg::Hide) => Some(Mode::Hidden),
            Event::Toggle | Event::Ipc(IpcMsg::Toggle) => Some(if self.mode == Mode::Hidden {
                self.last_visible
            } else {
                Mode::Hidden
            }),
            Event::Ipc(IpcMsg::ShowMenu) => Some(Mode::Interactive),
            Event::Ipc(IpcMsg::ShowHud) => Some(Mode::Hud),
            // Quit is handled at the platform layer, not core.
            Event::Ipc(IpcMsg::Quit) => None,
            Event::NotificationVisible(visible) => {
                self.notification = *visible;
                None
            }
            Event::Tick | Event::SurfaceConfigured | Event::Pad(_) => None,
        };

        let mut menu_changed = false;
        if let Some(target) = target {
            if target != self.mode {
                if target != Mode::Hidden {
                    self.last_visible = target;
                }
                self.mode = target;
                menu_changed = true;
            }
        }

        let new_needed = self.surface_needed();
        let mut commands = Vec::new();
        if !old_needed && new_needed {
            commands.push(Command::ShowSurface);
        }
        if menu_changed {
            commands.push(Command::ApplyMenu(self.mode));
        }
        if old_needed && !new_needed {
            commands.push(Command::HideSurface);
        }
        commands
    }
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show_notification(s: &mut State) {
        assert_eq!(
            s.handle(&Event::NotificationVisible(true)),
            vec![Command::ShowSurface]
        );
    }

    #[test]
    fn starts_hidden_without_notification() {
        let s = State::new();
        assert_eq!(s.mode(), Mode::Hidden);
        assert!(!s.notification_visible());
        assert!(!s.surface_needed());
    }

    #[test]
    fn show_hide_menu() {
        let mut s = State::new();
        assert_eq!(
            s.handle(&Event::Show(Mode::Interactive)),
            vec![Command::ShowSurface, Command::ApplyMenu(Mode::Interactive)]
        );
        assert_eq!(s.mode(), Mode::Interactive);
        assert_eq!(s.handle(&Event::Show(Mode::Interactive)), vec![]);
        assert_eq!(
            s.handle(&Event::Hide),
            vec![Command::ApplyMenu(Mode::Hidden), Command::HideSurface]
        );
        assert_eq!(s.mode(), Mode::Hidden);
        assert_eq!(s.handle(&Event::Hide), vec![]);
    }

    #[test]
    fn toggle_returns_to_last_visible_mode() {
        let mut s = State::new();
        s.handle(&Event::Show(Mode::Interactive));
        assert_eq!(
            s.handle(&Event::Toggle),
            vec![Command::ApplyMenu(Mode::Hidden), Command::HideSurface]
        );
        assert_eq!(
            s.handle(&Event::Toggle),
            vec![Command::ShowSurface, Command::ApplyMenu(Mode::Interactive)]
        );
        s.handle(&Event::Hide);
        s.handle(&Event::Show(Mode::Hud));
        s.handle(&Event::Toggle);
        assert_eq!(
            s.handle(&Event::Toggle),
            vec![Command::ShowSurface, Command::ApplyMenu(Mode::Hud)],
            "toggle must return to the most recent visible mode"
        );
    }

    #[test]
    fn mode_switch_when_visible() {
        let mut s = State::new();
        s.handle(&Event::Show(Mode::Hud));
        assert_eq!(
            s.handle(&Event::Show(Mode::Interactive)),
            vec![Command::ApplyMenu(Mode::Interactive)]
        );
        assert_eq!(s.mode(), Mode::Interactive);
    }

    #[test]
    fn notification_starts_surface_when_hidden() {
        let mut s = State::new();
        show_notification(&mut s);
        assert_eq!(s.mode(), Mode::Hidden);
        assert!(s.notification_visible());
        assert!(s.surface_needed());
        // Repeating the same notification state is a no-op.
        assert_eq!(s.handle(&Event::NotificationVisible(true)), vec![]);
    }

    #[test]
    fn notification_does_not_change_menu_state() {
        let mut s = State::new();
        s.handle(&Event::Show(Mode::Hud));
        assert_eq!(s.handle(&Event::NotificationVisible(true)), vec![]);
        assert_eq!(s.mode(), Mode::Hud);
        assert_eq!(s.handle(&Event::NotificationVisible(false)), vec![]);
        assert_eq!(s.mode(), Mode::Hud);
        assert!(s.surface_needed());
    }

    #[test]
    fn notification_expiry_hides_only_when_menu_hidden() {
        let mut s = State::new();
        show_notification(&mut s);
        assert_eq!(
            s.handle(&Event::NotificationVisible(false)),
            vec![Command::HideSurface]
        );

        let mut s = State::new();
        s.handle(&Event::Show(Mode::Interactive));
        s.handle(&Event::NotificationVisible(true));
        assert_eq!(s.handle(&Event::NotificationVisible(false)), vec![]);
        assert!(s.surface_needed());
    }

    #[test]
    fn menu_open_and_close_around_notification() {
        let mut s = State::new();
        show_notification(&mut s);
        assert_eq!(
            s.handle(&Event::Show(Mode::Interactive)),
            vec![Command::ApplyMenu(Mode::Interactive)]
        );
        // Menu close keeps the toast and its surface.
        assert_eq!(
            s.handle(&Event::Hide),
            vec![Command::ApplyMenu(Mode::Hidden)]
        );
        assert!(s.surface_needed());
        assert_eq!(
            s.handle(&Event::NotificationVisible(false)),
            vec![Command::HideSurface]
        );
    }

    #[test]
    fn toggle_with_toast_only_opens_menu() {
        let mut s = State::new();
        s.handle(&Event::Show(Mode::Hud));
        s.handle(&Event::Hide);
        show_notification(&mut s);
        assert_eq!(
            s.handle(&Event::Toggle),
            vec![Command::ApplyMenu(Mode::Hud)]
        );
        assert!(s.notification_visible());
    }

    #[test]
    fn menu_hide_with_toast_is_not_a_no_op_on_the_menu() {
        let mut s = State::new();
        s.handle(&Event::Show(Mode::Hud));
        s.handle(&Event::NotificationVisible(true));
        assert_eq!(
            s.handle(&Event::Hide),
            vec![Command::ApplyMenu(Mode::Hidden)]
        );
        assert!(s.notification_visible());
    }

    #[test]
    fn hide_when_already_hidden_is_a_no_op_even_with_toast() {
        let mut s = State::new();
        show_notification(&mut s);
        assert_eq!(s.handle(&Event::Hide), vec![]);
        assert!(s.notification_visible());
    }

    #[test]
    fn unhandled_events_produce_no_commands() {
        let mut s = State::new();
        for ev in [
            Event::Tick,
            Event::SurfaceConfigured,
            Event::Pad(PadEvent {
                device_index: 0,
                kind: PadEventKind::ButtonPressed(0),
            }),
            Event::Ipc(IpcMsg::Quit),
        ] {
            assert_eq!(s.handle(&ev), vec![]);
        }
    }

    #[test]
    fn ipc_messages_map_to_commands() {
        let mut s = State::new();
        assert_eq!(
            s.handle(&Event::Ipc(IpcMsg::ShowMenu)),
            vec![Command::ShowSurface, Command::ApplyMenu(Mode::Interactive)]
        );
        assert_eq!(
            s.handle(&Event::Ipc(IpcMsg::ShowHud)),
            vec![Command::ApplyMenu(Mode::Hud)]
        );
        assert_eq!(
            s.handle(&Event::Ipc(IpcMsg::Toggle)),
            vec![Command::ApplyMenu(Mode::Hidden), Command::HideSurface]
        );
        assert_eq!(
            s.handle(&Event::Ipc(IpcMsg::Toggle)),
            vec![Command::ShowSurface, Command::ApplyMenu(Mode::Hud)]
        );
        assert_eq!(
            s.handle(&Event::Ipc(IpcMsg::Hide)),
            vec![Command::ApplyMenu(Mode::Hidden), Command::HideSurface]
        );
    }

    #[test]
    fn last_visible_never_becomes_hidden() {
        let mut s = State::new();
        s.handle(&Event::Show(Mode::Hud));
        s.handle(&Event::Hide);
        // Toggle after hiding returns to Hud, not Hidden.
        assert_eq!(
            s.handle(&Event::Toggle),
            vec![Command::ShowSurface, Command::ApplyMenu(Mode::Hud)]
        );
    }
}
