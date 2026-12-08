#!/usr/bin/env bash
#
# Build a release archive for one Rust target.
#
#   scripts/package-release.sh <target> <path-to-upx> <output-dir>
#
# The archive layout is stable and contains no version number:
#
#   upx/
#   ├── upx
#   ├── config.toml
#   ├── universal-proxy.service
#   └── LICENSE

set -euo pipefail

usage() {
    echo "usage: $0 <target> <path-to-upx> <output-dir>" >&2
    exit 2
}

[ $# -eq 3 ] || usage
TARGET="$1"
BINARY="$2"
OUTPUT_DIR="$3"

case "$TARGET" in
    x86_64-unknown-linux-musl)    ASSET="upx-linux-amd64.tar.gz" ;;
    aarch64-unknown-linux-musl)   ASSET="upx-linux-arm64.tar.gz" ;;
    x86_64-apple-darwin)          ASSET="upx-darwin-amd64.tar.gz" ;;
    aarch64-apple-darwin)         ASSET="upx-darwin-arm64.tar.gz" ;;
    x86_64-pc-windows-msvc)       ASSET="upx-windows-amd64.zip" ;;
    *)
        echo "unsupported release target: $TARGET" >&2
        exit 1
        ;;
esac

[ -f "$BINARY" ] || {
    echo "binary not found: $BINARY" >&2
    exit 1
}
for required in deploy/config.toml deploy/universal-proxy.service LICENSE; do
    [ -f "$required" ] || {
        echo "missing release file: $required" >&2
        exit 1
    }
done

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

STAGING="$(mktemp -d "${TMPDIR:-/tmp}/upx-package.XXXXXX")"
trap 'rm -rf "$STAGING"' EXIT
mkdir -p "${STAGING}/upx" "$OUTPUT_DIR"

case "$TARGET" in
    *windows*)
        cp "$BINARY" "${STAGING}/upx/upx.exe"
        ;;
    *)
        cp "$BINARY" "${STAGING}/upx/upx"
        chmod 0755 "${STAGING}/upx/upx"
        ;;
esac
cp deploy/config.toml "${STAGING}/upx/config.toml"
cp deploy/universal-proxy.service "${STAGING}/upx/universal-proxy.service"
cp LICENSE "${STAGING}/upx/LICENSE"
chmod 0644 "${STAGING}/upx/config.toml" \
    "${STAGING}/upx/universal-proxy.service" \
    "${STAGING}/upx/LICENSE"

OUTPUT_DIR="$(cd "$OUTPUT_DIR" && pwd)"
OUTPUT="${OUTPUT_DIR}/${ASSET}"
rm -f "$OUTPUT"

case "$ASSET" in
    *.zip)
        command -v zip >/dev/null 2>&1 || {
            echo "zip is required to package ${ASSET}" >&2
            exit 1
        }
        (cd "$STAGING" && zip -X -q -r "$OUTPUT" upx)
        ;;
    *.tar.gz)
        if tar --version 2>/dev/null | grep 'GNU tar' >/dev/null; then
            tar --sort=name --mtime='@1577836800' --owner=0 --group=0 \
                --numeric-owner -czf "$OUTPUT" -C "$STAGING" upx
        else
            COPYFILE_DISABLE=1 tar -czf "$OUTPUT" -C "$STAGING" upx
        fi
        ;;
esac

echo "$OUTPUT"
