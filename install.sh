#!/usr/bin/env bash
#
# Universal Proxy one-click installer.
#
#   curl -fsSL https://raw.githubusercontent.com/tordorlex/uni-proxy/main/install.sh | bash
#   curl -fsSL ... | bash -s -- --version v1.0.0
#
# The script downloads a GitHub Release archive, verifies its SHA256 checksum,
# and installs the binary and a default config. It never uses the GitHub API
# and never needs a GitHub token. The gateway is started afterwards with
# `upx start`, which manages its own background process.

set -euo pipefail
umask 022

REPO="${UPX_REPO:-tordorlex/uni-proxy}"
SERVICE_NAME="universal-proxy"
LEGACY_UNIT="/etc/systemd/system/universal-proxy.service"

VERSION="latest"
INSTALL_DIR=""
CONFIG_DIR=""
DATA_DIR=""
FORCE=0
DRY_RUN=0
BASE_URL="${UPX_RELEASES_URL:-https://github.com/${REPO}/releases}"

if [ -t 1 ]; then
    C_RESET=$'\033[0m'
    C_BLUE=$'\033[1;34m'
    C_GREEN=$'\033[1;32m'
    C_YELLOW=$'\033[1;33m'
    C_RED=$'\033[1;31m'
else
    C_RESET=""
    C_BLUE=""
    C_GREEN=""
    C_YELLOW=""
    C_RED=""
fi

log()  { printf '%s==>%s %s\n' "$C_BLUE" "$C_RESET" "$*"; }
ok()   { printf '%s==>%s %s\n' "$C_GREEN" "$C_RESET" "$*"; }
warn() { printf '%swarning:%s %s\n' "$C_YELLOW" "$C_RESET" "$*" >&2; }
die()  { printf '%serror:%s %s\n' "$C_RED" "$C_RESET" "$*" >&2; exit 1; }

usage() {
    cat <<EOF
Universal Proxy installer

Usage:
  install.sh [options]

Options:
  --version <tag>       Release tag to install (default: latest).
                        Accepts v1.2.3 or 1.2.3.
  --install-dir <dir>   Binary directory (default: /usr/local/bin, or
                        ~/.local/bin for non-root users).
  --config-dir <dir>    Configuration directory (default: /etc/universal-proxy,
                        or ~/.config/universal-proxy for non-root users).
  --data-dir <dir>      Persistent data and backup directory
                        (default: /var/lib/universal-proxy, or
                        ~/.local/share/universal-proxy for non-root users).
  --force               Reinstall even if the target version is already present.
  --base-url <url>      Release base URL (default:
                        https://github.com/${REPO}/releases).
  --dry-run             Print the resolved plan without downloading anything.
  -h, --help            Show this help.

Environment:
  UPX_REPO              GitHub owner/repo used to build the default URL.
  UPX_RELEASES_URL      Same as --base-url.

Examples:
  curl -fsSL https://raw.githubusercontent.com/${REPO}/main/install.sh | bash
  curl -fsSL ... | bash -s -- --version v1.0.0

After installing, start the gateway in the background with "upx start".
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        --version)
            [ $# -ge 2 ] || die "--version requires a value"
            VERSION="$2"
            shift 2
            ;;
        --version=*)
            VERSION="${1#*=}"
            shift
            ;;
        --install-dir)
            [ $# -ge 2 ] || die "--install-dir requires a value"
            INSTALL_DIR="$2"
            shift 2
            ;;
        --install-dir=*)
            INSTALL_DIR="${1#*=}"
            shift
            ;;
        --config-dir)
            [ $# -ge 2 ] || die "--config-dir requires a value"
            CONFIG_DIR="$2"
            shift 2
            ;;
        --config-dir=*)
            CONFIG_DIR="${1#*=}"
            shift
            ;;
        --data-dir)
            [ $# -ge 2 ] || die "--data-dir requires a value"
            DATA_DIR="$2"
            shift 2
            ;;
        --data-dir=*)
            DATA_DIR="${1#*=}"
            shift
            ;;
        --force)
            FORCE=1
            shift
            ;;
        --base-url)
            [ $# -ge 2 ] || die "--base-url requires a value"
            BASE_URL="$2"
            shift 2
            ;;
        --base-url=*)
            BASE_URL="${1#*=}"
            shift
            ;;
        --dry-run)
            DRY_RUN=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            die "unknown option: $1 (use --help)"
            ;;
    esac
done

case "$BASE_URL" in
    https://*|http://*) ;;
    *) die "--base-url must start with http:// or https://" ;;
esac
BASE_URL="${BASE_URL%/}"

OS=""
case "$(uname -s)" in
    Linux)  OS="linux" ;;
    Darwin) OS="darwin" ;;
    MINGW*|MSYS*|CYGWIN*)
        die "Windows is not supported by this shell installer; download upx-windows-amd64.zip from https://github.com/${REPO}/releases"
        ;;
    *)
        die "unsupported operating system: $(uname -s)"
        ;;
esac

ARCH=""
case "$(uname -m)" in
    x86_64|amd64)   ARCH="amd64" ;;
    arm64|aarch64)  ARCH="arm64" ;;
    *)
        die "unsupported CPU architecture: $(uname -m)"
        ;;
esac

ASSET="upx-${OS}-${ARCH}.tar.gz"

# Resolve and validate the requested tag. "latest" uses the stable
# releases/latest/download path and therefore never calls the GitHub API.
if [ "$VERSION" = "latest" ]; then
    TAG=""
else
    case "$VERSION" in
        v*) TAG="$VERSION" ;;
        *)  TAG="v${VERSION}" ;;
    esac
    case "$TAG" in
        v[0-9]*) ;;
        *) die "invalid version tag: $VERSION (expected vMAJOR.MINOR.PATCH)" ;;
    esac
    if ! grep -Eq '^v[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.+-]+)?$' <<< "$TAG"; then
        die "invalid version tag: $VERSION (expected vMAJOR.MINOR.PATCH)"
    fi
fi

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

# Strip trailing slashes, then require absolute paths without characters that
# would need escaping in shell or sed replacements.
strip_slash() {
    local value="$1"
    while [ "${value%/}" != "$value" ] && [ "$value" != "/" ]; do
        value="${value%/}"
    done
    printf '%s' "$value"
}
INSTALL_DIR="$(strip_slash "$INSTALL_DIR")"
CONFIG_DIR="$(strip_slash "$CONFIG_DIR")"
DATA_DIR="$(strip_slash "$DATA_DIR")"

validate_path() {
    local name="$1" value="$2"
    case "$value" in
        /*) ;;
        *) die "$name must be an absolute path: $value" ;;
    esac
    case "$value" in
        *[[:space:]\#\&\"\\%\$]*) die "$name contains characters that are not supported: $value" ;;
    esac
    [ "$value" != "/" ] || die "$name must not be /"
}
validate_path "--install-dir" "$INSTALL_DIR"
validate_path "--config-dir" "$CONFIG_DIR"
validate_path "--data-dir" "$DATA_DIR"

if [ -n "$TAG" ]; then
    RELEASE_BASE="${BASE_URL}/download/${TAG}"
else
    RELEASE_BASE="${BASE_URL}/latest/download"
fi
CHECKSUMS_URL="${RELEASE_BASE}/checksums.txt"
ASSET_URL="${RELEASE_BASE}/${ASSET}"

if [ "$DRY_RUN" -eq 1 ]; then
    cat <<EOF
Platform:       ${OS}/${ARCH}
Version:        ${VERSION}
Asset:          ${ASSET}
Checksums URL:  ${CHECKSUMS_URL}
Download URL:   ${ASSET_URL}
Install dir:    ${INSTALL_DIR}
Config dir:     ${CONFIG_DIR}
Data dir:       ${DATA_DIR}
EOF
    exit 0
fi

# Required tools.
DOWNLOADER=""
if command -v curl >/dev/null 2>&1; then
    DOWNLOADER="curl"
elif command -v wget >/dev/null 2>&1; then
    DOWNLOADER="wget"
else
    die "curl or wget is required"
fi
command -v tar >/dev/null 2>&1 || die "tar is required"

download() {
    local url="$1" destination="$2"
    if [ "$DOWNLOADER" = "curl" ]; then
        curl -fsSL --retry 3 --retry-delay 2 --connect-timeout 15 \
            --max-time 600 -A "upx-installer" -o "$destination" "$url"
    else
        wget -q --tries=3 --timeout=60 -U "upx-installer" -O "$destination" "$url"
    fi
}

sha256_file() {
    local file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$file" | awk '{print $1}' || return 1
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$file" | awk '{print $1}' || return 1
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$file" | awk '{print $NF}' || return 1
    else
        die "sha256sum, shasum, or openssl is required"
    fi
}

log "Creating directories"
mkdir -p "$INSTALL_DIR" "$CONFIG_DIR" "$DATA_DIR"
[ -w "$INSTALL_DIR" ] || die "${INSTALL_DIR} is not writable; re-run with sudo or pass --install-dir"
[ -w "$CONFIG_DIR" ] || die "${CONFIG_DIR} is not writable; re-run with sudo or pass --config-dir"
[ -w "$DATA_DIR" ] || die "${DATA_DIR} is not writable; re-run with sudo or pass --data-dir"

# Keep the staging directory on the install filesystem: /tmp is commonly
# mounted noexec on hardened servers, and the downloaded binary is executed
# once to validate it.
TMP_DIR="$(mktemp -d "${INSTALL_DIR}/.upx-install.XXXXXX")" || die "failed to create a temporary directory"
cleanup() {
    rm -rf "$TMP_DIR"
}
trap cleanup EXIT

log "Downloading checksums from ${CHECKSUMS_URL}"
if ! download "$CHECKSUMS_URL" "${TMP_DIR}/checksums.txt"; then
    die "failed to download checksums; does version ${VERSION} exist?"
fi

EXPECTED="$(awk -v name="$ASSET" '{ n = $2; sub(/^\*/, "", n); if (n == name) { print $1; exit } }' "${TMP_DIR}/checksums.txt")"
[ -n "$EXPECTED" ] || die "checksums.txt has no entry for ${ASSET}"
case "$EXPECTED" in
    *[!0-9a-fA-F]*)
        die "invalid SHA256 entry for ${ASSET}"
        ;;
esac
[ "${#EXPECTED}" -eq 64 ] || die "invalid SHA256 entry for ${ASSET}"

log "Downloading ${ASSET_URL}"
if ! download "$ASSET_URL" "${TMP_DIR}/${ASSET}"; then
    die "failed to download ${ASSET_URL}"
fi

log "Verifying SHA256"
ACTUAL="$(sha256_file "${TMP_DIR}/${ASSET}")"
EXPECTED_LOWER="$(printf '%s' "$EXPECTED" | tr 'A-F' 'a-f')"
ACTUAL_LOWER="$(printf '%s' "$ACTUAL" | tr 'A-F' 'a-f')"
if [ "$EXPECTED_LOWER" != "$ACTUAL_LOWER" ]; then
    die "SHA256 mismatch for ${ASSET}: expected ${EXPECTED_LOWER}, got ${ACTUAL_LOWER}"
fi

# The archive is checksum-verified, but a compromised release must not be able
# to write outside the staging directory. Reject absolute/traversal paths and
# links, then extract only the members this installer consumes.
ARCHIVE_LIST="$(tar -tzf "${TMP_DIR}/${ASSET}")" || die "failed to list ${ASSET}"
if grep -Eq '(^/|(^|/)\.\.(/|$))' <<< "$ARCHIVE_LIST"; then
    die "archive contains an unsafe path"
fi
if tar -tvzf "${TMP_DIR}/${ASSET}" | \
    awk 'BEGIN { bad = 0 } $1 !~ /^[-d]/ { bad = 1 } END { exit bad ? 0 : 1 }'; then
    die "archive contains links or special files"
fi
mkdir -p "${TMP_DIR}/extract"
if ! tar --no-same-owner -xzf "${TMP_DIR}/${ASSET}" -C "${TMP_DIR}/extract" \
    upx/upx upx/config.toml; then
    die "failed to extract ${ASSET}"
fi
NEW_BINARY="${TMP_DIR}/extract/upx/upx"
[ -f "$NEW_BINARY" ] || die "archive does not contain upx/upx"
chmod 0755 "$NEW_BINARY"

if ! NEW_VERSION="$("$NEW_BINARY" --version 2>/dev/null | awk 'NR == 1 { print $2 }')"; then
    die "the downloaded upx binary cannot run on this machine"
fi
[ -n "$NEW_VERSION" ] || die "the downloaded upx binary did not print a version"
if [ -n "$TAG" ] && [ "${TAG#v}" != "$NEW_VERSION" ]; then
    die "downloaded binary reports v${NEW_VERSION}, but the requested tag is ${TAG}"
fi

TARGET="${INSTALL_DIR}/upx"
CURRENT_VERSION=""
if [ -x "$TARGET" ]; then
    CURRENT_VERSION="$("$TARGET" --version 2>/dev/null | awk 'NR == 1 { print $2 }')" || CURRENT_VERSION=""
fi

NEED_BINARY=1
if [ -n "$CURRENT_VERSION" ] && [ "$CURRENT_VERSION" = "$NEW_VERSION" ] && [ "$FORCE" -eq 0 ]; then
    NEED_BINARY=0
    log "upx v${NEW_VERSION} is already installed at ${TARGET}"
fi

if [ "$NEED_BINARY" -eq 1 ] && [ -x "$TARGET" ]; then
    OLD_VERSION="${CURRENT_VERSION:-unknown}"
    BACKUP_DIR="${DATA_DIR}/backups/${OLD_VERSION}-$(date +%s)"
    log "Backing up the current binary to ${BACKUP_DIR}"
    mkdir -p "$BACKUP_DIR" || die "failed to create ${BACKUP_DIR}"
    cp -p "$TARGET" "${BACKUP_DIR}/upx" || die "failed to back up ${TARGET}"
    chmod 0755 "${BACKUP_DIR}/upx"
    cat > "${BACKUP_DIR}/meta.toml" <<EOF
version = "${OLD_VERSION}"
installed_at = $(date +%s)
source = "${TARGET}"
EOF
fi

CONFIG_CREATED=0
if [ ! -f "${CONFIG_DIR}/config.toml" ]; then
    log "Installing the default configuration"
    SED_ARGS=(
        -e "s#/var/lib/universal-proxy#${DATA_DIR}#g"
        -e "s#/etc/universal-proxy#${CONFIG_DIR}#g"
    )
    if [ "$IS_ROOT" -eq 0 ]; then
        # A user install cannot create /run/universal-proxy; keep the
        # management socket next to the private data instead.
        SED_ARGS+=(-e "s#/run/universal-proxy#${DATA_DIR}#g")
    fi
    sed "${SED_ARGS[@]}" "${TMP_DIR}/extract/upx/config.toml" > "${CONFIG_DIR}/config.toml.tmp"
    mv -f "${CONFIG_DIR}/config.toml.tmp" "${CONFIG_DIR}/config.toml"
    if ! "$NEW_BINARY" config validate --config "${CONFIG_DIR}/config.toml" >/dev/null; then
        die "the generated configuration is invalid: ${CONFIG_DIR}/config.toml"
    fi
    CONFIG_CREATED=1
else
    log "Keeping the existing configuration at ${CONFIG_DIR}/config.toml"
fi

# Metadata used by `upx update`, `upx rollback`, and `upx uninstall`.
cat > "${CONFIG_DIR}/install.toml.tmp" <<EOF
# Generated by install.sh. Safe to delete after uninstalling.
install_dir = "${INSTALL_DIR}"
config_dir = "${CONFIG_DIR}"
data_dir = "${DATA_DIR}"
EOF
mv -f "${CONFIG_DIR}/install.toml.tmp" "${CONFIG_DIR}/install.toml"

if [ "$IS_ROOT" -eq 1 ]; then
    chown root:root "${CONFIG_DIR}/install.toml" 2>/dev/null || true
    chmod 0644 "${CONFIG_DIR}/install.toml"
    chmod 0755 "$CONFIG_DIR" 2>/dev/null || true
    chmod 0750 "$DATA_DIR" 2>/dev/null || true
else
    chmod 0755 "$CONFIG_DIR" 2>/dev/null || true
    chmod 0750 "$DATA_DIR" 2>/dev/null || true
fi

if [ "$NEED_BINARY" -eq 1 ]; then
    log "Installing upx v${NEW_VERSION} to ${TARGET}"
    STAGED="${TARGET}.new.$$"
    cp "$NEW_BINARY" "$STAGED" || die "failed to stage the new binary at ${STAGED}"
    chmod 0755 "$STAGED"
    if ! mv -f "$STAGED" "$TARGET"; then
        rm -f "$STAGED"
        die "failed to replace ${TARGET}"
    fi
else
    log "upx v${NEW_VERSION} is already installed"
fi

case ":${PATH}:" in
    *":${INSTALL_DIR}:"*) ;;
    *) warn "${INSTALL_DIR} is not in PATH; add it to your shell profile" ;;
esac

if [ -f "$LEGACY_UNIT" ]; then
    warn "${LEGACY_UNIT} still exists; the gateway no longer uses systemd."
    printf '  Remove the old service with:\n'
    printf '    sudo systemctl disable --now %s\n' "$SERVICE_NAME"
    printf '    sudo rm %s\n' "$LEGACY_UNIT"
    printf '    sudo systemctl daemon-reload\n'
fi

if ! [ -f "$LEGACY_UNIT" ] \
    && "$TARGET" status --config "${CONFIG_DIR}/config.toml" >/dev/null 2>&1; then
    warn "a gateway is already running; run \"${TARGET} restart --config ${CONFIG_DIR}/config.toml\" to load v${NEW_VERSION}"
fi

# The CLI discovers the default config location on its own, so the hints only
# need --config when the user installed somewhere else.
DEFAULT_CONFIG_DIR="/etc/universal-proxy"
if [ "$IS_ROOT" -eq 0 ]; then
    DEFAULT_CONFIG_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/universal-proxy"
fi
CONFIG_HINT=""
if [ "$CONFIG_DIR" != "$DEFAULT_CONFIG_DIR" ]; then
    CONFIG_HINT=" --config ${CONFIG_DIR}/config.toml"
fi

ok "upx v${NEW_VERSION} installed"
printf '\n'
printf '  Binary:  %s\n' "$TARGET"
printf '  Config:  %s\n' "${CONFIG_DIR}/config.toml"
printf '  Data:    %s\n' "$DATA_DIR"
if [ "$CONFIG_CREATED" -eq 0 ]; then
    printf '  Config file was kept; review it before starting the gateway.\n'
fi
printf '\n  Start:  %s start%s\n' "$TARGET" "$CONFIG_HINT"
printf '  Status: %s status%s\n' "$TARGET" "$CONFIG_HINT"
printf '  Stop:   %s stop%s\n' "$TARGET" "$CONFIG_HINT"
if [ "$IS_ROOT" -eq 1 ]; then
    printf '\n  Note: run "upx start" as the account that should own the gateway process.\n'
fi
