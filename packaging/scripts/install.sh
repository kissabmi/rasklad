#!/usr/bin/env bash
set -euo pipefail

# Universal Linux & macOS installer for rasklad (https://github.com/kissabmi/rasklad)
# - Verifies SHA-256 of the downloaded archive against SHA256SUMS.txt
# - macOS (Darwin): unprivileged per-user install into ~/.local/bin + LaunchAgent (gui/$UID)
# - Linux Wayland / full X11: installs into /usr/local + isolated rasklad-helper.service
#   (never overwrites distro /usr/bin packages or pre-existing non-system users)
# - Linux X11-only (--x11-only): unprivileged per-user install under ~/.local with zero sudo

REPO="${RASKLAD_REPO:-kissabmi/rasklad}"
VERSION="${RASKLAD_VERSION:-latest}"
MODE="auto"
LOCAL_BIN=""
ENABLE_SERVICES="1"
INSTALL_GNOME_EXT="0"

OS_NAME="$(uname -s)"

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
  --x11-only                 Linux: unprivileged per-user install (~/.local/bin, zero sudo, passive XI2)
  --with-helper              Linux: install isolated rasklad-helper.service into /usr/local (Wayland & full X11)
  --local-bin <path>         Install from a local built `rasklad` binary instead of downloading
  --install-gnome-ext        Linux GNOME: also install bundled GNOME Shell 45-51 extension
  --no-enable                Do not enable/start systemd or LaunchAgent services automatically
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

TMPDIR_WORK="$(mktemp -d)"
trap 'rm -rf "$TMPDIR_WORK"' EXIT
ASSET_ROOT="${TMPDIR_WORK}/unpacked"
mkdir -p "$ASSET_ROOT"

verify_sha256() {
  local workdir="$1" file="$2"
  local expected expected_hash actual_hash
  expected="$(grep -E "  (\./)?${file}\$" "${workdir}/SHA256SUMS.txt" | head -n 1 || true)"
  if [[ -z "$expected" ]]; then
    echo "Checksum entry for ${file} missing from SHA256SUMS.txt" >&2
    exit 1
  fi
  expected_hash="$(printf '%s\n' "$expected" | awk '{print $1}')"
  if command -v sha256sum >/dev/null 2>&1; then
    (cd "$workdir" && printf '%s  %s\n' "$expected_hash" "$file" | sha256sum -c -)
  elif command -v shasum >/dev/null 2>&1; then
    actual_hash="$(shasum -a 256 "${workdir}/${file}" | awk '{print $1}')"
    if [[ "$actual_hash" != "$expected_hash" ]]; then
      echo "SHA-256 mismatch for ${file}: expected ${expected_hash}, got ${actual_hash}" >&2
      exit 1
    fi
    echo "${file}: OK"
  else
    echo "Neither sha256sum nor shasum is available to verify checksums" >&2
    exit 1
  fi
}

fetch_or_stage_tarball() {
  local tarball_name="$1"
  if [[ -n "$LOCAL_BIN" ]]; then
    if [[ ! -x "$LOCAL_BIN" ]]; then
      echo "Local binary is not executable: $LOCAL_BIN" >&2
      exit 1
    fi
    cp "$LOCAL_BIN" "${ASSET_ROOT}/rasklad"
    local script_dir repo_root
    script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
    repo_root="$(cd "${script_dir}/../.." && pwd)"
    for f in LICENSE THIRD_PARTY_LICENSES.md; do
      [[ -f "${repo_root}/${f}" ]] && cp "${repo_root}/${f}" "${ASSET_ROOT}/${f}"
    done
    [[ -f "${repo_root}/data/LICENSE-DATA" ]] && cp "${repo_root}/data/LICENSE-DATA" "${ASSET_ROOT}/LICENSE-DATA"
  else
    local base_url
    if [[ "$VERSION" == "latest" ]]; then
      base_url="https://github.com/${REPO}/releases/latest/download"
    else
      base_url="https://github.com/${REPO}/releases/download/${VERSION}"
    fi
    echo "Downloading ${tarball_name} and SHA256SUMS.txt from ${base_url}..."
    curl -fsSL "${base_url}/${tarball_name}" -o "${TMPDIR_WORK}/${tarball_name}"
    curl -fsSL "${base_url}/SHA256SUMS.txt" -o "${TMPDIR_WORK}/SHA256SUMS.txt"
    echo "Verifying SHA-256 checksum..."
    verify_sha256 "$TMPDIR_WORK" "$tarball_name"
    tar -xzf "${TMPDIR_WORK}/${tarball_name}" -C "$ASSET_ROOT"
  fi
}

# ============================================================================
# macOS (Darwin) per-user installation (~/.local/bin + LaunchAgent)
# ============================================================================
if [[ "$OS_NAME" == "Darwin" ]]; then
  ARCH_RAW="$(uname -m)"
  case "$ARCH_RAW" in
    arm64|x86_64) ;;
    *) echo "Unsupported macOS architecture: $ARCH_RAW" >&2; exit 1 ;;
  esac

  fetch_or_stage_tarball "rasklad-macos-universal.tar.gz"

  BIN_SRC="${ASSET_ROOT}/rasklad"
  if [[ ! -x "$BIN_SRC" ]]; then
    echo "Could not locate executable rasklad binary in macOS archive" >&2
    exit 1
  fi

  PLIST_PATH="${HOME}/Library/LaunchAgents/io.github.kissabmi.rasklad.plist"
  UID_NUM="$(id -u)"

  # Cleanly stop any running LaunchAgent instance before replacing the binary.
  if [[ -f "$PLIST_PATH" ]]; then
    launchctl bootout "gui/${UID_NUM}" "$PLIST_PATH" 2>/dev/null || true
  fi
  if [[ -x "$USER_BIN" ]]; then
    "$USER_BIN" stop 2>/dev/null || true
  fi

  mkdir -p "${HOME}/.local/bin" "${HOME}/.local/share/licenses/rasklad" "$USER_MANIFEST_DIR" "${HOME}/Library/LaunchAgents"
  install -m 755 "$BIN_SRC" "$USER_BIN"
  for lf in LICENSE LICENSE-DATA THIRD_PARTY_LICENSES.md; do
    [[ -f "${ASSET_ROOT}/${lf}" ]] && install -m 644 "${ASSET_ROOT}/${lf}" "${HOME}/.local/share/licenses/rasklad/${lf}"
  done

  xml_escape() {
    local s="$1"
    s="${s//&/&amp;}"
    s="${s//</&lt;}"
    s="${s//>/&gt;}"
    printf '%s' "$s"
  }
  ESC_BIN="$(xml_escape "$USER_BIN")"

  cat > "$PLIST_PATH" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>io.github.kissabmi.rasklad</string>
    <key>ProgramArguments</key>
    <array>
        <string>${ESC_BIN}</string>
        <string>agent</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
EOF

  cat > "$USER_MANIFEST" <<EOF
INSTALL_OS=Darwin
INSTALL_MODE=macos-user
USER_BIN=${USER_BIN}
LAUNCH_AGENT=${PLIST_PATH}
EOF

  if [[ "$ENABLE_SERVICES" == "1" ]]; then
    launchctl bootstrap "gui/${UID_NUM}" "$PLIST_PATH"
  fi

  echo "Installed rasklad (universal macOS binary) to ${USER_BIN}"
  echo "LaunchAgent installed at ${PLIST_PATH}"
  echo ""
  echo "IMPORTANT — macOS permissions required:"
  echo "  1. Open System Settings -> Privacy & Security -> Accessibility -> add ${USER_BIN}"
  echo "  2. Open System Settings -> Privacy & Security -> Input Monitoring -> add ${USER_BIN}"
  echo "  3. Ensure ~/.local/bin is in your PATH, then run: rasklad doctor"
  echo "  Note: Release binaries are ad-hoc signed (not Apple-notarized). After upgrades,"
  echo "  macOS may require toggling the Accessibility permission once."
  exit 0
fi

# ============================================================================
# Linux installation
# ============================================================================
if [[ "$OS_NAME" != "Linux" ]]; then
  echo "Unsupported operating system: ${OS_NAME}" >&2
  exit 1
fi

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

fetch_or_stage_tarball "rasklad-linux-${ARCH}.tar.gz"

BIN_SRC="${ASSET_ROOT}/rasklad"
if [[ ! -x "$BIN_SRC" ]]; then
  BIN_SRC="$(find "$ASSET_ROOT" -maxdepth 2 -type f -name rasklad -perm -u+x | head -n 1 || true)"
fi
if [[ -z "$BIN_SRC" || ! -x "$BIN_SRC" ]]; then
  echo "Could not locate executable rasklad binary in archive" >&2
  exit 1
fi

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
INSTALL_OS=Linux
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
