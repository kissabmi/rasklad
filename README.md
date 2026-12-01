# rasklad

**Automatic RU ↔ EN (`US QWERTY ↔ RU ЙЦУКЕН`) keyboard layout switcher and text corrector for Linux (Wayland + X11), Windows 10/11, and macOS (Apple Silicon + Intel).**

[Русская версия](README.ru.md)

Typed `ghbdtn`, `rfr ltkf&` (`как дела?`), or `руддщ` in the wrong keyboard layout? `rasklad` detects it automatically, switches the active keyboard layout, replaces the word cleanly, and gives you instant single-step Undo if you ever disagree.

---

## Why rasklad?

- **Precision-first detection**: embedded FST dictionaries (120k RU + 80k EN) + character 2-gram/3-gram models (~1.7 MB compiled into a single lightweight binary) with strict protection for CLI commands (`git`, `ssh`, `docker`, `kubectl`), URLs, file paths, camelCase, acronyms, Russian chat slang (`крч`, `чето`, `типо`, `спс`), and 1–2 letter words.
- **Zero heavy GUI dependencies**: pure Rust binary using native OS APIs only — **zero** GTK4, Qt, Adwaita, Hunspell, Electron, or Python runtime dependencies (`ldd` on Linux links only `libc`, `libm`, `libgcc_s`; macOS links only Apple system frameworks).
- **Truly cross-platform**: one codebase covering Linux (Wayland + X11, including an unprivileged zero-root X11 mode), Windows 10/11, and macOS (both Apple Russian and Russian PC layouts).
- **Safety & privacy built in**:
  - Terminals and IDEs stay in `ManualOnly`; password managers stay `Disabled` (where active app tracking is supported).
  - Confirmed password fields detected via **AT-SPI2** (Linux), **UI Automation** (Windows), and **Secure Input + AXUIElement** (macOS) are **always** blocked. Unknown fields (`FieldState::Unknown`) are blocked fail-closed by default on macOS (`strict_password_guard = true`), and opt-in on Linux/Windows (`strict_password_guard = false` by default).
  - Typed words are kept strictly in RAM, cleared on window change, mouse click, `Enter`, or session lock, and **never** written to logs, Waybar, tray, or network.
  - Least-privilege Linux package defaults: this package never adds your interactive user to `input` or adds a `uaccess` rule on `/dev/uinput`.

---

## Compatibility Matrix

We explicitly distinguish between environments verified live on real machines and environments built/verified against official protocol specs or CI runners:

| Environment | Status | Auto-Switch (`Space`) | `Enter` in Chats | Active App / Password Guard | Notes |
| --- | --- | :---: | :---: | :---: | --- |
| **Arch / Hyprland (Wayland)** | **Live-verified** | Yes | Yes | `hyprctl` + AT-SPI2 | Native `rasklad waybar` module included |
| **Windows 10 / 11 (x86_64)** | **Live-verified** | Yes | Yes | Win32 + UIA + UIPI check | Zero UAC, native Win32 tray, `KEYEVENTF_UNICODE` |
| **macOS (arm64 + x86_64)** | CI build + CLI tests (`macos-latest`), physical Mac live test pending | Implemented (pending Mac test) | No (v0.2) | `NSWorkspace` + AX + `IsSecureEventInputEnabled` | Native menu bar (`NSStatusBar`), supports both `Russian` & `RussianWin` |
| **X11 (unprivileged mode)** | Protocol-implemented | Yes | No (passive XI2) | XKB + EWMH + AT-SPI2 | Works with **zero root / zero helper** |
| **X11 (with `rasklad-helper`)** | Protocol-implemented | Yes | Yes | XKB + EWMH + AT-SPI2 | Full `Enter` hold + `uinput` replay |
| **Sway / wlroots** | Protocol-implemented | Yes | Yes | `sway` IPC + AT-SPI2 | Layout + active `app_id`/`window_id` |
| **Niri** | Protocol-implemented | Yes | Yes | `niri` JSON IPC + AT-SPI2 | Layout + active `app_id`/`window_id` |
| **GNOME Shell 45–51 (Wayland)** | Protocol-implemented | Yes (with bundled ext) | Yes (with bundled ext) | Bundled GNOME ext + AT-SPI2 | Run `rasklad install-gnome-ext` |
| **KDE Plasma 6 (Wayland)** | Protocol-implemented | Yes | No | AT-SPI2 only (no focus window ID yet) | D-Bus `org.kde.keyboard` layout switch |
| **COSMIC / River / LabWC** | Fallback | No | No | AT-SPI2 only | Safe degraded mode until compositor IPC is added |

---

## Features (v0.2)

- **Automatic RU ↔ EN switching** on `Space` in general apps & chats, and on `Enter` in chats/browsers (where a verifiable focus `window_id` and Enter hold are active; `Enter` hold is off on macOS in v0.2 until verified on physical hardware).
- **Both Russian macOS layouts supported**: handles both **Russian – PC** (`com.apple.keylayout.RussianWin`) and **Apple Russian** (`com.apple.keylayout.Russian`, with `Backslash = ё`, `Shift+6 = ,`, `Shift+7 = .`, `Slash = /?`), and enters clean pass-through on unsupported IMEs/layouts.
- **Instant single-step Undo**: press `Backspace` immediately after an automatic `Space` replacement (within 5 seconds, before another `Space` or `Enter`) — or `Ctrl+Shift+Z` on Windows/macOS — to restore the original word and layout. Undo adds that word to the current session's ignore list; use `rasklad ignore <word> --forever` to save it permanently in `config.toml`.
- **Manual conversion**: press `Pause` (Linux/Windows default) or `Ctrl+Shift+Space` (macOS default, configurable; `Double-Shift` works in unprivileged X11 mode) to convert the last typed word, or run `rasklad convert-selection` to convert selected text.
- **Case typo fixes**: fixes accidental Double-Caps (`ПРивет` → `Привет`, `VFibyf` → `Машина`) and inverted CapsLock (`пРИВЕТ` → `Привет` + toggles CapsLock off on Linux/Windows; hardware CapsLock toggling is skipped on macOS in v0.2), while preserving acronyms (`HTTP`, `NASA`, `ГОСТ`, `МВД`).
- **Native lightweight tray & CLI**: StatusNotifierItem (Linux), Win32 `Shell_NotifyIconW` (Windows), `NSStatusBar` accessory app (macOS, no Dock icon), plus Waybar streaming JSON ([`docs/waybar.md`](docs/waybar.md)).

---

## Installation

### macOS (Apple Silicon + Intel, Universal binary, zero sudo)

Download the versioned `install.sh` and `SHA256SUMS.txt` from [GitHub Releases](https://github.com/kissabmi/rasklad/releases/latest), verify the checksum, and run:

```bash
curl -fsSLO https://github.com/kissabmi/rasklad/releases/latest/download/install.sh \
  && curl -fsSLO https://github.com/kissabmi/rasklad/releases/latest/download/SHA256SUMS.txt \
  && grep '  install.sh$' SHA256SUMS.txt | shasum -a 256 -c - \
  && bash install.sh
```

Or use the rendered Homebrew formula `rasklad.rb` attached to each GitHub Release.

**Required macOS permissions:**
1. Open **System Settings → Privacy & Security → Accessibility** and add `~/.local/bin/rasklad` (or your Homebrew `opt_bin` path).
2. Open **System Settings → Privacy & Security → Input Monitoring** and add the same binary.
3. Run `rasklad doctor` to verify TCC permissions and enabled input sources without triggering popups.

> Note: Release binaries are ad-hoc signed (`codesign --force --sign -`), not Apple-notarized. After upgrades, macOS may require toggling the Accessibility entry once.

**Uninstall (macOS):**

```bash
curl -fsSLO https://github.com/kissabmi/rasklad/releases/latest/download/uninstall.sh \
  && curl -fsSLO https://github.com/kissabmi/rasklad/releases/latest/download/SHA256SUMS.txt \
  && grep '  uninstall.sh$' SHA256SUMS.txt | shasum -a 256 -c - \
  && bash uninstall.sh
```

### Linux

Download the versioned `install.sh` and `SHA256SUMS.txt` from [GitHub Releases](https://github.com/kissabmi/rasklad/releases/latest), verify the checksum before executing, and run:

```bash
# Wayland (Hyprland/KDE/GNOME/Sway/Niri) or full X11 mode with helper:
curl -fsSLO https://github.com/kissabmi/rasklad/releases/latest/download/install.sh \
  && curl -fsSLO https://github.com/kissabmi/rasklad/releases/latest/download/SHA256SUMS.txt \
  && grep '  install.sh$' SHA256SUMS.txt | sha256sum -c - \
  && bash install.sh --with-helper

# Or unprivileged X11-only mode (no sudo, installs to ~/.local/bin):
curl -fsSLO https://github.com/kissabmi/rasklad/releases/latest/download/install.sh \
  && curl -fsSLO https://github.com/kissabmi/rasklad/releases/latest/download/SHA256SUMS.txt \
  && grep '  install.sh$' SHA256SUMS.txt | sha256sum -c - \
  && bash install.sh --x11-only
```

For `.deb`, `.rpm`, or Arch `PKGBUILD` installations (which install `/usr/bin/rasklad`), enable the services after installing the package:

```bash
# Wayland or full X11:
sudo systemctl enable --now rasklad-helper.service
systemctl --user enable --now rasklad-agent.service

# GNOME Wayland — also install and enable the bundled extension:
rasklad install-gnome-ext
# Log out & back in, then:
gnome-extensions enable rasklad@kissabmi.github.io
```

**Uninstall (script-installed Linux):**

```bash
curl -fsSLO https://github.com/kissabmi/rasklad/releases/latest/download/uninstall.sh \
  && curl -fsSLO https://github.com/kissabmi/rasklad/releases/latest/download/SHA256SUMS.txt \
  && grep '  uninstall.sh$' SHA256SUMS.txt | sha256sum -c - \
  && bash uninstall.sh
```

### Windows 10/11 (Per-user, no Administrator / no UAC)

Either install the per-user `.msi` from [GitHub Releases](https://github.com/kissabmi/rasklad/releases/latest), or run the verified PowerShell installer:

```powershell
Invoke-WebRequest -Uri https://github.com/kissabmi/rasklad/releases/latest/download/install.ps1 -OutFile install.ps1
Invoke-WebRequest -Uri https://github.com/kissabmi/rasklad/releases/latest/download/SHA256SUMS.txt -OutFile SHA256SUMS.txt
# Compare: (Get-FileHash -Algorithm SHA256 .\install.ps1).Hash
.\install.ps1 -EnableAutostart -StartNow
```

**Uninstall (script-installed Windows):**

```powershell
.\uninstall.ps1
```

*(If installed via MSI, uninstall via Windows Settings → Installed apps.)*

### Build from Source

```bash
git clone https://github.com/kissabmi/rasklad.git
cd rasklad
cargo build --release --locked -p rasklad
./target/release/rasklad doctor
```

---

## Security Model (Linux, Windows & macOS)

- **Linux Wayland / Helper split**: `rasklad-helper.service` runs under a dedicated system account (`User=rasklad`, `SupplementaryGroups=input`). The bundled udev rule `60-rasklad-uinput.rules` assigns `/dev/uinput` to `GROUP="rasklad", MODE="0660"` (later distro udev rules may independently adjust ACLs/group on your system). The helper authenticates connecting agents via `SO_PEERCRED` against the active `systemd-logind` seat session, polls `LockedHint` every 250 ms to drop grabs when the screen locks, enforces a 250 ms single-use hold deadline, and is guarded by a `WatchdogSec=2s` systemd watchdog. Hardware emergency release chord: **`Left Ctrl + Left Alt + Left Shift + Esc`** (checked even during an active hold).
- **Windows**: runs unprivileged at Medium Integrity (no UAC). Control IPC uses a per-user SID Named Pipe (`\\.\pipe\rasklad-agent-<SID>`) with an owner-only SDDL DACL, `PIPE_REJECT_REMOTE_CLIENTS`, and `SECURITY_IDENTIFICATION`. Elevated windows (UIPI) are detected via Token Integrity Level and skipped cleanly.
- **macOS**: runs unprivileged as a per-user LaunchAgent (`LimitLoadToSessionType=Aqua`). Uses a 0-ms lock-free `CGEventTap` (`rtrb` SPSC + 30 ms `CFRunLoopTimer` hold watchdog), checks `IsSecureEventInputEnabled()` and `AXSecureTextField` fail-closed (`strict_password_guard = true` by default), tags synthetic events via `kCGEventSourceUserData`, and authenticates its private `0700`/`0600` Unix control socket (`~/Library/Caches/rasklad/agent.sock`) on both sides with `getpeereid`.

---

## CLI Usage & Diagnostics

```bash
rasklad doctor                    # Inspect OS, backend/TCC, layouts, permissions, running agent
rasklad doctor --test ghbdtn      # Dry-run the classifier on any word
rasklad status --json             # Machine-readable status snapshot
rasklad pause                     # Pause automatic switching
rasklad resume                    # Resume automatic switching
rasklad toggle                    # Toggle paused state
rasklad reload                    # Reload config.toml in the running agent
rasklad ignore <word> --forever   # Permanently ignore a word
rasklad convert-selection         # Convert currently selected text
rasklad waybar                    # Privacy-safe Waybar JSON stream (Linux only, see docs/waybar.md)
rasklad stop                      # Cleanly stop the running agent
```

Configuration lives at `~/.config/rasklad/config.toml` (Linux & macOS) or `%APPDATA%\rasklad\config.toml` (Windows).

---

## Licenses & Attribution

- **Source code**: [MIT License](LICENSE).
- **Embedded language frequency models**: derived from [`hermitdave/FrequencyWords`](https://github.com/hermitdave/FrequencyWords) (2018 OpenSubtitles lists, pinned commit recorded in `data/MANIFEST.json`), licensed under **CC BY-SA 4.0**. See [`data/LICENSE-DATA`](data/LICENSE-DATA) and [`THIRD_PARTY_LICENSES.md`](THIRD_PARTY_LICENSES.md).
