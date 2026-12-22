#!/usr/bin/env bash
# Build a self-contained BlobTerm AppImage:  dist/BlobTerm-<arch>.AppImage
#
#   scripts/build_appimage.sh            # uses ./.venv (created if missing)
#
# Also packs the Firefox extension:      dist/send-to-blobterm.xpi
#   APPIMAGETOOL=/path/to/appimagetool scripts/build_appimage.sh
#
# Steps: PyInstaller one-dir bundle -> AppDir (AppRun, .desktop, icon) -> appimagetool.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
PROJECT_DIR="$ROOT"
DIST_DIR="$ROOT/dist"
cd "$ROOT"

ARCH="$(uname -m)"
VERSION="$(sed -n 's/^__version__ = "\(.*\)"/\1/p' src/blobterm/__init__.py)"
BUILD="$ROOT/build/appimage"
APPDIR="$BUILD/BlobTerm.AppDir"
OUT="$DIST_DIR/BlobTerm-${ARCH}.AppImage"
XPI="$DIST_DIR/send-to-blobterm.xpi"

log() { printf '\033[1;36m==>\033[0m %s\n' "$*"; }

# -- python environment --------------------------------------------------------
if [[ ! -x .venv/bin/python ]]; then
    log "Creating virtualenv"
    python3 -m venv .venv
fi
PY="$ROOT/.venv/bin/python"
log "Installing build dependencies"
"$PY" -m pip install -q --upgrade pip
"$PY" -m pip install -q -r requirements.txt pyinstaller

# -- appimagetool --------------------------------------------------------------
APPIMAGETOOL="${APPIMAGETOOL:-$(command -v appimagetool || true)}"
if [[ -z "$APPIMAGETOOL" ]]; then
    APPIMAGETOOL="$ROOT/build/tools/appimagetool-${ARCH}.AppImage"
    if [[ ! -x "$APPIMAGETOOL" ]]; then
        log "Downloading appimagetool"
        mkdir -p "$(dirname "$APPIMAGETOOL")"
        curl -fsSL -o "$APPIMAGETOOL" \
            "https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-${ARCH}.AppImage"
        chmod +x "$APPIMAGETOOL"
    fi
fi

# -- PyInstaller bundle -----------------------------------------------------------
log "Cleaning previous build"
rm -rf "$BUILD"
mkdir -p "$BUILD" "$DIST_DIR"

log "Running PyInstaller"
"$PY" -m PyInstaller --noconfirm --clean --windowed \
    --name blobterm \
    --paths src \
    --collect-submodules blobterm \
    --hidden-import pyte \
    --add-data "$ROOT/src/blobterm/resources:blobterm/resources" \
    --exclude-module PySide6.QtWebEngineCore \
    --exclude-module PySide6.QtWebEngineWidgets \
    --exclude-module PySide6.QtQml \
    --exclude-module PySide6.QtQuick \
    --exclude-module PySide6.Qt3DCore \
    --exclude-module PySide6.QtMultimedia \
    --exclude-module PySide6.QtPdf \
    --exclude-module tkinter \
    --distpath "$BUILD/pyinstaller" \
    --workpath "$BUILD/work" \
    --specpath "$BUILD" \
    src/blobterm/app.py

# -- AppDir -------------------------------------------------------------------------
log "Assembling AppDir"
mkdir -p "$APPDIR/usr/bin" "$APPDIR/usr/share/applications"
cp -a "$BUILD/pyinstaller/blobterm/." "$APPDIR/usr/bin/"
cp assets/blobterm.png "$APPDIR/blobterm.png"
ln -sf blobterm.png "$APPDIR/.DirIcon"
for size in 32 48 64 128 256 512; do
    dir="$APPDIR/usr/share/icons/hicolor/${size}x${size}/apps"
    mkdir -p "$dir"
    if [[ $size == 256 ]]; then src=assets/blobterm.png; else src="assets/icons/blobterm-${size}.png"; fi
    cp "$src" "$dir/blobterm.png"
done
cp assets/blobterm.desktop "$APPDIR/blobterm.desktop"
cp assets/blobterm.desktop "$APPDIR/usr/share/applications/blobterm.desktop"

cat > "$APPDIR/AppRun" <<'EOF'
#!/bin/sh
HERE="$(dirname "$(readlink -f "$0")")"
# Start in the directory the AppImage was launched from.
export BLOBTERM_CWD="${BLOBTERM_CWD:-${OWD:-$PWD}}"
exec "$HERE/usr/bin/blobterm" "$@"
EOF
chmod +x "$APPDIR/AppRun"

# -- AppImage -------------------------------------------------------------------------
log "Building AppImage"
rm -f "$OUT"
# --appimage-extract-and-run lets appimagetool run without FUSE (e.g. in containers).
ARCH="$ARCH" "$APPIMAGETOOL" --appimage-extract-and-run --no-appstream "$APPDIR" "$OUT"

log "Built $OUT (v$VERSION, $(du -h "$OUT" | cut -f1))"

# -- Firefox extension ----------------------------------------------------------------
log "Packing Firefox extension"
rm -f "$XPI"
if command -v zip >/dev/null; then
    (cd "$PROJECT_DIR/firefox-extension" && zip -rq -X "$XPI" . -x '.*')
else
    "$PY" -c 'import sys, zipfile, pathlib
src = pathlib.Path(sys.argv[1])
with zipfile.ZipFile(sys.argv[2], "w", zipfile.ZIP_DEFLATED) as z:
    for f in sorted(src.rglob("*")):
        if f.is_file() and not f.name.startswith("."):
            z.write(f, f.relative_to(src))' "$PROJECT_DIR/firefox-extension" "$XPI"
fi
log "Built $XPI ($(du -h "$XPI" | cut -f1))"
