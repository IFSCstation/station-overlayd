# station-overlayd
station-overlayd is IFSCStation's overlay daemon.

## Features:
- Notifications
- Volume
- Close current game (TODO)
- Check running game trophies (TODO)

## Notifications

Notifications are toast cards drawn on the overlay's single click-through surface. One toast is visible at a time; up to eight more wait in FIFO order, and the oldest pending toast is dropped when the queue is full.

Send notifications with the daemon's `ctl` subcommand while the daemon is running:

```sh
# Generic toast
overlayd ctl notify --title "Update available" \
  --description "Restart to finish installing" --duration-ms 5000

# Trophy toast
overlayd ctl trophy --level gold \
  --title "Achievement Unlocked" --description "Complete every shrine"

# Legacy plain text (generic toast, title only)
overlayd ctl notify "Hello from a game"

# Raw JSON payload
overlayd ctl send '{"kind":"trophy","level":"platinum","title":"Master","description":"All done"}'
```

`--level` accepts `bronze`, `silver`, `gold`, or `platinum`. Generic toasts last 4 seconds by default and trophy toasts 7 seconds.

`--duration-ms` must be greater than 0 and is capped at 30 seconds. Titles are limited to 256 characters and descriptions to 512. An optional `--id` replaces the current or pending toast with the same ID.

`--icon` is accepted but the POC renders a placeholder instead of loading the path.

The daemon listens on `$XDG_RUNTIME_DIR/overlayd.sock`, accepting one bounded command per connection. To customize the sound, replace `notification.wav` next to the executable or `/usr/share/overlayd/notification.wav`with a valid WAV and restart the daemon. See `docs/notifications.md` for the full protocol, queue rules, and lifecycle details.

## Achievementd integration

`station-achievementd` sends a first-time unlock directly to the socket above:

```text
notify {"kind":"trophy","level":"bronze","title":"Headcrab Killer","description":"Kill 50 headcrabs","id":"achievementd:<user>:<game>:<trophy>"}
```

The title and description are copied from achievementd's `achievements.toml`.
The `bronze` level is temporary: achievementd has points, not trophy tiers, so
no points-to-level grading is implemented yet. The notification is best-effort;
achievementd logs failures if overlayd is not running and continues normally.
