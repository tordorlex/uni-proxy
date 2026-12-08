#!/usr/bin/env bash
#
# Standalone uninstaller for Universal Proxy.
#
#   curl -fsSL https://raw.githubusercontent.com/tordorlex/uni-proxy/main/scripts/uninstall.sh | bash
#   ... | bash -s -- --purge --yes
#
# The installed `upx uninstall` command performs the same operations. This
# script exists for hosts where the binary is already gone or broken.

set -euo pipefail

SERVICE_NAME="universal-proxy"
SYSTEM_UNIT="/etc/systemd/system/${SERVICE_NAME}.service"
PURGE=0
YES=0
INSTALL_DIR=""
CONFIG_DIR=""
DATA_DIR=""
INSTALL_DIR_SET=0
CONFIG_DIR_SET=0
DATA_DIR_SET=0

if [ -t 1 ]; then
    C_RESET=$'\033[0m'
    C_BLUE=$'\033[1;34m'
    C_YELLOW=$'\033[1;33m'
    C_RED=$'\033[1;31m'
else
    C_RESET=""
    C_BLUE=""
    C_YELLOW=""
    C_RED=""
fi

log()  { printf '%s==>%s %s\n' "$C_BLUE" "$C_RESET" "$*"; }
warn() { printf '%swarning:%s %s\n' "$C_YELLOW" "$C_RESET" "$*" >&2; }
die()  { printf '%serror:%s %s\n' "$C_RED" "$C_RESET" "$*" >&2; exit 1; }

usage() {
    cat <<EOF
Universal Proxy uninstaller

Usage:
  uninstall.sh [options]

Options:
  --purge               Also delete the configuration and persistent data.
  --yes                 Do not ask for confirmation.
  --install-dir <dir>   Override the binary directory.
  --config-dir <dir>    Override the configuration directory.
  --data-dir <dir>      Override the data directory.
  -h, --help            Show this help.

By default only the binary and systemd unit are removed. The configuration,
traffic database, backups, and system user are kept.
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        --purge) PURGE=1; shift ;;
        --yes) YES=1; shift ;;
        --install-dir) [ $# -ge 2 ] || die "--install-dir requires a value"; INSTALL_DIR="$2"; INSTALL_DIR_SET=1; shift 2 ;;
        --install-dir=*) INSTALL_DIR="${1#*=}"; INSTALL_DIR_SET=1; shift ;;
        --config-dir) [ $# -ge 2 ] || die "--config-dir requires a value"; CONFIG_DIR="$2"; CONFIG_DIR_SET=1; shift 2 ;;
        --config-dir=*) CONFIG_DIR="${1#*=}"; CONFIG_DIR_SET=1; shift ;;
        --data-dir) [ $# -ge 2 ] || die "--data-dir requires a value"; DATA_DIR="$2"; DATA_DIR_SET=1; shift 2 ;;
        --data-dir=*) DATA_DIR="${1#*=}"; DATA_DIR_SET=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) die "unknown option: $1 (use --help)" ;;
    esac
done

IS_ROOT=0
if [ "$(id -u)" -eq 0 ]; then
    IS_ROOT=1
fi

if [ -z "$INSTALL_DIR" ]; then
    if [ "$IS_ROOT" -eq 1 ]; then
        INSTALL_DIR="/usr/local/bin"
    else
        INSTALL_DIR="${HOME}/.local/bin"
    fi
fi
if [ -z "$CONFIG_DIR" ]; then
    if [ "$IS_ROOT" -eq 1 ]; then
        CONFIG_DIR="/etc/universal-proxy"
    else
        CONFIG_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/universal-proxy"
    fi
fi
if [ -z "$DATA_DIR" ]; then
    if [ "$IS_ROOT" -eq 1 ]; then
        DATA_DIR="/var/lib/universal-proxy"
    else
        DATA_DIR="${XDG_DATA_HOME:-${HOME}/.local/share}/universal-proxy"
    fi
fi

# install.sh writes these paths so custom directories work without flags.
METADATA="${CONFIG_DIR}/install.toml"
read_metadata() {
    local key="$1"
    [ -f "$METADATA" ] || return 0
    awk -F'"' -v key="$key" '
        $0 ~ "^[[:space:]]*" key "[[:space:]]*=" { print $2; exit }
    ' "$METADATA"
}
meta_install="$(read_metadata install_dir)"
meta_config="$(read_metadata config_dir)"
meta_data="$(read_metadata data_dir)"
if [ "$INSTALL_DIR_SET" -eq 0 ] && [ -n "$meta_install" ]; then INSTALL_DIR="$meta_install"; fi
if [ "$CONFIG_DIR_SET" -eq 0 ] && [ -n "$meta_config" ]; then CONFIG_DIR="$meta_config"; fi
if [ "$DATA_DIR_SET" -eq 0 ] && [ -n "$meta_data" ]; then DATA_DIR="$meta_data"; fi
METADATA="${CONFIG_DIR}/install.toml"

assert_safe_to_delete() {
    local path="$1"
    case "$path" in
        /*) ;;
        *) die "refusing to delete relative path: $path" ;;
    esac
    case "$path" in
        /|/etc|/var|/usr|/usr/local|/home|/root|"${HOME:-/nonexistent}")
            die "refusing to delete ${path}"
            ;;
    esac
    case "$path" in
        /etc/*|/var/*|/usr/local/*|/opt/*|/srv/*|/tmp/*|"${HOME:-/nonexistent}"/*) ;;
        *) die "refusing to delete ${path}; remove it manually if this is intentional" ;;
    esac
}

if [ "$PURGE" -eq 1 ]; then
    assert_safe_to_delete "$CONFIG_DIR"
    assert_safe_to_delete "$DATA_DIR"
fi

if [ "$YES" -eq 0 ]; then
    if [ ! -t 0 ]; then
        die "confirmation required but stdin is not a terminal; pass --yes"
    fi
    if [ "$PURGE" -eq 1 ]; then
        printf 'Uninstall upx and delete %s and %s? [y/N] ' "$CONFIG_DIR" "$DATA_DIR"
    else
        printf 'Uninstall upx (configuration and data are kept)? [y/N] '
    fi
    read -r answer
    case "$answer" in
        y|Y|yes|YES) ;;
        *) die "aborted" ;;
    esac
fi

if [ -f "$SYSTEM_UNIT" ]; then
    if [ -d /run/systemd/system ]; then
        log "Stopping and disabling ${SERVICE_NAME}.service"
        if ! systemctl disable --now "$SERVICE_NAME" >/dev/null 2>&1; then
            if systemctl is-active --quiet "$SERVICE_NAME"; then
                die "failed to stop ${SERVICE_NAME}.service; stop it manually and retry"
            fi
            warn "failed to disable ${SERVICE_NAME}.service"
        fi
    else
        warn "${SYSTEM_UNIT} exists but systemd is not running"
    fi
    rm -f "$SYSTEM_UNIT"
    if [ -d /run/systemd/system ]; then
        systemctl daemon-reload || warn "systemctl daemon-reload failed"
    fi
    log "Removed ${SYSTEM_UNIT}"
fi

BINARY="${INSTALL_DIR}/upx"
if [ -f "$BINARY" ]; then
    rm -f "$BINARY"
    log "Removed ${BINARY}"
else
    log "No binary at ${BINARY}"
fi

rm -f "${INSTALL_DIR}/.upx.rollback."* "${INSTALL_DIR}/.upx.new."* 2>/dev/null || true
rm -f "$METADATA"

if [ "$PURGE" -eq 1 ]; then
    rm -rf "$CONFIG_DIR" "$DATA_DIR"
    log "Removed ${CONFIG_DIR} and ${DATA_DIR}"
    if [ -d "/run/${SERVICE_NAME}" ]; then
        rm -rf "/run/${SERVICE_NAME}"
    fi
    if id -u "$SERVICE_NAME" >/dev/null 2>&1; then
        warn "the ${SERVICE_NAME} system user was left in place; remove it with: userdel ${SERVICE_NAME}"
    fi
else
    log "Configuration kept at ${CONFIG_DIR}"
    log "Data kept at ${DATA_DIR}"
fi

log "upx uninstalled"
