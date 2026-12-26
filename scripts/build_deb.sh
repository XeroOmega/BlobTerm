#!/usr/bin/env bash
# Build a Debian/Ubuntu package:  dist/blobterm_<version>_<arch>.deb
# Uses the system's libraries (no bundled libxkbcommon), so install it with apt:
#   sudo apt install ./dist/blobterm_<version>_<arch>.deb
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"
command -v dpkg-deb >/dev/null || { echo "dpkg-deb not found" >&2; exit 1; }

VERSION="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' Cargo.toml)"
DEB_VERSION="${VERSION//-/\~}"          # 2.0.0-dev -> 2.0.0~dev (sorts before 2.0.0)
ARCH="$(dpkg --print-architecture)"
PKG="$ROOT/build/deb/blobterm"
OUT="${OUT:-$ROOT/dist/blobterm_${DEB_VERSION}_${ARCH}.deb}"

log() { printf '\033[1;36m==>\033[0m %s\n' "$*"; }

log "Building BlobTerm $VERSION (release)"
cargo build --release --locked -p blobterm -p blobterm-sandbox
BIN="${CARGO_TARGET_DIR:-$ROOT/target}/release"

log "Assembling package"
rm -rf "$PKG"
install -Dm755 "$BIN/blobterm" "$PKG/usr/bin/blobterm"
install -Dm755 "$BIN/blobterm-sandbox-init" "$PKG/usr/bin/blobterm-sandbox-init"
install -Dm644 assets/blobterm.desktop "$PKG/usr/share/applications/blobterm.desktop"
for size in 32 48 64 128 256 512; do
    if [[ $size == 256 ]]; then src=assets/blobterm.png; else src="assets/icons/blobterm-${size}.png"; fi
    install -Dm644 "$src" "$PKG/usr/share/icons/hicolor/${size}x${size}/apps/blobterm.png"
done
install -Dm644 LICENSE "$PKG/usr/share/doc/blobterm/copyright"
install -Dm644 CHANGELOG.md "$PKG/usr/share/doc/blobterm/CHANGELOG.md"
install -d "$PKG/usr/share/blobterm"
cp -r firefox-extension chrome-extension "$PKG/usr/share/blobterm/"

SIZE="$(du -sk "$PKG/usr" | cut -f1)"
# The newest glibc symbol version the binaries need (build on an older distro for wider support).
GLIBC="$(objdump -T "$PKG/usr/bin/blobterm" "$PKG/usr/bin/blobterm-sandbox-init" | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -uV | tail -1)"
mkdir -p "$PKG/DEBIAN"
cat > "$PKG/DEBIAN/control" <<EOF
Package: blobterm
Version: $DEB_VERSION
Architecture: $ARCH
Maintainer: XeroOmega <XeroOmega@users.noreply.github.com>
Installed-Size: $SIZE
Depends: libc6 (>= $GLIBC), libxkbcommon0, libxkbcommon-x11-0, libgcc-s1, bubblewrap (>= 0.8)
Recommends: passt, nftables, libvulkan1 | libegl1
Section: utils
Priority: optional
Homepage: https://github.com/XeroOmega/BlobTerm
Description: Terminal that treats commands and output as blobs
 BlobTerm shows each command and its output as a card. It is built for
 pasting AI-generated scripts, and lets AI agents (OpenCode, via MCP) run
 commands in a sandbox limited to one approved project folder.
EOF

mkdir -p "$(dirname "$OUT")"
dpkg-deb --root-owner-group --build "$PKG" "$OUT" >/dev/null
log "Built $OUT ($(du -h "$OUT" | cut -f1))"
