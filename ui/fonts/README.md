# Icon font provenance

Runtime font: `ui/fonts/MaterialSymbolsRounded.ttf`

This is a **generated subset**, not the canonical source. Never use it as the
input for regenerating itself: it only contains the six glyphs listed below.

## Source

- Font: **Material Symbols Rounded** (variable font)
- Upstream: Google Material Design Icons
- URL:
  `https://github.com/google/material-design-icons/raw/master/variablefont/MaterialSymbolsRounded%5BFILL%2CGRAD%2Copsz%2Cwght%5D.ttf`
- SHA-256 of the downloaded variable font:
  `7e74e36533ccee12c2b81e75bfcf3ccf123d3bb7e7e46d65d94445f23db0c97c`
- License: Apache License 2.0, reproduced in the repository root `LICENSE`.
  The upstream project ships the same license for its fonts.
- The exact upstream release/commit was not recorded when the font was first
  introduced. The pinned URL + checksum above are the reproducible reference
  used by this repository; update both together if the source is ever bumped.

The variable font is instanced deterministically at
`FILL=0, GRAD=0, opsz=24, wght=400` before subsetting.

## Regenerating

```sh
./ui/fonts/subset-icons.sh
```

The script downloads the pinned source into `ui/fonts/source/` when it is
absent, verifies the SHA-256, instances the variable font, and writes the
runtime subset. It fails closed if any step or glyph is missing.

Codepoints in the subset (the generic bell is retained but no longer rendered):

| purpose | Material name | codepoint |
|---|---|---|
| home (existing) | `home` | `U+E9B2` |
| volume (existing) | `volume_off` | `U+E04F` |
| close (existing) | `close` | `U+E5CD` |
| trophy | `emoji_events` | `U+EA23` |
| generic notification (unused) | `notifications` | `U+E7F5` |
| placeholder icon | `image` | `U+E3F4` |
