#!/usr/bin/env sh
# Regenerate the runtime Material Symbols Rounded subset from the canonical
# variable font. Never feed the generated subset back into this script.
set -eu

cd "$(dirname "$0")"

src="source/MaterialSymbolsRounded.ttf"
url='https://github.com/google/material-design-icons/raw/master/variablefont/MaterialSymbolsRounded%5BFILL%2CGRAD%2Copsz%2Cwght%5D.ttf'
sha='7e74e36533ccee12c2b81e75bfcf3ccf123d3bb7e7e46d65d94445f23db0c97c'
out="MaterialSymbolsRounded.ttf"
codepoints='U+E9B2,U+E04F,U+E5CD,U+EA23,U+E7F5,U+E3F4'

if [ ! -f "$src" ]; then
    echo "downloading canonical Material Symbols Rounded variable font..." >&2
    mkdir -p source
    curl -L --fail --max-time 120 -o "$src" "$url"
fi

actual=$(sha256sum "$src" | cut -d' ' -f1)
if [ "$actual" != "$sha" ]; then
    echo "checksum mismatch for $src" >&2
    echo "expected $sha" >&2
    echo "actual   $actual" >&2
    exit 1
fi

static=$(mktemp)
subset=$(mktemp)
trap 'rm -f "$static" "$subset"' EXIT

python3 - "$src" "$static" <<'PY'
import sys
from fontTools.ttLib import TTFont
from fontTools.varLib.instancer import instantiateVariableFont

source, output = sys.argv[1], sys.argv[2]
font = TTFont(source)
# Pin every axis so the generated font is deterministic.
instantiateVariableFont(
    font,
    {"FILL": 0, "GRAD": 0, "opsz": 24, "wght": 400},
    inplace=True,
)
# fontTools otherwise writes the current time into head.modified on save.
font.recalcTimestamp = False
font.save(output)
PY

pyftsubset "$static" \
    --unicodes="$codepoints" \
    --no-hinting \
    --desubroutinize \
    --drop-tables+=FFTM \
    --output-file="$subset"

python3 - "$src" "$subset" <<'PY'
import sys
from fontTools.ttLib import TTFont

source_path, subset_path = sys.argv[1], sys.argv[2]
source = TTFont(source_path)
font = TTFont(subset_path)
# pyftsubset also stamps head.modified; inherit the canonical source's
# timestamps so repeated runs produce identical bytes.
font.recalcTimestamp = False
font["head"].created = source["head"].created
font["head"].modified = source["head"].modified
font.save(subset_path)

required = {
    0xE9B2: "home",
    0xE04F: "volume_off",
    0xE5CD: "close",
    0xEA23: "emoji_events",
    0xE7F5: "notifications",
    0xE3F4: "image",
}
cmap = font.getBestCmap()
missing = [name for cp, name in required.items() if cp not in cmap]
if missing:
    raise SystemExit("subset is missing glyphs: " + ", ".join(missing))
PY

mv "$subset" "$out"
chmod 644 "$out"
trap 'rm -f "$static"' EXIT
echo "wrote $out ($(wc -c < "$out") bytes)"
