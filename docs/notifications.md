# Notification system — POC plan

Status: implemented in this tree. This document is the specification and the
verification checklist; §11 lists what still needs real hardware/compositor
testing.

Goal: add a **generic, out-of-process notification system** to overlayd, with a
first-class **trophy unlock** presentation for the achievements daemon.

POC scope: one visible toast at a time plus a FIFO queue; generic notifications
and trophy unlocks (bronze/silver/gold/platinum); title, description, placeholder
game icon and a level-coloured trophy icon; finite auto-dismiss; a short audible
cue when a toast becomes visible; callable over the existing Unix-socket IPC.

---

## 1. Product rules and scope

### Rules

- Every notification has a **finite, positive** display duration. There are no
  sticky notifications in the POC, so the queue can never be permanently
  blocked.
- One notification is visible at a time. Additional notifications queue FIFO.
- The pending queue holds at most **8** notifications. When full, the **oldest
  pending** notification is dropped; the currently visible one is never dropped
  for capacity.
- An optional `id` deduplicates/updates: a matching current notification is
  updated in place and its timer restarts; a matching pending notification is
  updated **in place, keeping its original queue position**.
- Notifications without an `id` are never deduplicated.
- Every visible notification eventually expires, even if the menu opens or
  closes around it.
- Every notification that becomes visible gets its own slide-in and slide-out,
  including items promoted from the pending queue.

Durations (compile-time constants, no config in the POC):

| kind | default | allowed |
|---|---|---|
| generic | 4000 ms | 1..=30000 ms |
| trophy | 7000 ms | 1..=30000 ms |

`duration_ms` omitted → kind default. `duration_ms: 0` is rejected.
Values above 30000 are clamped to 30000.

### POC non-goals (explicitly out of scope)

- Notification history or persistence.
- Sticky / non-expiring notifications.
- Multiple simultaneously stacked toasts.
- DND mode, priorities, selectable sound themes or per-notification sound
  selection. (A single fixed WAV cue is in scope; see §8.)
- A separate Wayland notification surface.
- Persistent IPC connections.
- Real image loading / rendering of `icon`.
- Cross-user or system-wide notification delivery.
- Configuration options for notification timing or appearance.

---

## 2. Design decisions

1. **Notifications are a global subsystem, not a `Module`.**
   The `Module` trait models a full-window, event-driven page (the menu).
   Notifications must appear while the overlay is hidden *and* while the menu
   is open, so they are owned by `App` and rendered as part of the single
   Slint root. The inert `NotifyModule` is removed.

2. **One Wayland surface, one Slint window.**
   The custom Slint platform returns the same `OverlayWindow` for every window
   adapter. The toast lives in a corner of the existing fullscreen,
   click-through layer surface. A separate toast surface would require a
   multi-window platform and is out of scope.

3. **Two independent state dimensions.**
   Menu mode (`Hidden | Hud | Interactive`) and notification visibility
   (boolean) are separate. The surface is shown whenever *either* needs it.
   See §4 for why `Mode::Toast` is rejected.

4. **Generic model, kind-specific rendering.**
   `Notification { kind, title, description, icon, duration, id }` is the
   contract. `kind` is `Generic` or `Trophy { level }`. Adding a new kind means
   one enum variant and one UI branch — no new IPC command.

5. **Structured JSON IPC with legacy text compatibility.**
   Existing commands stay. `notify` accepts a JSON object or plain text.

6. **Passive surface by construction.**
   The layer surface already uses an empty input region and
   `KeyboardInteractivity::None`. The toast path must reuse that exact setup.
   Pads are grabbed only in `Interactive`. See §6.

7. **One command per connection, bounded and short-lived.**
   No persistent connections in the POC. Reads are size-bounded and have a
   short timeout, which bounds but does not eliminate event-loop blocking
   (§7).

---

## 3. Data model

New file `src/notify/mod.rs` (pure Rust, no Slint/Wayland dependencies):

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrophyLevel { Bronze, Silver, Gold, Platinum }

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Generic,
    Trophy { level: TrophyLevel },
}

#[derive(Debug, Clone)]
pub struct Notification {
    pub id: Option<String>,     // trimmed; empty = None
    pub kind: Kind,
    pub title: String,
    pub description: String,
    pub icon: Option<String>,   // accepted, never read in the POC
    pub duration: Duration,     // always finite and > 0
}
```

Constants:

```rust
const GENERIC_DURATION: Duration = Duration::from_secs(4);
const TROPHY_DURATION: Duration = Duration::from_secs(7);
const MAX_DURATION: Duration = Duration::from_secs(30);
const MAX_PENDING: usize = 8;
```

### Queue (`Center`)

```rust
pub enum Change {
    Activated,           // queue was empty; this is now current
    ReplacedCurrent,     // current updated; App must restart its timer
    ReplacedPending,     // pending updated in place; position unchanged
    Queued,              // appended to pending
    QueuedDroppedOldest, // appended after dropping the oldest pending
}

pub struct Center {
    current: Option<Notification>,
    pending: VecDeque<Notification>,
}

impl Center {
    pub fn push(&mut self, n: Notification) -> Change;
    pub fn advance(&mut self) -> Option<Notification>; // drop current, promote next
    pub fn clear(&mut self) -> bool;                   // true if a current existed
    pub fn current(&self) -> Option<&Notification>;
    pub fn pending(&self) -> usize;
}
```

Invariant: `pending` is non-empty only while `current` is `Some`; promotion is
immediate. `advance()` returns the new current, or `None` when the queue is
empty.

### Insertion and replacement rules

Process in this order:

1. If `id` matches the **current** → replace its payload and duration in
   place, keep it visible, return `ReplacedCurrent`. The App cancels the old
   timer and arms a fresh one. No queue change, no re-animation.
2. Else if `id` matches a **pending** notification → replace its payload and
   duration in place, keep its original queue position, return
   `ReplacedPending`. No timer change: the new duration only applies when it
   becomes visible.
3. Else, if there is no current (empty queue), the notification becomes
   current and returns `Activated`.
4. Else append. If pending already has 8 items, remove the front (oldest) and
   return `QueuedDroppedOldest`; otherwise `Queued`.

Additional rules:

- IDs are exact, case-sensitive matches after trimming. An empty ID is `None`.
- At most one item (current or pending) carries a given ID.
- A notification without an ID never replaces or deduplicates anything.
- Repeated notifications with different IDs (or no IDs) queue normally.
- A pending replacement with a full queue does **not** drop anything.
- The current notification is never dropped due to queue capacity.
- `ok` is returned even when an old pending notification was dropped; the
  acknowledgement means "accepted", not "all earlier queued items retained".

### Validation (before constructing a `Notification`)

| field | rule |
|---|---|
| `title` | required; trimmed non-empty; ≤ 256 chars (`chars().count()`) |
| `description` | optional; ≤ 512 chars; longer is rejected |
| `kind` | `"generic"` (default) or `"trophy"`; other values rejected |
| `level` | required for trophy: `bronze`, `silver`, `gold`, `platinum`; ignored for generic |
| `duration_ms` | optional u64; `0` rejected; `> 30000` clamped; absent → kind default |
| `icon` | optional string ≤ 512 chars; validated but never opened/read |
| `id` | optional; trimmed; ≤ 128 chars; empty → `None` (limits are chars) |
| unknown JSON fields | ignored, for forward compatibility |

Limits are checked before allocation of runtime objects. Invalid input returns
`err <reason>` and has no side effects (no queue insertion, no timer).

---

## 4. Core state representation

### Why not `Mode::Toast`

`Mode::Toast` (the previous draft) conflates "no menu" with "toast visible".
It cannot represent `Hud + notification` or `Interactive + notification`
without special cases, and it makes expiry-while-menu-open ambiguous (should
it `Hide` or do nothing?). It would still need a notification flag, so it adds
a mode without removing the second dimension.

### Selected representation

`Mode` stays exactly as it is today. `State` gains an independent flag:

```rust
pub enum Mode { Hidden, Hud, Interactive } // unchanged

pub struct State {
    mode: Mode,
    last_visible: Mode,      // Hud or Interactive only
    notification: bool,      // a current notification is visible
}
```

Derived rule:

```rust
fn surface_needed(&self) -> bool {
    self.mode != Mode::Hidden || self.notification
}
```

Events:

```rust
pub enum Event {
    // existing: Pad, Ipc, Tick, SurfaceConfigured, Toggle, Show(Mode), Hide
    NotificationVisible(bool),
}
```

`core::IpcMsg::Notify` is removed. Notifications are not a visibility
command; they are payload-bearing and handled by `App`, which then updates the
core's boolean.

Commands (replacing the one-dimensional `Show(Mode)` / `Hide` / `GrabPads`):

```rust
pub enum Command {
    ShowSurface,          // ensure the layer surface exists (buffers come on configure)
    HideSurface,          // destroy surface and buffers; nothing needs them
    ApplyMenu(Mode),      // apply menu chrome, submenus, focus, pad grab
}
```

- `ApplyMenu(Interactive)` grabs pads; `ApplyMenu(Hud | Hidden)` releases them.
  Grab calls stay in `PadManager`; only the decision moves here.
- `ApplyMenu` is emitted whenever `mode` changes. It does not touch
  notification state, queue, or toast properties.
- `ShowSurface` is emitted on `surface_needed` false → true.
- `HideSurface` is emitted on `surface_needed` true → false.
- Command order within one event: `ShowSurface`, then `ApplyMenu`, then
  `HideSurface`. All execute synchronously before the next configure/frame.

**Redraw ownership (single convention).** Core never emits a redraw command:
every platform method that mutates Slint properties (`apply_menu`, `present`,
`clear_toast`, the 50 ms reveal step) calls `window.request_redraw()` itself
before returning. `Command::Redraw` is removed from the core enum, so there is
no second path that could request a frame for the same change.

`last_visible` is only ever `Hud` or `Interactive`. `Toggle` is a menu
operation and never dismisses notifications:

`Toggle` when `mode == Hidden` (including toast-only) → `last_visible`;
otherwise → `Hidden`.

The gamepad Guide button deliberately bypasses that generic toggle: it maps
`Hidden` → `Show(Interactive)` and any visible mode → `Hide`. This keeps a
gamepad summon interactive (and therefore grabbed) even if `last_visible` is
`Hud`; IPC `toggle` keeps the `last_visible` behavior.

### Transition matrix (core, no display required)

| situation | resulting commands |
|---|---|
| Hidden + notification becomes visible | `ShowSurface` |
| Hud + notification becomes visible | none (surface already up) |
| Interactive + notification becomes visible | none |
| notification expires while Hidden | `HideSurface` |
| notification expires while Hud | none |
| notification expires while Interactive | none |
| Hidden + notification, menu `Show(Interactive)` | `ApplyMenu(Interactive)` |
| Hud + notification, menu `Show(Interactive)` | `ApplyMenu(Interactive)` |
| Interactive + notification, menu closes (`Hide`) | `ApplyMenu(Hidden)` (surface stays) |
| Interactive + notification, `Toggle` | `ApplyMenu(Hidden)` (surface stays) |
| Hidden + notification, `Toggle` | `ApplyMenu(last_visible)` |
| Hidden, no notification, `Show(Interactive)` | `ShowSurface`, `ApplyMenu(Interactive)` |
| Interactive, no notification, `Hide` | `ApplyMenu(Hidden)`, `HideSurface` |
| `NotificationVisible(false)` when already false | none |

Note: `Event::Hide` is a **menu** operation. It is a no-op when the menu is
already hidden, even if a toast is visible. Explicitly hiding the whole overlay
is an `App` orchestration that clears notifications first (§5).

### Core unit tests

All rows above, plus:
- `last_visible` never becomes `Toast` (no such mode) and is updated only for
  `Hud`/`Interactive`.
- Idempotent `Show` of the current mode emits nothing.
- `NotificationVisible` is idempotent.
- Menu close with a toast does not emit `HideSurface`.
- Menu close without a toast emits `ApplyMenu(Hidden)` then `HideSurface`.

---

## 5. Lifecycle, operations, and timers

### Explicit operations (separate semantics)

| operation | menu | notifications | surface |
|---|---|---|---|
| `hide_menu()` (B button, close button, module `Hide`) | Hidden | untouched | destroyed only if no notification is active |
| `dismiss_current_notification()` | untouched | current removed; next promoted | destroyed only if menu Hidden and queue empty |
| `clear_notifications()` (explicit) | untouched | current + pending cleared | destroyed only if menu Hidden |
| `hide_overlay()` (IPC `hide`) | Hidden | cleared | destroyed |
| notification timer expiry | untouched | current removed; next promoted | same as dismiss |
| `show menu` / `Toggle` | shown | untouched | shown |

Product decision: **IPC `hide` hides everything**, while **closing the menu
does not dismiss a toast**. The on-screen toast is a transient system event;
the menu is a separate interaction layer. `hide_menu()` is therefore used at
the current internal hide call sites (module `Hide`, close button, power
confirmation) instead of `hide_overlay()`.

No path may call `destroy_surface()` directly except the `HideSurface`
command handler. This keeps surface destruction a consequence of the derived
rule rather than of an ad-hoc hide.

### `App` state

```rust
notifications: crate::notify::Center,
notify_timer: Option<RegistrationToken>,
notify_generation: u64,
```

The core flag is kept in sync with `center.current().is_some()`:

- first push (`Change::Activated`) → dispatch `NotificationVisible(true)`;
- replacement (`ReplacedCurrent` / `ReplacedPending`) → no core event;
- promotion → stays true, no core event;
- expiry/dismiss with no next → dispatch `NotificationVisible(false)`;
- `clear_notifications` → dispatch `false` if a current existed;
- menu operations → never dispatch notification events.

### Push flow

1. Parse and validate the request (§3), then `center.push`.
2. `ReplacedPending` / `Queued` / `QueuedDroppedOldest` → done; no UI or timer
   change. The IPC handler writes `ok` only after the push flow returns.
3. `ReplacedCurrent` → update toast properties; cancel the old timer and arm a
   fresh one with the new duration. No animation.
4. `Activated`:
   - update toast properties;
   - dispatch `NotificationVisible(true)` (emits `ShowSurface` if hidden);
   - arm the timer.

If arming fails in step 3 or 4, apply the timer-failure policy (§5, "Timer
lifecycle"): clear all notifications, clear the toast, update the core
flag, and respond `err timer unavailable` instead of `ok` (nothing remains
enqueued).

`ensure_surface()` sets `menu_visible = (mode != Hidden)` before
`window().show()`, so a toast-only surface never paints menu chrome. It never
grabs pads and never starts the menu entrance animation.

### Expiry / dismiss flow

1. Ignore the callback if `notify_generation` no longer matches.
2. `center.advance()`:
   - `Some(next)` → play the current toast's reverse slide-out **first**, with
     no `NotificationVisible(false)` (the surface stays up, core flag stays
     true). On its final committed frame, read `center.current()` again (so an
     in-place replacement during the slide wins), present that item with its
     own slide-in, and arm a fresh timer for its duration. This gives every
     queued notification a full appear/disappear cycle.
   - `None` → start the reverse slide-out (the text stays until it finishes);
     the core flag remains set until the animation ends, then
     `NotificationVisible(false)` is dispatched.
3. If the menu is open, `NotificationVisible(false)` emits no surface command;
   the menu stays visible and the toast disappears. If the menu is hidden, it
   emits `HideSurface` **after** the slide-out has rendered.

There is no separate dismiss command in the POC: menu hide leaves the toast
alone, and explicit `hide` uses `clear_notifications()` (§4).

### Menu interactions

- Menu opens while a toast is visible: `ApplyMenu(mode)`; surface already
  exists; timer and queue are untouched.
- Menu closes while a toast is visible: `ApplyMenu(Hidden)` only; pads are
  released, menu chrome disappears, the toast remains until its own expiry.
- Menu close while the queue has pending items: unchanged; the next toast is
  promoted on the current toast's timer.
- `Toggle` with only a toast: opens `last_visible` (menu chrome appears over
  the toast). Notifications are never dismissed by `Toggle`.
- Explicit IPC `hide`: `clear_notifications()` then `dispatch(Event::Hide)`.
  This is the only menu/IPC path that empties the queue as part of hiding.

### Timer lifecycle

- One active `calloop::Timer` for the currently visible notification; no threads.
- **Arm**: when a notification becomes current (first push, promotion, or
  replacement of the current).
- **Reset**: replacement of the current cancels and re-arms with the new
  duration; a fresh generation is captured.
- **Cancel**: on explicit clear/hide, dismiss, or expiry with no next item.
- **Stale callbacks**: every arm/cancel increments `notify_generation`. The
  timer callback captures the generation and drops itself if it no longer
  matches. `remove(token)` is still called for cancellation; the guard is
  defensive and cheap.
- **Menu open/close does not arm, reset, or cancel** the notification timer.
- **Timer registration failure policy.** If arming or re-arming a timer fails
  (calloop error), do **not** run the expiry/promotion path: with a broken
  timer source that would recursively drain the whole queue synchronously.
  Instead, once: log the error, `center.clear()` (current and pending), clear
  the toast, and dispatch `NotificationVisible(false)` after the reverse
  slide-out so the surface is destroyed when the menu is hidden (and stays if
  the menu is open), and leave
  `notify_timer` as `None`. No notification is displayed and none can be
  promoted, so no untimed toast can remain visible. A later successful push
  starts from an empty queue; a repeated registration failure repeats the same
  clear-and-hide policy rather than retrying in a loop. When the failure happens
  during a push, the IPC response is `err timer unavailable` (nothing remains
  enqueued); the single `NotificationVisible(false)` and surface rule are the
  same as above.
- Every current notification has a positive duration by validation, so there
  is no "no timer" branch for a visible toast.

### Queue cleanup

- Menu operations never clear the queue.
- Expiry/dismiss removes only the current and promotes the next.
- `clear_notifications` discards current and pending together; queued items are
  never displayed.
- Surface destruction happens only when both the menu and notifications are
  gone; it never implies "clear the queue" by itself.
- On daemon quit the process exits; the socket is removed as today.

### Surface operations

Split the current `show_surface` / `hide_surface`:

- `ensure_surface()`: create the layer surface, shm pool later on configure;
  set `menu_visible` from the current mode; keep the existing size/anchor,
  empty input region and `KeyboardInteractivity::None`; commit.
- `apply_menu(mode)`: set `menu_visible`, reset submenu/focus state, update the
  clock, request a redraw, and call `grab_all` only for `Interactive` (release
  otherwise). Start the bottom-bar entrance animation only if the surface was
  created for this menu show; if a toast already owns a visible surface, the
  menu appears without re-running the animation (preserves today's
  "already visible → redraw" behavior).
- `destroy_surface()`: the existing `hide_surface` body. It must not touch
  notification data or props.
- `present(notification)` / `clear_toast()`: set or clear the Slint toast
  properties and drive `toast_slide` from Rust. A repeating 16 ms calloop timer
  advances the position over 15 steps and **commits a fresh buffer itself on
  every step**, without waiting for `wl_surface.frame`. Slint's own `animate` /
  `Timer` are deliberately not used: their clock only advances inside
  `update_timers_and_animations()`, and a normal redraw waits for a compositor
  callback, either of which KWin can starve into a single jump or a freeze. A
  2000 ms guard bounds the case where the surface never becomes configurable.
  When a slide completes with `tears_down`, the core
  `NotificationVisible(false)` is dispatched and the surface destroyed. A new
  notification cancels the in-flight slide and reuses the surface. Firing
  `NotificationVisible(false)` in the same tick as `clear_toast()` is
  **premature surface teardown**: the surface/window is destroyed before the
  exit animation gets any frames, so the toast visibly snaps off.

All menu show/hide entry points (IPC, `switch_module`, module commands) must
go through the core events and execute the resulting commands. No path may call
`ensure_surface`, `apply_menu` or `destroy_surface` directly outside the
command handler; today `switch_module` calls `show_surface` directly and must
be changed.

The 50 ms `show_animation` workaround is mirrored for the toast: set
`toast_slide = 1` (off-screen) before the surface exists, then start the
15-step slide to 0 after that first frame. Queue promotions do **not** swap
content in place: the outgoing toast slides out, then the promoted item slides
in with the same entrance animation. Exit is the exact time reverse: slide from
the current position back to 1 over 15 steps with the mirrored cubic easing,
and only tear down the surface after the final buffer has been committed. Each step
is committed by the calloop timer, so intermediate positions are rendered even
when KWin supplies no `wl_surface.frame` callbacks. A notification arriving
mid-exit cancels the slide and slides back in from wherever the card currently
is.

---

## 6. Wayland passivity (pointer, touch, keyboard, gamepad)

This is a hard requirement, not an assumption. The existing code already
implements the correct mechanism; the toast path must keep it.

Existing `src/wl/app.rs` (layer surface creation):

```rust
layer.set_keyboard_interactivity(KeyboardInteractivity::None);
let input_region = Region::new(&self._compositor)?; // empty region
layer.set_input_region(Some(input_region.wl_region()));
```

What this means:

- **Pointer / touch:** `Region::new` creates an empty `wl_region` with no
  rectangles, and `set_input_region(Some(empty))` makes the surface accept no
  pointer or touch input. Clicks/touches in the toast area pass through to the
  surface below. Using `None` instead would mean "whole surface", so this
  detail must not be changed.
- **Keyboard:** `KeyboardInteractivity::None` means the layer surface does not
  acquire keyboard focus; the focused application keeps it while a toast
  appears. The menu is gamepad-driven, so this is already the project's
  behavior for `Interactive` too.
- **Gamepad:** `PadManager::grab_all()` (EVIOCGRAB) is called only for
  `Interactive` in the revised `apply_menu`. In toast-only and `Hud`, no grab
  is taken, so the game receives pad events. The daemon's evdev reads are
  non-exclusive: another reader (the game) still sees the same events.
- **Menu:** opening the menu from a toast reuses the same surface; gamepad
  navigation and the existing grab behavior are unchanged.

No new Wayland code is required for click-through. The risk is regression, so
the plan includes an explicit manual input-continuity test.

Limitation to document: the input region is per surface, and the POC shares
one surface between menu and toast. A future mouse-driven menu would need
either a non-empty input region (not click-through) or a separate surface with
its own empty region; that is out of scope.

Manual passivity test (with a compositor and a clickable app beneath):
1. Trigger a trophy toast while a game/terminal has focus.
2. Click exactly on the toast: the click must reach the app beneath; the toast
   must not react.
3. If a touchscreen is available, tap the toast: same result. If unavailable,
   record the test as not executed and rely on the protocol guarantee.
4. Type on the keyboard while the toast is visible: input must continue to the
   focused app; the overlay must not take focus.
5. Use a gamepad in the game while the toast is visible: the game must receive
   every button/axis event (no `EVIOCGRAB`). Verify the menu still summons with
   the combo and that pad navigation works after opening it.
6. Repeat with the menu open over a toast: pointer/keyboard pass-through
   remains (the existing menu is pad-only), and pad grab works for the menu.

---

## 7. IPC and socket robustness

### Protocol

Line-based, one command per line, one command per connection:

```
show menu | show hud | hide | toggle | quit
notify {"kind":"trophy","level":"gold","title":"...","description":"...","duration_ms":7000}
notify {"title":"Update available","description":"..."}
notify hello world                  # legacy: generic, title only
```

The `notify` payload starts after the command token. If it starts with `{`, it
must parse as JSON; invalid JSON is an error (it is never silently treated as
plain text). Otherwise it is a generic title.

Wire object:

```jsonc
{
  "kind": "trophy",         // optional: "generic" (default) | "trophy"
  "level": "gold",          // required for trophy, ignored for generic
  "title": "...",           // required
  "description": "...",     // optional
  "icon": "/path/to.png",   // optional, validated, never opened in POC
  "duration_ms": 7000,      // optional, finite; 0 rejected; >30000 clamped
  "id": "game:trophy-id"    // optional dedupe key
}
```

`ipc::IpcMsg` becomes `Notify(crate::notify::Notification)`. The core enum
loses `Notify`.

### Acknowledgement

- `ok` is written **after** successful validation, `Center::push`, and (for a
  newly visible/replaced current item) successful timer arming: the
  notification was accepted into the queue and has a working expiry. It does
  not mean "displayed".
- `err <reason>` means no notification from this request remains enqueued or
  visible. The timer-registration failure case (`err timer unavailable`, §5)
  clears the queue first, so this remains true.
- If a pending notification had to be dropped due to overflow, the response is
  still `ok` (documented queue policy).
- If writing the response fails because the client disconnected after sending,
  the command remains applied. The write error is ignored/logged, never rolled
  back.

### Connection handling

- The listener stays non-blocking; accepted streams are explicitly left in
  blocking mode with short read/write timeouts.
- Read **exactly one line**, process it, write one response, then close. Extra
  lines from the same connection are ignored; no persistent connections.
- A client that connects and sends nothing, or stalls mid-line, must not freeze
  the daemon indefinitely: set `read_timeout` (≈250 ms) and `write_timeout` on
  the accepted stream. On timeout, close (best-effort `err timeout`).
- **This bounds, but does not eliminate, event-loop blocking.** The accept and
  I/O run synchronously on the calloop thread, so a stalled client can delay a
  loop iteration by up to roughly the read timeout plus the write timeout. That
  delay can skip a toast animation frame or briefly postpone a timer callback.
  The POC accepts this as a trade-off: clients are local and expected to send a
  short line immediately, and a bounded hiccup is preferable to the complexity
  of a client registry.
- If testing shows noticeable stalls, the future solution is to register each
  accepted client as a non-blocking calloop source with per-client buffers and
  a deadline, rather than adding threads. That is explicitly out of the POC.
- EOF / zero-byte connection: close silently.
- Read errors are logged; they do not change notification state.

### Bounded reads

Do not use `BufReader::lines()`. Read at most **8192 bytes of content + the
terminating newline**:

```rust
const MAX_LINE: usize = 8192; // content bytes, excluding the newline
let mut buf = Vec::new();
let n = (&mut reader).take(MAX_LINE + 2).read_until(b'\n', &mut buf)?;
let complete = buf.last() == Some(&b'\n');
if n > MAX_LINE + 1 || !complete {
    // reject as oversize; the rest of the line was never read/allocated
}
```

The oversized line is rejected after reading at most ~8 KiB, so the daemon
never allocates an unbounded request. The connection is closed without
draining the remaining bytes.

### Socket permissions

After binding `$XDG_RUNTIME_DIR/overlayd.sock`, set mode `0600` via
`PermissionsExt`. `XDG_RUNTIME_DIR` is already per-user, but this makes the
intent explicit and protects against a misconfigured runtime directory. The
existing remove-on-shutdown behavior is unchanged.

### Validation and panic safety

- `serde_json` errors become `err invalid json: ...`; no `unwrap`/`expect` on
  client input anywhere.
- Field limits and enum values are checked before building a `Notification`
  (see §3). `panic = "abort"` makes an input-triggered panic fatal, so the
  parser must be total for arbitrary bytes (invalid UTF-8 must be handled as
  an error, not a panic).
- Unknown JSON fields are ignored. Trailing non-whitespace after the JSON
  object is an error.

### CLI

```sh
overlayd ctl trophy --level gold --title "Master of the Wild" \
                    --description "Complete every shrine" [--duration-ms 7000] \
                    [--icon PATH] [--id game:trophy]
overlayd ctl notify --title "Update available" --description "..." \
                    [--duration-ms 4000] [--icon PATH] [--id ...]
overlayd ctl send '<raw json>'          # daemon-friendly escape hatch
overlayd ctl notify hello world         # legacy text
```

Manual argument parsing (no `clap`). Per subcommand:

- `trophy`: always structured; requires `--level <bronze|silver|gold|platinum>`
  and `--title`; accepts `--description`, `--duration-ms`, `--icon`, `--id`.
  Positional arguments are rejected.
- `notify`: if the first argument starts with `--`, structured mode with
  `--title` plus `--description`, `--duration-ms`, `--icon`, `--id` (generic
  kind); otherwise every remaining argument is joined as a legacy plain-text
  title. Use `trophy` or `send` for trophy/kind-specific payloads.
- `send`: forwards the single argument verbatim to the daemon; no client-side
  validation, JSON parsing, or rewriting.

All three send a `notify <json>` (or `notify <text>`) line, print the daemon
response, and exit non-zero on `err` so scripts can detect rejection. `send`
does no client-side validation; the daemon is the authority.

Achievements-daemon integration options (documented in `README.md`):
1. spawn `overlayd ctl trophy ...` (stable, simplest);
2. write one JSON line to the socket and read `ok`, then close.

`station-achievementd` uses option 2. It sends a bronze trophy toast for every
first unlock, copying the title and description from `achievements.toml`; its
points are not graded into tiers or displayed yet:

```sh
printf '%s\n' 'notify {"kind":"trophy","level":"bronze","title":"Headcrab Killer","description":"Kill 50 headcrabs","id":"achievementd:alice:half-life:headcrab-killer"}' \
  | socat - "UNIX-CONNECT:$XDG_RUNTIME_DIR/overlayd.sock"
```

```python
import json, os, socket
payload = {
    "kind": "trophy",
    "level": "bronze",
    "title": "Headcrab Killer",
    "description": "Kill 50 headcrabs",
    "id": "achievementd:alice:half-life:headcrab-killer",
}
path = os.path.join(os.environ["XDG_RUNTIME_DIR"], "overlayd.sock")
with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
    s.settimeout(0.25)
    s.connect(path)
    s.sendall(("notify " + json.dumps(payload) + "\n").encode())
    print(s.recv(128).decode().strip())
```

Send exactly one command per connection and close after reading the response;
extra lines are ignored, and the daemon's read/write timeout is about 250 ms.

---

## 8. Presentation

### Card (`ui/notify.slint`)

Replace the unused `NotifyWindow` with:

```slint
export component ToastCard inherits Rectangle {
    width: 380px;
    height: 96px;
    // 0 = generic, 1 = trophy.
    in property <int> kind: 0;
    // 0 = bronze, 1 = silver, 2 = gold, 3 = platinum.
    in property <int> level: 0;
    in property <string> title: "";
    in property <string> description: "";
    // Fixed POC layout; no image property yet.
}
```

Integer properties are used instead of exported Slint enums so the Rust side
maps the model with `kind_index()` / `level_index()` and keeps a single source
of truth in `src/notify`.

Layout: 380×96 px card, top-right, rounded 10 px, background `#1e1e24f2`.

- Placeholder: the 64×64 rounded game/app icon and its 28 px `image` glyph
  (`U+E3F4`) are commented out in `ui/notify.slint` for now. No space is
  reserved for it; re-enabling it requires restoring the previous x positions.
  `icon` from IPC is not rendered.
- Trophy marker, at the left edge and inline with the title:
  - trophy: 22 px trophy glyph (`U+EA23`) tinted by level; no level label;
  - generic: no trophy marker.
- Text: title (20 px, white, `overflow: elide`) and description (14 px,
  `#b8b8c8`, word-wrapped, max two lines if `max-lines` is available in Slint
  1.19; otherwise fixed-height with elide). Trophy text starts at x=48 px, to
  the right of the inline glyph; generic text starts at x=16 px.
- Level colours: bronze `#cd7f32`, silver `#c0c0c0`, gold `#ffd700`, platinum
  `#9ad9ff`.

The trophy glyph colour conveys the level; no separate per-level artwork is
needed.

### Root (`ui/overlay.slint`)

- Import `ToastCard` from `notify.slint`.
- Add `in property <bool> menu_visible: false;` and gate the fullscreen dim
  rectangle, clock and bottom bar on it. It is true for `Hud` and `Interactive`
  (the existing overlay chrome), false for `Hidden` and toast-only.
  **Without this, a toast would black out the screen.**
- Add properties `toast_visible`, `toast_kind`, `toast_level`, `toast_title`,
  `toast_description`, plus `toast_slide: float` (0 = on-screen, 1 = off-screen
  right). Rust writes `toast_slide` on a 16 ms calloop timer and commits the
  buffer immediately; there is no Slint `animate` block or Slint `Timer` because
  their clock is not driven reliably by this custom Wayland platform.
- Place the card:

```slint
ToastCard {
    x: parent.width - 380px - 24px + toast_slide * 428px;
    y: menu_visible ? 64px : 24px;  // below the clock when the menu is up
}
```

- Toast-only mode: `menu_visible == false`, so only the card paints on a
  transparent surface. Menu + toast: chrome, clock and card coexist.

### Icon semantics

- `icon` on the wire is **notification-specific artwork** (e.g. a trophy image
  supplied by the achievements daemon). The POC validates it but deliberately
  never opens/reads the path: IPC must not become an arbitrary-file-read
  primitive.
- The 64×64 tile is the **source application/game icon** placeholder. It is
  generic in the POC.
- Future (not part of this wire format or POC): add an optional
  `source_icon` for the game icon, keep `icon` for notification-specific art,
  load only from a trusted directory with size limits and caching. Do not add
  fields now.

### Sound cue

A single fixed audio cue is played whenever a notification is **presented**
(first activation, current replacement, or queue promotion). Queued items and
pending replacements are silent because nothing becomes visible.

The cue is a real WAV file. `assets/notification.wav` is committed as-is and
embedded into the binary with `include_bytes!` as an always-available fallback.
There is no generation script. An installed replacement is preferred, in this
order:

1. `notification.wav` next to the running executable.
2. `/usr/share/overlayd/notification.wav` (the Debian package installs it
   here).

A candidate is used only if it is a valid RIFF/WAVE file under 16 MiB; bad
files are logged and skipped. The sound is selected once at daemon startup, so
replacing the installed file requires a daemon restart. There is no IPC field
for sound selection, and no per-notification sound choice.

The selected bytes are streamed on stdin to `pw-play`, falling back to `paplay`
and then `canberra-gtk-play`. Playback is handed to a short-lived helper thread
and the cue is scheduled on a later event-loop turn, after the surface is shown
and its first slide frame has been committed. Spawning or waiting for an audio
player therefore never delays the toast's appearance or stalls the animation.
Playback is best-effort: a missing player or audio server is logged and ignored.

### Fonts and reproducible subsetting

The runtime path stays `ui/fonts/MaterialSymbolsRounded.ttf` (referenced by
Slint and registered in `src/wl/platform.rs`). Slint's build pre-rasterizes
glyphs referenced by the `.slint` files; no runtime font loading is added.

The runtime font is a **generated subset** and must never be used as the
source for regenerating itself — it cannot add glyphs it does not contain.
Reproducibility lives in:

- `ui/fonts/README.md` — provenance, pinned URL, SHA-256 and license record.
- `ui/fonts/subset-icons.sh` — downloads the pinned canonical variable font
  when absent, verifies the SHA-256, pins the axes, runs `pyftsubset`, and
  asserts that all six required codepoints exist. It fails closed.
- `ui/fonts/source/` — optional cache for the downloaded variable font. It is
  not committed (≈15 MB); the pinned URL + checksum is the reproducible
  reference.

Codepoints present in the generated subset (the generic bell is retained in the
subset but is no longer rendered):

| purpose | Material name | codepoint |
|---|---|---|
| home (existing) | `home` | `U+E9B2` |
| volume (existing) | `volume_off` | `U+E04F` |
| close (existing) | `close` | `U+E5CD` |
| trophy | `emoji_events` | `U+EA23` |
| generic notification (unused) | `notifications` | `U+E7F5` |
| placeholder icon | `image` | `U+E3F4` |

The canonical source is the Material Symbols Rounded **variable** font, pinned
by URL and SHA-256 in `ui/fonts/README.md`. The script instances it
deterministically at `FILL=0, GRAD=0, opsz=24, wght=400` before subsetting, so
the output has no `fvar` and is byte-stable for a given fontTools version. The
repository root `LICENSE` is Apache-2.0 and covers the icon font; the README
records the upstream attribution and the exact pinned checksum.

Verification after generation: the script asserts every required codepoint is
in the generated cmap; the output is ~2.5 KB. Visual checks for all six glyphs
remain part of the M3 test matrix.

---

## 9. File-by-file changes

| file | change |
|---|---|
| `Cargo.toml` | add `serde_json`; remove the `mod-notify` feature (notifications are a global subsystem and the Slint card is always compiled). `mod-menu` unchanged. |
| `src/notify/mod.rs` | **new**: `Kind`, `TrophyLevel`, `Notification`, `Center`, `Change`, duration constants, validation helpers, unit tests |
| `src/ipc.rs` | `Notify(Notification)`; JSON/legacy parsing; `WireNotification`; bounded line reader; read/write timeouts; `0600`; one command per connection; tests |
| `src/core/mod.rs` | `State.notification`; `Event::NotificationVisible`; `Command::{ShowSurface, HideSurface, ApplyMenu}`; remove `IpcMsg::Notify` and `Command::Redraw`; transition tests |
| `src/wl/app.rs` | `Center` + timer + generation; push/expiry/replacement; `hide_menu` vs `hide_overlay`; split `ensure_surface` / `apply_menu` / `destroy_surface`; toast props; IPC routing; pad grab decision; deferred notification sound trigger |
| `src/audio.rs` | installed/embedded notification WAV selection, detached `pw-play`/`paplay`/`canberra-gtk-play` playback; `wpctl` volume and mute control |
| `assets/notification.wav` | committed WAV cue; embedded as fallback and installed to `/usr/share/overlayd/` |
| `src/modules/mod.rs` | stop registering the notify module; menu registration unchanged |
| `src/modules/notify/mod.rs` | delete (inert placeholder; notifications are no longer a `Module`) |
| `src/main.rs` | `mod notify;`; CLI flags for `trophy`, structured `notify`, `send`; usage text; non-zero exit on `err` |
| `ui/notify.slint` | `ToastCard` with integer kind/level properties and real glyphs |
| `ui/overlay.slint` | `menu_visible` gating; toast properties; imported card; mirrored slide-in/out |
| `ui/fonts/source/` | optional, uncommitted cache for the pinned canonical variable font |
| `ui/fonts/README.md` | **new**: pinned URL, SHA-256 and license record |
| `ui/fonts/subset-icons.sh` | **new**: reproducible subset from the canonical source |
| `ui/fonts/MaterialSymbolsRounded.ttf` | regenerated six-glyph runtime subset (same path name) |
| `docs/notifications.md` | this document |
| `README.md` | CLI and achievements-daemon integration examples |

No functional changes: `src/wl/platform.rs` (only its font doc comment was
updated), `packaging/*` (no config additions), `src/pad/*` (grab calls only
relocated), `src/config.rs` (no notification settings in the POC). Also
updated: `Cargo.toml` (`license = "Apache-2.0"` to match the root `LICENSE`),
`.gitignore` (ignore the downloaded font cache) and `PLAN.md` (remove the stale
`mod-notify` module mention).

---

## 10. Milestones and acceptance criteria

Estimate: ~2 focused days optimistic, plus 0.5–1 day for Wayland/compositor
verification and font provenance. The estimate is not a commitment to skip the
acceptance checks.

### M1 — Model, validation, JSON, IPC, unit tests

- `src/notify` model/queue, duration constants, ID replacement, overflow.
- `src/ipc` JSON + legacy parsing, validation, bounded reader, socket perms,
  timeouts, one command per connection.
- Unit tests: valid/invalid payloads, lengths, duration rules, IDs, overflow,
  malformed/oversized input, and the bounded line reader driven by an in-memory
  reader (no socket, no display).

**Done when:** `cargo test` passes for all parser/queue cases, including
oversized input rejected with bounded allocation, and malformed input never
panics. No UI required.

### M2 — State representation, queue lifecycle, timers

- Core two-dimension state, new commands, full transition matrix tests.
- `App` wiring: `Center`, generation-guarded timer, operations, surface split.
- Core flag synchronization; menu/notification operation separation.

**Done when:** core unit tests cover every row in §4; a manual
`overlayd ctl send '{"title":"hi"}'` causes the layer surface (not yet the
styled card) to appear and disappear at the right times, verified via
`WAYLAND_DEBUG=1`/logs and RSS; and menu open/close does not destroy an active
notification. Visual correctness and the toast card are M3.

### M3 — Slint presentation, icon subset, animation, sound, Wayland input behavior

- `ToastCard`, `menu_visible` gating, level colours, inline trophy glyph, mirrored
  slide-in/out.
- Bundled/installed WAV cue on presentation, best-effort and non-blocking (§8).
- Canonical font source + script + regenerated subset (or documented fallback).
- Passivity verification: pointer, touch (if available), keyboard, gamepad,
  menu-over-toast.

**Done when:** all levels and generic render correctly at 640×360 and 1080p;
toast-only shows no dim/bar/clock; a click on the toast reaches the app below;
keyboard focus stays with the game; gamepad input continues during a toast;
the menu still works normally. KWin and the target labwc are checked, or an
untested compositor is explicitly recorded.

**Schedule risks:** empty-input-region verification across compositors and
access to the target hardware; canonical font source/license availability.

### M4 — CLI, docs, integration, hardening

- `trophy` / `notify` / `send` CLI, exit codes, README integration examples.
- Rapid successive notifications, daemon disconnect, stalled client, oversized
  line, malformed JSON, queue overflow, explicit hide.
- Final regression pass on existing menu behavior.

**Done when:** a separate process (standing in for the achievements daemon)
triggers generic and trophy notifications using only documented commands; the
full test matrix below passes; idle CPU/RSS return to baseline after the toast.

---

## 11. Test plan

### A. No display required (`cargo test`)

**Parsing / validation**
- Generic with title only; generic with description/duration/icon/id.
- Trophy with each level; trophy missing level; invalid level.
- Unknown kind; invalid JSON; JSON array/scalar; trailing data.
- Missing/empty title; title at 256 and 257 chars; description at 512/513.
- `duration_ms` absent (defaults), 1, 30000, 30001 (clamped), 0 (rejected).
- `icon` accepted but never opened; oversized/empty id; whitespace-only id.
- Legacy `notify hello world`; `notify {"title":"x"}`.
- Oversized line at the boundary (8192 content accepted, 8193 rejected) and a
  line with no newline.
- Invalid UTF-8 and arbitrary bytes do not panic.

**Queue**
- FIFO order; one current at a time.
- 8 pending + a 9th new notification drops the oldest pending; current kept.
- 8 pending + a duplicate pending ID updates in place, no drop, same position.
- Duplicate current ID replaces content, stays current, returns
  `ReplacedCurrent` (timer reset is App's responsibility).
- Duplicate pending ID preserves queue position.
- No-ID repeats are not deduplicated.
- `advance` promotion order; `clear` empties both; invariant pending ⇒ current.

**Core state**
- Every row of the §4 transition matrix.
- `Hide` while toast-only is a no-op (menu already hidden).
- Menu close with a toast emits only `ApplyMenu(Hidden)`.
- Menu close without a toast emits `ApplyMenu(Hidden)` + `HideSurface`.
- `last_visible` only tracks `Hud`/`Interactive`; `Toggle` from toast-only
  opens it.
- `NotificationVisible` idempotence.

**Timer failure**
- With an injected timer-registration error, a push clears current and pending,
  clears toast properties, and emits exactly one `NotificationVisible(false)`
  (surface hides only if the menu is `Hidden`).
- A second push under the same persistent failure follows the same policy; it
  does not re-enter expiry/promotion and does not drain through the queue.

### B. Wayland / compositor (manual or scripted integration)

**Click-through and focus**
- Click on the toast area: the underlying app receives the click.
- Touch on the toast: underlying app receives the touch (or mark unverified if
  no touchscreen).
- Keyboard typing goes to the focused app while the toast is visible.
- Gamepad events reach the game during a toast (no `EVIOCGRAB`; verify with a
  game or a second evdev reader).
- Summon combo opens the interactive menu; pad navigation and grab work after
  opening, even if `show hud` was used previously.
- Pointer/keyboard behavior with the menu open over a toast is unchanged
  (menu is pad-only).

**Lifecycle**
- Hidden → generic; hidden → each trophy level.
- Hud + toast, Interactive + toast; expiry while the menu is open leaves the
  menu visible.
- Menu opens over a toast; menu closes over a toast without dismissing it.
- `Toggle` from toast-only opens the menu; explicit `hide` clears the toast and
  the queue and destroys the surface.
- Queue promotion (3 rapid notifications): each item slides out then the next
  slides in, with no in-place content swap; replacement of the current resets
  the timer; replacement of a pending item preserves its position.
- Expiry plays the slide-out in reverse and the surface survives until it
  finishes; a notification arriving mid-exit cancels the hide and slides back
  in without a flicker.
- Surface creation/destruction observed via `WAYLAND_DEBUG=1`; no surface and
  near-baseline RSS when idle.
- Toast-only paints no dim, clock or bottom bar.

**Visual / font**
- All user-facing UI strings are Brazilian Portuguese; code, comments and docs
  stay in English.
- All four trophy levels show the correct colour; no level label is rendered.
  The trophy glyph is inline with the title; generic has no trophy marker.
- Focused bottom-bar button shows its label (`INÍCIO`, `VOLUME`, `ENERGIA`,
  `FECHAR`) above the icon.
- The trophy glyph renders from the generated subset; the placeholder icon
  block is currently commented out, but its `image` glyph codepoint is retained
  in the subset for when it is re-enabled.
- Re-run the subset verification: the generated cmap contains all six required
  codepoints and the output size is in the expected ~2 KB range.
- Long title at the limit elides; long description wraps within the card.
- If the source font is unavailable: primitives fallback renders acceptably
  and is documented.

### C. IPC robustness (needs the daemon, hence a display)

- `ok` is returned for accepted notifications; `err` for invalid ones.
- Malformed JSON, unknown kind, bad level, missing title.
- Oversized line (> 8 KiB) is rejected without hanging or unbounded memory.
- Stalled client (connect, send nothing) delays the loop by no more than the
  configured read plus write timeout, then the connection closes; the daemon
  continues. Record the observed worst-case stall and whether an animation
  frame or timer callback was visibly delayed (POC trade-off, §7).
- Client disconnects before reading `ok`: notification still applied, daemon
  continues.
- Two commands on one connection: only the first is processed; the connection
  closes.
- 20 rapid connections/notifications: queue bounded at 8 pending; overlay stays
  responsive.

**CLI**
- `trophy` builds the documented JSON; missing `--level`/`--title` and stray
  positional args exit non-zero without sending.
- `notify --title ...` builds JSON; `notify hello world` sends the legacy text
  form; `notify '{"title":"hi"}'` produces the same line as `send` and is parsed
  as JSON by the daemon (the `{` prefix decides this, not the CLI subcommand).
  Raw JSON examples use `send` to make the intent explicit.
- `send` forwards its argument verbatim, including invalid JSON, so the daemon
  response (`err ...`) is exercised end to end.

### D. Regression

- Menu entrance animation, submenu state resets, focus, power/volume flows.
- Pad grab/release on menu open/close; no grab during toast/Hud.
- Idle CPU ~0% and RSS return after the toast.

---

## 12. Risks and mitigations

| risk | impact | mitigation |
|---|---|---|
| Core `Command` refactor touches existing show/hide paths | menu regressions (grab, animation, submenus) | audit all `hide_overlay` call sites; map to `hide_menu` unless explicit hide; regression checklist in M4 |
| Empty input region regressing to `set_input_region(None)` | toast/menu steals pointer, touch | keep the existing `Region::new` + `Some(empty)` code; explicit manual click-through test; document the `None` trap |
| Compositor differences (labwc vs KWin) | click-through/behavior mismatch on target | test on the actual Pi/labwc; record any untested compositor |
| Shared surface for menu and toast | future pointer-driven menu cannot coexist with click-through toast | accepted POC limitation; separate surface is future work |
| Canonical font source/license unavailable | cannot add trophy/notification glyphs reproducibly | vendor/verify source and record provenance; otherwise use primitives fallback |
| Blocking IPC client | bounded event-loop stall (up to ~read + write timeout), possible skipped animation frame | one command per connection + read/write timeouts + bounded read; measure the stall with a stalled client; non-blocking calloop clients are the documented future fix if it is noticeable |
| Surface churn per toast | flicker/latency on Pi | measure first; if needed, optimize buffer/surface reuse without changing the visibility semantics |
| Timer/generation bugs | wrong notification expires | generation guard, re-arm on replacement/promotion, tests for replacement and menu interaction |
| Queue overflow drops a pending toast | daemon may not know an older item was skipped | documented policy; `ok` means accepted; overflow is bounded |
| Slint enum/`max-lines` API differences in 1.19 | UI compile/plumbing friction | verify against pinned Slint; fall back to int properties/fixed-height elide if needed |
| Untrusted IPC input under `panic = "abort"` | daemon crash | total parser, length limits, no unwraps, malformed-input tests |

---

## 13. Definition of done

- Generic and trophy notifications (all four levels) show title, description,
  placeholder icon and level trophy, triggered from another process. Each
  presented item, including queue promotions, plays both slide animations.
- Every notification has a finite duration; the queue always drains; no sticky
  state can block it.
- One visible toast, FIFO pending queue capped at 8, oldest pending dropped on
  overflow, current never dropped, ID replacement rules specified and tested.
- Surface is visible iff the menu is visible or a notification is active;
  menu close leaves an active toast; explicit `hide` clears all.
- Pointer, touch, keyboard and gamepad input reach the underlying application
  during a toast; the menu still works normally.
- Timer arms/resets/cancels correctly; stale callbacks cannot expire a newer
  notification; the Wayland event loop stays single-threaded. The fixed sound
  cue fires on presentation only, on a detached helper thread, and cannot
  delay the toast.
- IPC is bounded, timed, `0600`, one command per connection; malformed,
  oversized and stalled input cannot crash the daemon or stall it beyond the
  documented read+write timeout bound; `ok` means accepted.
- If timer registration fails, all notifications are cleared and the toast is
  never left visible without an expiry mechanism.
- Icon glyphs come from a reproducible subset generated from a canonical
  source with recorded provenance, or the documented primitives fallback is in
  use.
- No POC out-of-scope feature (§1) is implemented.
- Unit and manual test matrices pass; `README.md` documents daemon integration.

---

## 14. Readiness

Implementation is complete. The font provenance check is resolved: the
canonical variable font is pinned by URL and SHA-256 in `ui/fonts/README.md`,
and `ui/fonts/subset-icons.sh` regenerates the six-glyph subset from it.

Still required on real hardware (§11.B): verify click-through with the empty
input region on the target labwc/Pi; KWin was validated previously. Record any
compositor that cannot be tested. No other design questions remain.
