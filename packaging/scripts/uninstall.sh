#!/usr/bin/env bash
set -euo pipefail

# Symmetric clean uninstaller for script-installed rasklad on Linux and macOS.
# Never removes distro package-managed /usr/bin/rasklad or pre-existing system accounts.

PURGE="0"
if [[ "${1:-}" == "--purge" ]]; then
  PURGE="1"
fi

OS_NAME="$(uname -s)"
SYS_MANIFEST="/usr/local/share/rasklad/install-manifest.env"
USER_MANIFEST="${HOME}/.local/share/rasklad/install-manifest.env"

read_kv() {
  local file="$1" key="$2"
  grep -E "^${key}=" "$file" 2>/dev/null | head -n 1 | cut -d= -f2- || true
}

# ============================================================================
# macOS (Darwin) symmetric uninstall
# ============================================================================
if [[ "$OS_NAME" == "Darwin" ]]; then
  PLIST_PATH="${HOME}/Library/LaunchAgents/io.github.kissabmi.rasklad.plist"
  UID_NUM="$(id -u)"

  if [[ -f "$USER_MANIFEST" ]]; then
    echo "Stopping script-installed macOS LaunchAgent and rasklad agent..."
    if [[ -f "$PLIST_PATH" ]]; then
      launchctl bootout "gui/${UID_NUM}" "$PLIST_PATH" 2>/dev/null || true
      rm -f "$PLIST_PATH"
    fi

    # Detect whether an external (e.g. Homebrew) rasklad agent is currently running so we
    # never stop it over the shared control socket or remove its live agent.lock directory!
    # Fail-closed: if `ps` fails, assume an external agent may exist and preserve shared cache dir.
    EXTERNAL_AGENT="0"
    if PS_OUT="$(ps -Ao args= 2>/dev/null)"; then
      while IFS= read -r proc_args; do
        case "$proc_args" in
          "${HOME}/.local/bin/rasklad "*|"${HOME}/.local/bin/rasklad") ;;
          *"/rasklad agent"*|"rasklad agent"*) EXTERNAL_AGENT="1" ;;
        esac
      done <<< "$PS_OUT"
    else
      EXTERNAL_AGENT="1"
    fi

    U_BIN="$(read_kv "$USER_MANIFEST" USER_BIN)"
    if [[ "$EXTERNAL_AGENT" == "0" && "$U_BIN" == "${HOME}/.local/bin/rasklad" && -x "$U_BIN" ]]; then
      "$U_BIN" stop 2>/dev/null || true
    fi
    if [[ "$U_BIN" == "${HOME}/.local/bin/rasklad" ]]; then
      rm -f "$U_BIN"
    fi
    rm -rf "${HOME}/.local/share/rasklad"
    rm -rf "${HOME}/.local/share/licenses/rasklad"
    if [[ "$EXTERNAL_AGENT" == "0" ]]; then
      rm -rf "${HOME}/Library/Caches/rasklad"
    else
      echo "Detected another running rasklad agent (e.g. Homebrew); preserved ~/Library/Caches/rasklad."
    fi
  else
    echo "No script-installed rasklad manifest found at ${USER_MANIFEST}."
    echo "If installed via Homebrew, uninstall with: brew services stop rasklad && brew uninstall rasklad"
  fi

  if [[ "$PURGE" == "1" ]]; then
    rm -rf "${HOME}/.config/rasklad"
    echo "Purged ${HOME}/.config/rasklad"
  else
    echo "Config preserved at ${HOME}/.config/rasklad (pass --purge to remove)."
  fi
  echo "rasklad uninstall complete on macOS."
  exit 0
fi

# ============================================================================
# Linux symmetric uninstall
# ============================================================================
echo "Stopping user rasklad agent..."
if command -v systemctl >/dev/null 2>&1 && systemctl --user show-environment >/dev/null 2>&1; then
  systemctl --user disable --now rasklad-agent.service 2>/dev/null || true
fi
if [[ -x "${HOME}/.local/bin/rasklad" ]]; then
  "${HOME}/.local/bin/rasklad" stop 2>/dev/null || true
elif [[ -x /usr/local/bin/rasklad ]]; then
  /usr/local/bin/rasklad stop 2>/dev/null || true
fi

rm -f "${HOME}/.config/systemd/user/rasklad-agent.service"
rm -f "${HOME}/.config/autostart/rasklad.desktop"
rm -rf "${HOME}/.local/share/licenses/rasklad"
rm -rf "${HOME}/.local/share/gnome-shell/extensions/rasklad@kissabmi.github.io"
if [[ -f "$USER_MANIFEST" ]]; then
  U_BIN="$(read_kv "$USER_MANIFEST" USER_BIN)"
  if [[ "$U_BIN" == "${HOME}/.local/bin/rasklad" ]]; then
    rm -f "$U_BIN"
  fi
  rm -rf "${HOME}/.local/share/rasklad"
fi
if command -v systemctl >/dev/null 2>&1 && systemctl --user show-environment >/dev/null 2>&1; then
  systemctl --user daemon-reload 2>/dev/null || true
fi

if [[ -e /usr/bin/rasklad && ! -f "$SYS_MANIFEST" ]]; then
  echo "Detected package-managed /usr/bin/rasklad (not installed by install.sh)."
  echo "Please remove the system package using your distribution package manager."
fi

if [[ -f "$SYS_MANIFEST" ]]; then
  MANIFEST_UID="$(stat -c '%u' "$SYS_MANIFEST" 2>/dev/null || echo 99999)"
  if [[ "$MANIFEST_UID" != "0" ]]; then
    echo "Refusing to trust non-root manifest at ${SYS_MANIFEST}." >&2
    exit 1
  fi

  SUDO=""
  if [[ "$EUID" -ne 0 ]]; then
    SUDO="sudo"
  fi

  CREATED_USER="$(read_kv "$SYS_MANIFEST" CREATED_USER)"
  echo "Removing script-installed /usr/local/bin/rasklad, helper unit, and udev rule..."
  $SUDO systemctl disable --now rasklad-helper.service 2>/dev/null || true
  $SUDO rm -f /etc/systemd/system/rasklad-helper.service
  $SUDO rm -f /etc/udev/rules.d/60-rasklad-uinput.rules
  $SUDO rm -f /usr/local/bin/rasklad
  $SUDO rm -rf /usr/local/share/licenses/rasklad
  $SUDO rm -rf /usr/local/share/rasklad
  $SUDO systemctl daemon-reload 2>/dev/null || true

  # Restore /dev/uinput ownership/mode BEFORE removing the `rasklad` group!
  $SUDO udevadm control --reload-rules 2>/dev/null || true
  $SUDO udevadm trigger --subsystem-match=misc --sysname-match=uinput 2>/dev/null || true
  $SUDO udevadm settle 2>/dev/null || true

  if [[ "$CREATED_USER" == "1" ]] && id -u rasklad >/dev/null 2>&1; then
    $SUDO userdel rasklad 2>/dev/null || true
    if getent group rasklad >/dev/null 2>&1; then
      $SUDO groupdel rasklad 2>/dev/null || true
    fi
  fi
fi

if [[ "$PURGE" == "1" ]]; then
  rm -rf "${HOME}/.config/rasklad"
  echo "Purged ${HOME}/.config/rasklad"
else
  echo "Config preserved at ${HOME}/.config/rasklad (pass --purge to remove)."
fi

echo "rasklad cleanly uninstalled."
