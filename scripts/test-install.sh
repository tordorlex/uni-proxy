#!/usr/bin/env bash
#
# End-to-end test for install.sh using a local HTTP release mirror.
#
# This never talks to GitHub and never writes outside a temporary directory.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/upx-install-test.XXXXXX")"
SERVER_PID=""

cleanup() {
    if [ -n "$SERVER_PID" ]; then
        kill "$SERVER_PID" 2>/dev/null || true
        wait "$SERVER_PID" 2>/dev/null || true
    fi
    rm -rf "$WORK"
}
trap cleanup EXIT

fail() {
    echo "FAIL: $*" >&2
    exit 1
}

sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

case "$(uname -s)" in
    Linux) OS=linux ;;
    Darwin) OS=darwin ;;
    *) fail "unsupported test platform: $(uname -s)" ;;
esac
case "$(uname -m)" in
    x86_64|amd64) ARCH=amd64 ;;
    arm64|aarch64) ARCH=arm64 ;;
    *) fail "unsupported test architecture: $(uname -m)" ;;
esac
ASSET="upx-${OS}-${ARCH}.tar.gz"

make_release() {
    local version="$1" directory="$2"
    rm -rf "$directory"
    mkdir -p "$directory/upx"
    cat > "$directory/upx/upx" <<EOF
#!/usr/bin/env bash
if [ "\${1:-}" = "--version" ]; then
    echo "upx ${version}"
    exit 0
fi
exit 0
EOF
    chmod 0755 "$directory/upx/upx"
    cp "$ROOT/deploy/config.toml" "$directory/upx/config.toml"
    cp "$ROOT/deploy/universal-proxy.service" "$directory/upx/universal-proxy.service"
    cp "$ROOT/LICENSE" "$directory/upx/LICENSE"
    tar -czf "$WORK/$ASSET" -C "$directory" upx
}

LATEST_DIR="$WORK/releases/latest/download"
mkdir -p "$LATEST_DIR"
make_release "9.9.9" "$WORK/staging-v9"
mv "$WORK/$ASSET" "$LATEST_DIR/$ASSET"

printf '%s  %s\n' "$(sha256 "$LATEST_DIR/$ASSET")" "$ASSET" > "$LATEST_DIR/checksums.txt"

PORT_FILE="$WORK/port"
python3 - "$PORT_FILE" <<'PY' &
import socket
import sys

sock = socket.socket()
sock.bind(("127.0.0.1", 0))
with open(sys.argv[1], "w", encoding="utf-8") as handle:
    handle.write(str(sock.getsockname()[1]))
sock.close()
PY
PORT_PID=$!
for _ in $(seq 1 50); do
    [ -s "$PORT_FILE" ] && break
    sleep 0.1
done
kill "$PORT_PID" 2>/dev/null || true
wait "$PORT_PID" 2>/dev/null || true
PORT="$(cat "$PORT_FILE")"

python3 -m http.server "$PORT" --bind 127.0.0.1 --directory "$WORK" >/dev/null 2>&1 &
SERVER_PID=$!
for _ in $(seq 1 50); do
    curl -fsS "http://127.0.0.1:${PORT}/releases/latest/download/checksums.txt" >/dev/null 2>&1 && break
    sleep 0.1
done

INSTALL="$WORK/install"
BASE="http://127.0.0.1:${PORT}/releases"
INSTALL_ARGS=(
    --base-url "$BASE"
    --install-dir "$INSTALL/bin"
    --config-dir "$INSTALL/etc"
    --data-dir "$INSTALL/data"
)

echo "==> dry run"
DRY_OUTPUT="$("$ROOT/install.sh" "${INSTALL_ARGS[@]}" --dry-run)"
printf '%s\n' "$DRY_OUTPUT" | grep -q "$ASSET" || fail "dry run did not mention $ASSET"
printf '%s\n' "$DRY_OUTPUT" | grep -q "$INSTALL/bin" || fail "dry run did not mention the install directory"
VERSION_DRY="$("$ROOT/install.sh" "${INSTALL_ARGS[@]}" --version v9.9.9 --dry-run)"
printf '%s\n' "$VERSION_DRY" | grep -q '/download/v9.9.9/' || fail "versioned dry run used the wrong URL"

echo "==> fresh install"
"$ROOT/install.sh" "${INSTALL_ARGS[@]}"
[ -x "$INSTALL/bin/upx" ] || fail "binary was not installed"
[ "$("$INSTALL/bin/upx" --version)" = "upx 9.9.9" ] || fail "wrong installed version"
[ -f "$INSTALL/etc/config.toml" ] || fail "config was not created"
[ -f "$INSTALL/etc/install.toml" ] || fail "install metadata was not created"
grep -q "install_dir = \"$INSTALL/bin\"" "$INSTALL/etc/install.toml" || fail "bad install metadata"
if [ "$(id -u)" -ne 0 ]; then
    grep -q "$INSTALL/data/admin.sock" "$INSTALL/etc/config.toml" \
        || fail "non-root config should keep the management socket in the data directory"
fi

echo "==> idempotent reinstall"
"$ROOT/install.sh" "${INSTALL_ARGS[@]}" >/dev/null
[ "$("$INSTALL/bin/upx" --version)" = "upx 9.9.9" ] || fail "idempotent install changed the version"

echo "==> upgrade and backup"
CONFIG_HASH="$(sha256 "$INSTALL/etc/config.toml")"
make_release "10.0.0" "$WORK/staging-v10"
mv "$WORK/$ASSET" "$LATEST_DIR/$ASSET"
printf '%s  %s\n' "$(sha256 "$LATEST_DIR/$ASSET")" "$ASSET" > "$LATEST_DIR/checksums.txt"
"$ROOT/install.sh" "${INSTALL_ARGS[@]}"
[ "$("$INSTALL/bin/upx" --version)" = "upx 10.0.0" ] || fail "upgrade did not install version 10.0.0"
[ "$(sha256 "$INSTALL/etc/config.toml")" = "$CONFIG_HASH" ] || fail "upgrade overwrote the existing config"
ls -d "$INSTALL/data/backups/9.9.9-"* >/dev/null 2>&1 || fail "upgrade did not create a backup"

echo "==> checksum failure is fatal and leaves the binary intact"
printf '%064d  %s\n' 0 "$ASSET" > "$LATEST_DIR/checksums.txt"
if "$ROOT/install.sh" "${INSTALL_ARGS[@]}" --force >"$WORK/checksum.out" 2>&1; then
    fail "installer accepted a bad checksum"
fi
grep -qi "SHA256 mismatch" "$WORK/checksum.out" || fail "checksum failure message was not shown"
[ "$("$INSTALL/bin/upx" --version)" = "upx 10.0.0" ] || fail "failed install replaced the binary"

echo "==> invalid version is rejected before downloading"
if "$ROOT/install.sh" "${INSTALL_ARGS[@]}" --version v1.2 >"$WORK/version.out" 2>&1; then
    fail "installer accepted an invalid version"
fi
grep -qi "invalid version" "$WORK/version.out" || fail "invalid version message was not shown"

echo "==> standalone uninstall keeps config and data"
"$ROOT/scripts/uninstall.sh" --yes \
    --install-dir "$INSTALL/bin" --config-dir "$INSTALL/etc" --data-dir "$INSTALL/data"
[ ! -e "$INSTALL/bin/upx" ] || fail "uninstall left the binary behind"
[ -f "$INSTALL/etc/config.toml" ] || fail "uninstall deleted the config without --purge"
[ -d "$INSTALL/data" ] || fail "uninstall deleted the data without --purge"

echo "==> standalone purge"
"$ROOT/scripts/uninstall.sh" --yes --purge \
    --install-dir "$INSTALL/bin" --config-dir "$INSTALL/etc" --data-dir "$INSTALL/data"
[ ! -e "$INSTALL/etc" ] || fail "purge left the config directory behind"
[ ! -e "$INSTALL/data" ] || fail "purge left the data directory behind"

echo "install.sh tests passed"
