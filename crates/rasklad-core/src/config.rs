use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Effective trigger policy for the active application.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppProfile {
    /// Chats and browsers: auto-convert on Space and Enter (where trigger hold is supported).
    ChatBrowser,
    /// Ordinary desktop apps: auto-convert on Space only.
    General,
    /// Terminals, IDEs, games: no auto-conversion, manual hotkey only.
    ManualOnly,
    /// Password managers & user-excluded apps: disabled completely.
    Disabled,
}

/// Three-state text field classification (addresses in-window focus transitions like web password inputs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldState {
    EditableNormal,
    Password,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RaskladConfig {
    pub enabled: bool,
    pub auto_switch_en_to_ru: bool,
    pub auto_switch_ru_to_en: bool,
    /// Enable Space auto-trigger in General & ChatBrowser profiles.
    pub trigger_on_space: bool,
    /// Enable Enter auto-trigger in ChatBrowser profile (only when input layer can hold Enter).
    pub trigger_on_enter_in_chats: bool,
    /// Opt-in conversion of unambiguous 2-letter RU words (`yt`->`не`, `lf`->`да`, `yf`->`на`, ...).
    pub convert_safe_two_letter: bool,
    /// Respect manual layout change by skipping auto-conversion on the immediately following word.
    pub respect_manual_switch: bool,
    /// Fix accidental double capitals (`ПРивет` -> `Привет`, `VFibyf` -> `Машина`).
    pub fix_double_caps: bool,
    /// Fix inverted CapsLock (`пРИВЕТ` -> `Привет` + toggle CapsLock).
    pub fix_inverted_capslock: bool,
    /// Enable single-Backspace immediate Undo after Space auto-conversion.
    pub undo_on_immediate_backspace: bool,
    /// Auto-add word to session ignore list after Undo, and persist on second Undo.
    pub auto_learn_on_undo: bool,
    /// When true, suspend accumulation/auto-switch while `FieldState::Unknown` (strict password safety).
    /// Defaults to false so apps without AT-SPI/UIA still work on Space, while confirmed Password fields
    /// are ALWAYS blocked unconditionally.
    pub strict_password_guard: bool,
    /// Manual convert hotkey (`pause` | `double_shift` | `ctrl_shift_space`).
    pub manual_hotkey: String,
    /// Undo hotkey (`ctrl_shift_z` | `none`).
    pub undo_hotkey: String,
    /// Show system tray icon by default.
    pub show_tray: bool,
    /// App identifiers (lowercase exe name / WM_CLASS / app_id) using `ChatBrowser` profile.
    pub chat_browser_apps: Vec<String>,
    /// App identifiers using `ManualOnly` profile (terminals, IDEs, games).
    pub manual_only_apps: Vec<String>,
    /// App identifiers using `Disabled` profile (password managers, user exclusions).
    pub disabled_apps: Vec<String>,
    /// User-supplied words that must NEVER be auto-converted (lowercase).
    pub ignore_words: Vec<String>,
    /// Applications on Windows that prefer scancode replay instead of `KEYEVENTF_UNICODE`.
    pub windows_scancode_apps: Vec<String>,
}

impl Default for RaskladConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_switch_en_to_ru: true,
            auto_switch_ru_to_en: true,
            trigger_on_space: true,
            trigger_on_enter_in_chats: true,
            convert_safe_two_letter: false,
            respect_manual_switch: true,
            fix_double_caps: true,
            fix_inverted_capslock: true,
            undo_on_immediate_backspace: true,
            auto_learn_on_undo: false,
            strict_password_guard: cfg!(target_os = "macos"),
            manual_hotkey: if cfg!(target_os = "macos") {
                "ctrl_shift_space".to_string()
            } else {
                "pause".to_string()
            },
            undo_hotkey: "ctrl_shift_z".to_string(),
            show_tray: true,
            chat_browser_apps: vec![
                "telegram".into(),
                "telegram-desktop".into(),
                "org.telegram.desktop".into(),
                "ru.keepcoder.telegram".into(),
                "com.tdesktop.telegram".into(),
                "discord".into(),
                "com.hnc.discord".into(),
                "vesktop".into(),
                "slack".into(),
                "com.tinyspeck.slackmacgap".into(),
                "element".into(),
                "signal".into(),
                "firefox".into(),
                "org.mozilla.firefox".into(),
                "chromium".into(),
                "google-chrome".into(),
                "com.google.chrome".into(),
                "chrome".into(),
                "com.apple.safari".into(),
                "company.thebrowser.browser".into(),
                "brave-browser".into(),
                "brave".into(),
                "vivaldi".into(),
                "msedge".into(),
                "zen".into(),
                "opera".into(),
                "yandex-browser".into(),
            ],
            manual_only_apps: vec![
                "kitty".into(),
                "net.kovidgoyal.kitty".into(),
                "alacritty".into(),
                "wezterm".into(),
                "org.wezfurlong.wezterm".into(),
                "foot".into(),
                "ghostty".into(),
                "com.mitchellh.ghostty".into(),
                "com.apple.terminal".into(),
                "com.googlecode.iterm2".into(),
                "dev.warp.warp-stable".into(),
                "konsole".into(),
                "gnome-terminal".into(),
                "kgx".into(),
                "xterm".into(),
                "urxvt".into(),
                "windowsterminal".into(),
                "wt".into(),
                "cmd".into(),
                "powershell".into(),
                "pwsh".into(),
                "conhost".into(),
                "code".into(),
                "com.microsoft.vscode".into(),
                "com.microsoft.vscodeinsiders".into(),
                "code-oss".into(),
                "codium".into(),
                "zed".into(),
                "com.jetbrains.*".into(),
                "idea".into(),
                "clion".into(),
                "rustrover".into(),
                "pycharm".into(),
                "nvim".into(),
            ],
            disabled_apps: vec![
                "keepassxc".into(),
                "org.keepassxc.keepassxc".into(),
                "bitwarden".into(),
                "com.bitwarden.desktop".into(),
                "1password".into(),
                "com.1password.1password".into(),
                "com.agilebits.onepassword7".into(),
                "com.apple.keychainaccess".into(),
                "com.apple.passwords".into(),
                "com.apple.securityagent".into(),
                "com.apple.loginwindow".into(),
                "pass".into(),
                "seahorse".into(),
                "polkit-gnome-authentication-agent-1".into(),
                "hyprpolkitagent".into(),
                "pinentry".into(),
            ],
            ignore_words: Vec::new(),
            windows_scancode_apps: Vec::new(),
        }
    }
}

impl RaskladConfig {
    pub fn default_path() -> PathBuf {
        #[cfg(target_os = "windows")]
        {
            if let Ok(appdata) = std::env::var("APPDATA") {
                return PathBuf::from(appdata).join("rasklad").join("config.toml");
            }
        }
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            return PathBuf::from(xdg).join("rasklad").join("config.toml");
        }
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home)
                .join(".config")
                .join("rasklad")
                .join("config.toml");
        }
        PathBuf::from("rasklad.toml")
    }

    /// Default path for persisting single-Undo word counts across sessions (used only when
    /// `auto_learn_on_undo = true`). Stored right next to `config.toml`.
    pub fn undo_state_path() -> PathBuf {
        Self::undo_state_path_for(&Self::default_path())
    }

    pub fn undo_state_path_for(config_path: &Path) -> PathBuf {
        config_path.with_file_name("undo_state.toml")
    }

    pub fn load_or_default(path: &Path) -> Result<Self, ConfigError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path).map_err(ConfigError::Io)?;
        toml::from_str(&raw).map_err(ConfigError::Parse)
    }

    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(ConfigError::Io)?;
        }
        let text = toml::to_string_pretty(self).map_err(ConfigError::Serialize)?;
        fs::write(path, text).map_err(ConfigError::Io)
    }

    /// Resolve the `AppProfile` for a window/application identifier (case-insensitive, `.exe` stripped).
    pub fn profile_for_app(&self, app_id: Option<&str>) -> AppProfile {
        let Some(raw) = app_id else {
            return AppProfile::General;
        };
        let norm = raw
            .trim()
            .to_ascii_lowercase()
            .trim_end_matches(".exe")
            .to_string();
        if norm.is_empty() {
            return AppProfile::General;
        }
        if self.disabled_apps.iter().any(|a| matches_app(&norm, a)) {
            return AppProfile::Disabled;
        }
        if self.manual_only_apps.iter().any(|a| matches_app(&norm, a)) {
            return AppProfile::ManualOnly;
        }
        if self.chat_browser_apps.iter().any(|a| matches_app(&norm, a)) {
            return AppProfile::ChatBrowser;
        }
        AppProfile::General
    }

    pub fn ignore_set(&self) -> HashSet<String> {
        self.ignore_words
            .iter()
            .map(|w| w.trim().to_lowercase())
            .filter(|w| !w.is_empty())
            .collect()
    }
}

fn matches_app(norm_app: &str, pattern: &str) -> bool {
    let p = pattern.trim().to_ascii_lowercase();
    let p = p.trim_end_matches(".exe");
    if p.is_empty() {
        return false;
    }
    if let Some(prefix) = p.strip_suffix('*') {
        return norm_app.starts_with(prefix);
    }
    // Exact match or final reverse-DNS component (`org.keepassxc.keepassxc` matches `keepassxc`,
    // whereas `mongodb-compass` does NOT match `pass`!).
    norm_app == p || norm_app.ends_with(&format!(".{p}"))
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("config I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("config TOML parse error: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("config TOML serialize error: {0}")]
    Serialize(#[from] toml::ser::Error),
}
