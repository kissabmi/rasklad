# rasklad

**Лёгкий кроссплатформенный автоматический переключатель раскладки RU ↔ EN (`US QWERTY ↔ RU ЙЦУКЕН`) для Linux (Wayland + X11), Windows 10/11 и macOS (Apple Silicon + Intel).**

[English version](README.md)

Написал `ghbdtn`, `rfr ltkf&` (`как дела?`) или `руддщ` в неправильной раскладке? `rasklad` автоматически определит ошибку, переключит раскладку, аккуратно заменит слово и даст мгновенный одношаговый Undo, если слово менять не нужно было.

---

## Главные особенности

- **Точность прежде всего**: встроенные FST-словари (120 тыс. русских + 80 тыс. английских слов) и символьные 2-/3-граммы (~1.7 МБ внутри единого лёгкого бинаря). CLI-команды (`git`, `ssh`, `docker`, `kubectl`), URL, пути файлов, camelCase, аббревиатуры, русский сленг (`крч`, `чето`, `типо`, `спс`) и слова из 1–2 букв защищены от ложных срабатываний.
- **Никаких тяжёлых GUI-зависимостей**: чистый Rust только поверх системных API ОС — без GTK4, Qt, Adwaita, Hunspell, Electron и Python (`ldd` на Linux показывает только `libc`, `libm`, `libgcc_s`; на macOS — только системные фреймворки Apple).
- **Linux (Wayland + X11), Windows 10/11 и macOS**: единая кодовая база, один бинарь `rasklad` (включая поддержку обеих русских раскладок macOS — **Русская** и **Русская – ПК**).
- **Безопасность и приватность**:
  - Терминалы и IDE автоматически работают в режиме `ManualOnly`, менеджеры паролей — в `Disabled` (там, где доступно отслеживание активного приложения).
  - Подтверждённые поля паролей (**AT-SPI2** на Linux, **UI Automation** на Windows, **Secure Input + AXUIElement** на macOS) блокируются **всегда**. Неизвестные поля (`FieldState::Unknown`) на macOS блокируются fail-closed по умолчанию (`strict_password_guard = true`), а на Linux/Windows включаются опцией `strict_password_guard = true` в `config.toml`.
  - Набираемый текст живёт только в оперативной памяти, очищается при смене окна, клике мыши, `Enter` или блокировке экрана и **никогда** не пишется в логи, Waybar, трей или сеть.
  - Минимальные привилегии на Linux: пакет сам не добавляет интерактивного пользователя в `input` и не выдаёт правило `uaccess` на `/dev/uinput`.

---

## Матрица совместимости

Мы честно разделяем окружения, проверенные вживую на реальных машинах, и окружения, проверенные на CI / по официальным протоколам:

| Окружение | Статус | Автопереключение (`Space`) | `Enter` в чатах | Активное окно / пароли | Примечания |
| --- | --- | :---: | :---: | :---: | --- |
| **Arch / Hyprland (Wayland)** | **Проверено вживую** | Да | Да | `hyprctl` + AT-SPI2 | Встроенный модуль `rasklad waybar` |
| **Windows 10 / 11 (x86_64)** | **Проверено вживую** | Да | Да | Win32 + UIA + UIPI | Без UAC, нативный трей Win32, `KEYEVENTF_UNICODE` |
| **macOS (arm64 + x86_64)** | Сборка и тесты в CI (`macos-latest`), живой тест на Mac в очереди | Реализовано (тест на Mac в очереди) | Нет (v0.2) | `NSWorkspace` + AX + `IsSecureEventInputEnabled` | Нативный статус-бар (`NSStatusBar`), обе раскладки `Russian` и `RussianWin` |
| **X11 (без прав root)** | Реализовано по протоколу | Да | Нет (пассивный XI2) | XKB + EWMH + AT-SPI2 | Работает **без `sudo` и helper** |
| **X11 (с `rasklad-helper`)** | Реализовано по протоколу | Да | Да | XKB + EWMH + AT-SPI2 | Полный перехват `Enter` + `uinput` |
| **Sway / wlroots** | Реализовано по протоколу | Да | Да | `sway` IPC + AT-SPI2 | Раскладка + активный `app_id`/`window_id` |
| **Niri** | Реализовано по протоколу | Да | Да | `niri` JSON IPC + AT-SPI2 | Раскладка + активный `app_id`/`window_id` |
| **GNOME Shell 45–51 (Wayland)** | Реализовано по протоколу | Да (с расширением) | Да (с расширением) | Встроенное расширение + AT-SPI2 | Команда `rasklad install-gnome-ext` |
| **KDE Plasma 6 (Wayland)** | Реализовано по протоколу | Да | Нет | Только AT-SPI2 (нет focus window ID) | Переключение раскладки через `org.kde.keyboard` |
| **COSMIC / River / LabWC** | Fallback | Нет | Нет | Только AT-SPI2 | Безопасный деградированный режим до появления IPC |

---

## Что умеет v0.2

- **Автопереключение RU ↔ EN** по `Space` в обычных приложениях и чатах, и по `Enter` в чатах/браузерах (там, где доступен проверяемый `window_id` и перехват `Enter`; на macOS в v0.2 удержание `Enter` выключено до живой проверки на Mac).
- **Обе русские раскладки macOS**: корректно работают и **Русская – ПК** (`com.apple.keylayout.RussianWin`), и **Apple Русская** (`com.apple.keylayout.Russian`, где `\` = `ё`, `Shift+6` = `,`, `Shift+7` = `.`, `/` = `/?`), а на неподдерживаемых IME/раскладках агент честно переходит в pass-through.
- **Мгновенный одношаговый Undo**: нажми `Backspace` сразу после автозамены по пробелу (в течение 5 секунд, до следующего `Space` или `Enter`) — или `Ctrl+Shift+Z` на Windows/macOS — чтобы вернуть исходное слово и раскладку. Undo исключает слово на текущую сессию; чтобы добавить слово навсегда в `config.toml`, используй `rasklad ignore <слово> --forever`.
- **Ручная конвертация**: клавиша `Pause` (Linux/Windows) или `Ctrl+Shift+Space` (macOS по умолчанию, настраивается; `Double-Shift` работает в X11 без helper) для последнего слова и `rasklad convert-selection` для выделенного текста.
- **Исправление регистра**: Double-Caps (`ПРивет` → `Привет`, `VFibyf` → `Машина`) и инвертированный CapsLock (`пРИВЕТ` → `Привет` + выключение CapsLock на Linux/Windows; аппаратное переключение CapsLock на macOS в v0.2 пропущено), не трогая аббревиатуры (`HTTP`, `NASA`, `ГОСТ`, `МВД`).
- **Нативный трей и Waybar**: StatusNotifierItem (Linux), Win32 `Shell_NotifyIconW` (Windows), `NSStatusBar` (macOS, без иконки в Dock) и приватный JSON-поток `rasklad waybar` ([инструкция](docs/waybar.md)).

---

## Установка

### macOS (Apple Silicon + Intel, Universal-бинарь, без `sudo`)

Скачай версионированный `install.sh` и `SHA256SUMS.txt` из [GitHub Releases](https://github.com/kissabmi/rasklad/releases/latest), проверь контрольную сумму и запусти:

```bash
curl -fsSLO https://github.com/kissabmi/rasklad/releases/latest/download/install.sh \
  && curl -fsSLO https://github.com/kissabmi/rasklad/releases/latest/download/SHA256SUMS.txt \
  && grep '  install.sh$' SHA256SUMS.txt | shasum -a 256 -c - \
  && bash install.sh
```

Либо используй готовую Homebrew-формулу `rasklad.rb`, приложенную к каждому релизу.

**Необходимые разрешения macOS:**
1. Открой **Системные настройки → Конфиденциальность и безопасность → Универсальный доступ (Accessibility)** и добавь `~/.local/bin/rasklad` (или путь из Homebrew `opt_bin`).
2. Открой **Мониторинг ввода (Input Monitoring)** и добавь тот же бинарник.
3. Проверь настройку без всплывающих системных окон: `rasklad doctor`.

> Примечание: релизные бинарники подписаны ad-hoc (`codesign --force --sign -`), без Apple Notarization. После обновления macOS может попросить один раз переключить галочку в Accessibility.

**Удаление (macOS):**

```bash
curl -fsSLO https://github.com/kissabmi/rasklad/releases/latest/download/uninstall.sh \
  && curl -fsSLO https://github.com/kissabmi/rasklad/releases/latest/download/SHA256SUMS.txt \
  && grep '  uninstall.sh$' SHA256SUMS.txt | shasum -a 256 -c - \
  && bash uninstall.sh
```

### Linux

Скачай версионированный `install.sh` и `SHA256SUMS.txt` из [GitHub Releases](https://github.com/kissabmi/rasklad/releases/latest), проверь контрольную сумму перед запуском и выполни:

```bash
# Wayland (Hyprland/KDE/GNOME/Sway/Niri) или полный X11 с helper:
curl -fsSLO https://github.com/kissabmi/rasklad/releases/latest/download/install.sh \
  && curl -fsSLO https://github.com/kissabmi/rasklad/releases/latest/download/SHA256SUMS.txt \
  && grep '  install.sh$' SHA256SUMS.txt | sha256sum -c - \
  && bash install.sh --with-helper

# Или только X11 без sudo (установка в ~/.local/bin):
curl -fsSLO https://github.com/kissabmi/rasklad/releases/latest/download/install.sh \
  && curl -fsSLO https://github.com/kissabmi/rasklad/releases/latest/download/SHA256SUMS.txt \
  && grep '  install.sh$' SHA256SUMS.txt | sha256sum -c - \
  && bash install.sh --x11-only
```

При установке через `.deb`, `.rpm` или Arch `PKGBUILD` (устанавливают `/usr/bin/rasklad`) включи сервисы после установки пакета:

```bash
# Wayland или полный X11:
sudo systemctl enable --now rasklad-helper.service
systemctl --user enable --now rasklad-agent.service

# GNOME Wayland — дополнительно установи и включи встроенное расширение:
rasklad install-gnome-ext
# Перезайди в сессию GNOME, затем:
gnome-extensions enable rasklad@kissabmi.github.io
```

**Удаление (Linux, установка скриптом):**

```bash
curl -fsSLO https://github.com/kissabmi/rasklad/releases/latest/download/uninstall.sh \
  && curl -fsSLO https://github.com/kissabmi/rasklad/releases/latest/download/SHA256SUMS.txt \
  && grep '  uninstall.sh$' SHA256SUMS.txt | sha256sum -c - \
  && bash uninstall.sh
```

### Windows 10/11 (без прав администратора и без UAC)

Установи пользовательский `.msi` со страницы [GitHub Releases](https://github.com/kissabmi/rasklad/releases/latest) или запусти проверенный PowerShell-установщик:

```powershell
Invoke-WebRequest -Uri https://github.com/kissabmi/rasklad/releases/latest/download/install.ps1 -OutFile install.ps1
Invoke-WebRequest -Uri https://github.com/kissabmi/rasklad/releases/latest/download/SHA256SUMS.txt -OutFile SHA256SUMS.txt
# Сверь хэш: (Get-FileHash -Algorithm SHA256 .\install.ps1).Hash
.\install.ps1 -EnableAutostart -StartNow
```

**Удаление (Windows, установка скриптом):**

```powershell
.\uninstall.ps1
```

*(Если устанавливал через MSI — удаляй штатно через Параметры Windows → Установленные приложения.)*

### Сборка из исходников

```bash
git clone https://github.com/kissabmi/rasklad.git
cd rasklad
cargo build --release --locked -p rasklad
./target/release/rasklad doctor
```

---

## Модель безопасности

- **Linux Wayland / разделение процессов**: сервис `rasklad-helper.service` работает под отдельным системным пользователем `rasklad` (`SupplementaryGroups=input`). Правило `60-rasklad-uinput.rules` назначает `/dev/uinput` группе `rasklad` с правами `0660` (более поздние правила udev в дистрибутиве могут независимо менять ACL/группу на вашей системе). Агент проверяется через `SO_PEERCRED` и активную сессию `systemd-logind`, `LockedHint` опрашивается каждые 250 мс для снятия перехвата при блокировке экрана, время удержания ограничено 250 мс, а за сервисом следит `WatchdogSec=2s`. Аппаратный аварийный сброс: **`Left Ctrl + Left Alt + Left Shift + Esc`** (проверяется даже во время активного удержания).
- **Windows**: работает на обычном уровне Medium Integrity (без UAC). Управляющий Named Pipe привязан к SID текущего пользователя (`\\.\pipe\rasklad-agent-<SID>`) с DACL только для владельца, `PIPE_REJECT_REMOTE_CLIENTS` и `SECURITY_IDENTIFICATION`. Окна с повышенными правами (UIPI) определяются по Token Integrity Level и безопасно пропускаются.
- **macOS**: работает без `sudo` как пользовательский LaunchAgent (`LimitLoadToSessionType=Aqua`). Использует lock-free `CGEventTap` с 0-ms бюджетом (`rtrb` SPSC + 30-мс `CFRunLoopTimer` watchdog), fail-closed защиту паролей через `IsSecureEventInputEnabled()` и `AXSecureTextField` (`strict_password_guard = true` по умолчанию), помечает свои события через `kCGEventSourceUserData` и проверяет обе стороны приватного Unix-сокета (`~/Library/Caches/rasklad/agent.sock`, `0700`/`0600`) через `getpeereid`.

---

## Команды CLI и диагностика

```bash
rasklad doctor                    # Проверка ОС, бэкенда/TCC, раскладок, прав и агента
rasklad doctor --test ghbdtn      # Проверить классификатор на любом слове
rasklad status --json             # Статус в JSON
rasklad pause                     # Поставить автопереключение на паузу
rasklad resume                    # Возобновить автопереключение
rasklad toggle                    # Переключить паузу
rasklad reload                    # Перезагрузить config.toml в работающем агенте
rasklad ignore <слово> --forever  # Навсегда добавить слово в исключения
rasklad convert-selection         # Конвертировать выделенный текст
rasklad waybar                    # Приватный JSON-поток для Waybar (только Linux, см. docs/waybar.md)
rasklad stop                      # Аккуратно остановить агент
```

Конфиг хранится в `~/.config/rasklad/config.toml` (Linux и macOS) или `%APPDATA%\rasklad\config.toml` (Windows).

---

## Лицензии

- **Исходный код**: [MIT License](LICENSE).
- **Встроенные частотные модели**: скомпилированы из [`hermitdave/FrequencyWords`](https://github.com/hermitdave/FrequencyWords) (OpenSubtitles 2018, точный коммит и SHA-256 зафиксированы в `data/MANIFEST.json`), лицензия **CC BY-SA 4.0**. Подробности — в [`data/LICENSE-DATA`](data/LICENSE-DATA) и [`THIRD_PARTY_LICENSES.md`](THIRD_PARTY_LICENSES.md).
