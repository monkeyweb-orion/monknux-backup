#!/usr/bin/env bash
# Build the static binary and its Debian package: packaging/build-deb.sh [amd64|arm64]
# The package goes to dist/. PREBUILT_BIN=path packages an existing binary instead.
set -euo pipefail

cd "$(dirname "$0")/.."
PKG=monknux-backup

case "${1:-$(dpkg --print-architecture)}" in
    amd64|x86_64) ARCH=amd64; TARGET=x86_64-unknown-linux-musl ;;
    arm64|aarch64) ARCH=arm64; TARGET=aarch64-unknown-linux-musl ;;
    *) echo "ERROR: unsupported architecture (expected amd64 or arm64)" >&2; exit 1 ;;
esac
VERSION="$(grep -m1 '^version = ' Cargo.toml | cut -d'"' -f2)"
SOURCE_DATE_EPOCH="${SOURCE_DATE_EPOCH:-$(git log -1 --format=%ct 2>/dev/null || date +%s)}"
export SOURCE_DATE_EPOCH

BIN="${PREBUILT_BIN:-}"
if [ -z "$BIN" ]; then
    cargo build --release --locked --target "$TARGET"
    BIN="${CARGO_TARGET_DIR:-target}/$TARGET/release/$PKG"
fi

STAGE="$(mktemp -d)"
trap 'rm -rf "$STAGE"' EXIT
DOC="$STAGE/usr/share/doc/$PKG"
install -d "$DOC" "$STAGE/DEBIAN"
install -Dm755 "$BIN" "$STAGE/usr/libexec/monknux/$PKG"
install -Dm755 packaging/doctor.d/backup "$STAGE/usr/libexec/monknux/doctor.d/backup"
install -d "$STAGE/usr/lib/systemd/system"
install -m644 packaging/systemd/* "$STAGE/usr/lib/systemd/system/"
install -m644 LICENSE "$DOC/copyright"
install -m644 THIRD-PARTY-LICENSES.md "$DOC/THIRD-PARTY-LICENSES.md"
gzip -9nc CHANGELOG.md > "$DOC/changelog.gz"

cat > "$STAGE/DEBIAN/control" <<EOF
Package: $PKG
Version: $VERSION
Section: admin
Priority: optional
Architecture: $ARCH
Maintainer: Fernando Rodrigues <fernando@monkey.eng.br>
Installed-Size: $(du -k --apparent-size -s "$STAGE/usr" | cut -f1)
Depends: monknux-base, restic (>= 0.18.0), ca-certificates, util-linux
Homepage: https://github.com/monkeyweb-orion/monknux-backup
Description: encrypted off-server backups for Monknux OS
 Daily encrypted backups of files and databases to Cloudflare R2, Amazon S3,
 or compatible storage, with a monthly restore test. Restic does the work.
 .
 This is a beta, not yet tested against real R2 or S3 buckets. Keep another
 backup of anything important.
 .
 Installing it does not turn anything on: run the setup first.
EOF

find "$STAGE" -type d -exec chmod 755 {} +
find "$STAGE/usr/share" "$STAGE/DEBIAN" -type f -exec chmod 644 {} +
install -m755 packaging/postinst packaging/prerm packaging/postrm "$STAGE/DEBIAN/"
find "$STAGE" -exec touch -h -d "@$SOURCE_DATE_EPOCH" {} +

mkdir -p dist
dpkg-deb --root-owner-group -Zxz --build "$STAGE" "dist/${PKG}_${VERSION}_${ARCH}.deb"
