#!/usr/bin/env bash
# Build the BlobTerm AppImage and the browser extensions:
#
#   scripts/build_appimage.sh
#     -> dist/BlobTerm-<arch>.AppImage
#     -> dist/send-to-blobterm.xpi            (Firefox)
#     -> dist/send-to-blobterm-chrome.zip     (Chrome/Chromium, "Load unpacked" or the Web Store)
#
#   APPIMAGETOOL=/path/to/appimagetool  RUNTIME_FILE=/path/to/runtime  to use your own copies.
#
# Steps: cargo release build (RUNPATH $ORIGIN/../lib) -> AppDir with the sandbox
# helper and a matched libxkbcommon + libxkbcommon-x11 pair -> appimagetool.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DIST_DIR="$ROOT/dist"
cd "$ROOT"

ARCH="$(uname -m)"
VERSION="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml)"
BUILD="$ROOT/build/appimage"
APPDIR="$BUILD/BlobTerm.AppDir"
OUT="${OUT:-$DIST_DIR/BlobTerm-${ARCH}.AppImage}"
XPI="$DIST_DIR/send-to-blobterm.xpi"
CRX_ZIP="$DIST_DIR/send-to-blobterm-chrome.zip"

log() { printf '\033[1;36m==>\033[0m %s\n' "$*"; }
die() { printf '\033[1;31merror:\033[0m %s\n' "$*" >&2; exit 1; }

# -- appimagetool + runtime (pinned, checksummed) -------------------------------------
APPIMAGETOOL_VERSION="1.9.1"
APPIMAGETOOL_SHA256_x86_64="ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0"
# The runtime is the first code executed when anyone starts the AppImage, so pin it
# too (appimagetool would otherwise fetch the moving "continuous" build).
RUNTIME_VERSION="20251108"
RUNTIME_SHA256_x86_64="2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d"

fetch_verified() {  # url dest sha256
    local url="$1" dest="$2" sha="$3"
    if [[ -f "$dest" ]] && echo "$sha  $dest" | sha256sum -c --quiet - 2>/dev/null; then
        return 0
    fi
    log "Downloading $(basename "$dest")"
    mkdir -p "$(dirname "$dest")"
    curl -fsSL -o "$dest.part" "$url"
    if ! echo "$sha  $dest.part" | sha256sum -c --quiet -; then
        rm -f "$dest.part"
        die "checksum mismatch for $url – refusing to use it"
    fi
    mv "$dest.part" "$dest"
}
APPIMAGETOOL="${APPIMAGETOOL:-$(command -v appimagetool || true)}"
if [[ -z "$APPIMAGETOOL" ]]; then
    sha_var="APPIMAGETOOL_SHA256_${ARCH}"
    [[ -n "${!sha_var:-}" ]] || die "no pinned appimagetool checksum for $ARCH; set APPIMAGETOOL="
    APPIMAGETOOL="$ROOT/build/tools/appimagetool-${APPIMAGETOOL_VERSION}-${ARCH}.AppImage"
    fetch_verified "https://github.com/AppImage/appimagetool/releases/download/${APPIMAGETOOL_VERSION}/appimagetool-${ARCH}.AppImage" \
        "$APPIMAGETOOL" "${!sha_var}"
    chmod +x "$APPIMAGETOOL"
fi
RUNTIME_FILE="${RUNTIME_FILE:-}"
if [[ -z "$RUNTIME_FILE" ]]; then
    sha_var="RUNTIME_SHA256_${ARCH}"
    [[ -n "${!sha_var:-}" ]] || die "no pinned runtime checksum for $ARCH; set RUNTIME_FILE="
    RUNTIME_FILE="$ROOT/build/tools/runtime-${RUNTIME_VERSION}-${ARCH}"
    fetch_verified "https://github.com/AppImage/type2-runtime/releases/download/${RUNTIME_VERSION}/runtime-${ARCH}" \
        "$RUNTIME_FILE" "${!sha_var}"
fi

# -- libxkbcommon pair -----------------------------------------------------------------
# Both halves must be the same release: a newer libxkbcommon with an older -x11 crashes
# in xkb_x11_keymap_new_from_device. Take the distro's pair, never /usr/local.
MULTIARCH="$(gcc -print-multiarch 2>/dev/null || echo "${ARCH}-linux-gnu")"
LIBDIR=""
for d in "/usr/lib/$MULTIARCH" /usr/lib64 /usr/lib; do
    if [[ -e "$d/libxkbcommon.so.0" && -e "$d/libxkbcommon-x11.so.0" ]]; then LIBDIR="$d"; break; fi
done
[[ -n "$LIBDIR" ]] || die "libxkbcommon.so.0 and libxkbcommon-x11.so.0 not found (install libxkbcommon-x11-0 / libxkbcommon-x11)"
XKB="$(readlink -f "$LIBDIR/libxkbcommon.so.0")"
XKB_X11="$(readlink -f "$LIBDIR/libxkbcommon-x11.so.0")"
pkg_version() {  # file -> version of the package that owns it ("" if unknown)
    local p
    if command -v dpkg-query >/dev/null && p="$(dpkg -S "$1" 2>/dev/null | head -1 | sed 's/: .*//')" && [[ -n "$p" ]]; then
        dpkg-query -W -f='${Version}' "$p"   # e.g. libxkbcommon0:amd64
    elif command -v rpm >/dev/null && rpm -qf "$1" >/dev/null 2>&1; then
        rpm -qf --qf '%{VERSION}-%{RELEASE}' "$1"
    elif command -v pacman >/dev/null; then
        pacman -Qo "$1" 2>/dev/null | awk '{print $NF}'
    fi
}
v1="$(pkg_version "$XKB")"; v2="$(pkg_version "$XKB_X11")"
if [[ -z "$v1" || -z "$v2" ]]; then
    v1="${XKB##*/libxkbcommon.so.}"; v2="${XKB_X11##*/libxkbcommon-x11.so.}"
    log "warning: no package manager to compare versions; comparing file names ($v1 / $v2)"
fi
[[ "$v1" == "$v2" ]] || die "libxkbcommon ($v1) and libxkbcommon-x11 ($v2) in $LIBDIR don't match"
log "Bundling libxkbcommon $v1 from $LIBDIR"

# -- release build ---------------------------------------------------------------------
# Own target dir: the RUNPATH flag would otherwise force a rebuild of ./target.
export CARGO_TARGET_DIR="$ROOT/build/appimage-target"
log "Building BlobTerm $VERSION (release)"
RUSTFLAGS="${RUSTFLAGS:-} -C link-arg=-Wl,-rpath,\$ORIGIN/../lib -C link-arg=-Wl,--enable-new-dtags" \
    cargo build --release --locked -p blobterm -p blobterm-sandbox
BIN="$CARGO_TARGET_DIR/release"
readelf -d "$BIN/blobterm" | grep -q 'RUNPATH.*\$ORIGIN/../lib' || die "RUNPATH missing from the binary"

# -- AppDir ------------------------------------------------------------------------------
log "Assembling AppDir"
rm -rf "$BUILD"
mkdir -p "$APPDIR/usr/bin" "$APPDIR/usr/lib" "$APPDIR/usr/share/applications" "$DIST_DIR"
install -m755 "$BIN/blobterm" "$APPDIR/usr/bin/blobterm"
install -m755 "$BIN/blobterm-sandbox-init" "$APPDIR/usr/bin/blobterm-sandbox-init"
install -m644 "$XKB" "$APPDIR/usr/lib/libxkbcommon.so.0"
install -m644 "$XKB_X11" "$APPDIR/usr/lib/libxkbcommon-x11.so.0"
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
cp LICENSE "$APPDIR/usr/share/LICENSE.blobterm"

# No LD_LIBRARY_PATH: the binary finds its libs via RUNPATH, so nothing leaks into
# your shell. Start in the directory the AppImage was launched from.
cat > "$APPDIR/AppRun" <<'EOF'
#!/bin/sh
HERE="$(dirname "$(readlink -f "$0")")"
export BLOBTERM_CWD="${BLOBTERM_CWD:-${OWD:-$PWD}}"
exec "$HERE/usr/bin/blobterm" "$@"
EOF
chmod +x "$APPDIR/AppRun"

# -- AppImage ------------------------------------------------------------------------------
log "Building AppImage"
rm -f "$OUT"; mkdir -p "$(dirname "$OUT")"
# --appimage-extract-and-run lets appimagetool run without FUSE (e.g. in containers).
ARCH="$ARCH" "$APPIMAGETOOL" --appimage-extract-and-run --no-appstream --runtime-file "$RUNTIME_FILE" "$APPDIR" "$OUT"
log "Built $OUT (v$VERSION, $(du -h "$OUT" | cut -f1))"

# -- browser extensions ---------------------------------------------------------------------
pack() {  # src-dir out.zip
    rm -f "$2"
    if command -v zip >/dev/null; then
        (cd "$1" && zip -rq -X "$2" . -x '.*')
    else
        python3 -I -c 'import sys, zipfile, pathlib
src = pathlib.Path(sys.argv[1])
with zipfile.ZipFile(sys.argv[2], "w", zipfile.ZIP_DEFLATED) as z:
    for f in sorted(src.rglob("*")):
        if f.is_file() and not any(p.startswith(".") for p in f.relative_to(src).parts):
            z.write(f, f.relative_to(src))' "$1" "$2"
    fi
    log "Built $2 ($(du -h "$2" | cut -f1))"
}
pack "$ROOT/firefox-extension" "$XPI"
pack "$ROOT/chrome-extension" "$CRX_ZIP"
