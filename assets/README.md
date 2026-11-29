# Bundled notification sound

`notification.wav` is the fixed audio cue played when a notification becomes
visible. It is committed as-is; there is no generation script. The file is
embedded into the daemon at compile time with `include_bytes!` in
`src/audio.rs`, so the daemon always has a sound even if no asset was installed.

At startup it prefers a replaceable file in this order:

1. `notification.wav` next to the running executable.
2. `/usr/share/overlayd/notification.wav` (where the Debian package installs
   it).

Replace that file with another valid RIFF/WAVE file under 16 MiB and restart the
daemon to customize the cue. Invalid or oversized files are logged and ignored,
falling back to the embedded copy. The selected bytes are streamed to
`pw-play`/`paplay` on stdin; no path is opened during playback.
