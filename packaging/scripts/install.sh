#!/usr/bin/env bash
set -euo pipefail

# Universal Linux installer for rasklad (https://github.com/kissabmi/rasklad)
# - Verifies SHA-256 of the downloaded archive against SHA256SUMS.txt
# - Manual system installs go into /usr/local (never overwrites distro /usr/bin packages)
# - Records a root-owned install manifest (/usr/local/share/rasklad/install-manifest.env)
#   so uninstall.sh only removes what this installer created
# - Unprivileged X11 mode (--x11-only) installs strictly under ~/.local with zero sudo

REPO="${RASKLAD_REPO:-kissabmi/rasklad}"
VERSION="${RASKLAD_VERSION:-latest}"
MODE="auto"
LOCAL_BIN=""
ENABLE_SERVICES="1"
INSTALL_GNOME_EXT="0"

SYS_BIN="/usr/local/bin/rasklad"
SYS_MANIFEST_DIR="/usr/local/share/rasklad"
SYS_MANIFEST="${SYS_MANIFEST_DIR}/install-manifest.env"
SYS_LIC_DIR="/usr/local/share/licenses/rasklad"
SYS_UNIT="/etc/systemd/system/rasklad-helper.service"
SYS_UDEV="/etc/udev/rules.d/60-rasklad-uinput.rules"

USER_BIN="${HOME}/.local/bin/rasklad"
USER_MANIFEST_DIR="${HOME}/.local/share/rasklad"
USER_MANIFEST="${USER_MANIFEST_DIR}/install-manifest.env"

usage() {
  cat <<'EOF'
Usage: install.sh [OPTIONS]
  --version <vX.Y.Z|latest>  Release tag to install (default: latest)
  --x11-only                 Unprivileged per-user install (~/.local/bin, zero sudo, passive XI2)
  --with-helper              Install isolated rasklad-helper.service into /usr/local (Wayland & full X11)
  --local-bin <path>         Install from a local built `rasklad` binary instead of downloading
  --install-gnome-ext        Also install bundled GNOME Shell 45-51 extension
  --no-enable                Do not enable/start systemd services automatically
  -h, --help                 Show this help
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --version) VERSION="$2"; shift 2 ;;
    --x11-only) MODE="x11-only"; shift ;;
    --with-helper) MODE="helper"; shift ;;
    --local-bin) LOCAL_BIN="$2"; shift 2 ;;
    --install-gnome-ext) INSTALL_GNOME_EXT="1"; shift ;;
    --no-enable) ENABLE_SERVICES="0"; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 1 ;;
  esac
done

ARCH_RAW="$(uname -m)"
case "$ARCH_RAW" in
  x86_64|amd64) ARCH="x86_64" ;;
  aarch64|arm64) ARCH="aarch64" ;;
  *) echo "Unsupported Linux architecture: $ARCH_RAW" >&2; exit 1 ;;
esac

if [[ "$MODE" == "auto" ]]; then
  if [[ "${XDG_SESSION_TYPE:-}" == "x11" ]]; then
    echo "Detected X11 session: installing unprivileged X11 mode (pass --with-helper for Enter-hold / Wayland)."
    MODE="x11-only"
  else
    MODE="helper"
  fi
fi

# Never collide with a distro-managed package installed at /usr/bin/rasklad.
if [[ "$MODE" == "helper" && -e /usr/bin/rasklad ]]; then
  echo "Detected package-managed /usr/bin/rasklad." >&2
  echo "Please upgrade or manage rasklad via your distribution package manager, or remove it first." >&2
  exit 1
fi

TMPDIR_WORK="$(mktemp -d)"
trap 'rm -rf "$TMPDIR_WORK"' EXIT

TARBALL_NAME="rasklad-linux-${ARCH}.tar.gz"
ASSET_ROOT="${TMPDIR_WORK}/unpacked"
mkdir -p "$ASSET_ROOT"

if [[ -n "$LOCAL_BIN" ]]; then
  if [[ ! -x "$LOCAL_BIN" ]]; then
    echo "Local binary is not executable: $LOCAL_BIN" >&2
    exit 1
  fi
  cp "$LOCAL_BIN" "${ASSET_ROOT}/rasklad"
  SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
  REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
  for f in LICENSE THIRD_PARTY_LICENSES.md; do
    [[ -f "${REPO_ROOT}/${f}" ]] && cp "${REPO_ROOT}/${f}" "${ASSET_ROOT}/${f}"
  done
  [[ -f "${REPO_ROOT}/data/LICENSE-DATA" ]] && cp "${REPO_ROOT}/data/LICENSE-DATA" "${ASSET_ROOT}/LICENSE-DATA"
else
  if [[ "$VERSION" == "latest" ]]; then
    BASE_URL="https://github.com/${REPO}/releases/latest/download"
  else
    BASE_URL="https://github.com/${REPO}/releases/download/${VERSION}"
  fi
  echo "Downloading ${TARBALL_NAME} and SHA256SUMS.txt from ${BASE_URL}..."
  curl -fsSL "${BASE_URL}/${TARBALL_NAME}" -o "${TMPDIR_WORK}/${TARBALL_NAME}"
  curl -fsSL "${BASE_URL}/SHA256SUMS.txt" -o "${TMPDIR_WORK}/SHA256SUMS.txt"

  echo "Verifying SHA-256 checksum..."
  (
    cd "$TMPDIR_WORK"
    EXPECTED="$(grep -E "  (\./)?${TARBALL_NAME}\$" SHA256SUMS.txt | head -n 1 || true)"
    if [[ -z "$EXPECTED" ]]; then
      echo "Checksum entry for ${TARBALL_NAME} missing from SHA256SUMS.txt" >&2
      exit 1
    fi
    EXPECTED_HASH="$(printf '%s\n' "$EXPECTED" | awk '{print $1}')"
    printf '%s  %s\n' "$EXPECTED_HASH" "$TARBALL_NAME" | sha256sum -c -
  )
  tar -xzf "${TMPDIR_WORK}/${TARBALL_NAME}" -C "$ASSET_ROOT"
fi

BIN_SRC="${ASSET_ROOT}/rasklad"
if [[ ! -x "$BIN_SRC" ]]; then
  BIN_SRC="$(find "$ASSET_ROOT" -maxdepth 2 -type f -name rasklad -perm -u+x | head -n 1 || true)"
fi
if [[ -z "$BIN_SRC" || ! -x "$BIN_SRC" ]]; then
  echo "Could not locate executable rasklad binary in archive" >&2
  exit 1
fi

# Escape path for systemd ExecStart="..." and desktop Exec="..." (handles spaces/quotes/backslashes).
escape_quoted_path() {
  local p="$1"
  p="${p//\\/\\\\}"
  p="${p//\"/\\\"}"
  printf '%s' "$p"
}

install_user_agent() {
  local bin_path="$1"
  local esc_bin
  esc_bin="$(escape_quoted_path "$bin_path")"

  mkdir -p "${HOME}/.local/share/licenses/rasklad" "$USER_MANIFEST_DIR"
  for lf in LICENSE LICENSE-DATA THIRD_PARTY_LICENSES.md; do
    [[ -f "${ASSET_ROOT}/${lf}" ]] && install -m 644 "${ASSET_ROOT}/${lf}" "${HOME}/.local/share/licenses/rasklad/${lf}"
  done

  # Choose EXACTLY ONE autostart mechanism (systemd user unit preferred; XDG autostart only as fallback)
  # so two agent instances never race at login.
  local autostart_mode="xdg"
  if command -v systemctl >/dev/null 2>&1 && systemctl --user show-environment >/dev/null 2>&1; then
    autostart_mode="systemd-user"
    mkdir -p "${HOME}/.config/systemd/user"
    rm -f "${HOME}/.config/autostart/rasklad.desktop"
    cat > "${HOME}/.config/systemd/user/rasklad-agent.service" <<EOF
[Unit]
Description=rasklad automatic RU <-> EN keyboard layout switcher agent
Documentation=https://github.com/${REPO}
PartOf=graphical-session.target
After=graphical-session.target

[Service]
Type=simple
ExecStart="${esc_bin}" agent
Restart=on-failure
RestartSec=2s

[Install]
WantedBy=graphical-session.target
EOF
    systemctl --user daemon-reload
    if [[ "$ENABLE_SERVICES" == "1" ]]; then
      if systemctl --user is-active --quiet rasklad-agent.service; then
        systemctl --user restart rasklad-agent.service
      else
        systemctl --user enable --now rasklad-agent.service
      fi
    fi
  else
    mkdir -p "${HOME}/.config/autostart"
    cat > "${HOME}/.config/autostart/rasklad.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=rasklad
Comment=Automatic RU <-> EN keyboard layout switcher
Exec="${esc_bin}" agent
Terminal=false
Categories=Utility;
StartupNotify=false
X-GNOME-Autostart-enabled=true
EOF
  fi

  cat > "$USER_MANIFEST" <<EOF
INSTALL_MODE=${MODE}
USER_BIN=${bin_path}
AUTOSTART_MODE=${autostart_mode}
EOF
}

if [[ "$MODE" == "x11-only" ]]; then
  mkdir -p "${HOME}/.local/bin"
  install -m 755 "$BIN_SRC" "$USER_BIN"
  install_user_agent "$USER_BIN"
  echo "Installed rasklad (unprivileged X11 mode) to ${USER_BIN}"
  echo "Ensure ~/.local/bin is in your PATH, then run: rasklad doctor"
else
  SUDO=""
  if [[ "$EUID" -ne 0 ]]; then
    SUDO="sudo"
  fi
  echo "Installing binary into /usr/local/bin and isolated rasklad-helper.service (requires sudo)..."

  # Preserve existing CREATED_USER flag across upgrades; refuse to reuse a non-system user named `rasklad`.
  CREATED_USER="0"
  if [[ -f "$SYS_MANIFEST" ]]; then
    PREV_CREATED="$(grep -E '^CREATED_USER=' "$SYS_MANIFEST" | head -n 1 | cut -d= -f2 || true)"
    [[ "$PREV_CREATED" == "1" ]] && CREATED_USER="1"
  fi

  if id -u rasklad >/dev/null 2>&1; then
    EXISTING_SHELL="$(getent passwd rasklad | cut -d: -f7 || true)"
    case "$EXISTING_SHELL" in
      */nologin|*/false) ;;
      *)
        echo "Refusing to reuse existing interactive account 'rasklad' (shell: ${EXISTING_SHELL})." >&2
        exit 1
        ;;
    esac
  else
    $SUDO useradd --system --user-group --no-create-home --home-dir /nonexistent --shell /usr/sbin/nologin rasklad
    CREATED_USER="1"
  fi

  $SUDO id -u rasklad >/dev/null
  $SUDO getent group rasklad >/dev/null

  $SUDO install -Dm755 "$BIN_SRC" "$SYS_BIN"
  $SUDO mkdir -p "$SYS_LIC_DIR" "$SYS_MANIFEST_DIR"
  for lf in LICENSE LICENSE-DATA THIRD_PARTY_LICENSES.md; do
    [[ -f "${ASSET_ROOT}/${lf}" ]] && $SUDO install -m 644 "${ASSET_ROOT}/${lf}" "${SYS_LIC_DIR}/${lf}"
  done

  $SUDO install -Dm644 /dev/stdin "$SYS_UDEV" <<'EOF'
# Assign /dev/uinput ownership to the dedicated `rasklad` service group (mode 0660).
# Later distro/user rules may still independently grant ACLs or override group/mode.
KERNEL=="uinput", SUBSYSTEM=="misc", OPTIONS+="static_node=uinput", GROUP="rasklad", MODE="0660"
EOF

  $SUDO install -Dm644 /dev/stdin "$SYS_UNIT" <<EOF
[Unit]
Description=rasklad low-level evdev/uinput keyboard helper
Documentation=https://github.com/${REPO}
After=systemd-udevd.service systemd-logind.service
Wants=systemd-logind.service

[Service]
Type=notify
WatchdogSec=2s
ExecStart=${SYS_BIN} helper --socket /run/rasklad/helper.sock
User=rasklad
Group=rasklad
SupplementaryGroups=input
RuntimeDirectory=rasklad
RuntimeDirectoryMode=0755
Restart=on-failure
RestartSec=1s
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true
ProtectKernelTunables=true
ProtectKernelModules=true
ProtectControlGroups=true
LockPersonality=true
RestrictAddressFamilies=AF_UNIX AF_NETLINK
DevicePolicy=closed
DeviceAllow=/dev/uinput rw
DeviceAllow=char-input r

[Install]
WantedBy=multi-user.target
EOF

  $SUDO install -m 644 -o root -g root /dev/stdin "$SYS_MANIFEST" <<EOF
INSTALL_METHOD=script
BIN_PATH=${SYS_BIN}
UNIT_FILE=${SYS_UNIT}
UDEV_RULE=${SYS_UDEV}
LIC_DIR=${SYS_LIC_DIR}
CREATED_USER=${CREATED_USER}
EOF

  $SUDO udevadm control --reload-rules
  $SUDO udevadm trigger --subsystem-match=misc --sysname-match=uinput || true
  $SUDO systemctl daemon-reload
  if [[ "$ENABLE_SERVICES" == "1" ]]; then
    if $SUDO systemctl is-active --quiet rasklad-helper.service; then
      $SUDO systemctl restart rasklad-helper.service
    else
      $SUDO systemctl enable --now rasklad-helper.service
    fi
  fi

  if [[ -e /dev/uinput ]]; then
    UINPUT_STAT="$(stat -c '%U:%G %a' /dev/uinput 2>/dev/null || true)"
    echo "/dev/uinput permissions: ${UINPUT_STAT}"
    if [[ "$UINPUT_STAT" != *":rasklad 660" ]]; then
      echo "Note: another udev rule on this host overrode /dev/uinput group/mode (actual: ${UINPUT_STAT})."
    fi
  fi

  install_user_agent "$SYS_BIN"
  echo "Installed rasklad into ${SYS_BIN} + isolated rasklad-helper.service."
  echo "Emergency hardware release chord: Left Ctrl + Left Alt + Left Shift + Esc"
fi

if [[ "$INSTALL_GNOME_EXT" == "1" ]] || [[ "${XDG_CURRENT_DESKTOP:-}" == *GNOME* ]]; then
  if [[ "$MODE" == "x11-only" && -x "$USER_BIN" ]]; then
    "$USER_BIN" install-gnome-ext || true
  elif [[ -x "$SYS_BIN" ]]; then
    "$SYS_BIN" install-gnome-ext || true
  fi
fi

echo "Done! Run 'rasklad doctor' to verify your setup."
