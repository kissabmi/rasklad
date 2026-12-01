use clap::{Parser, Subcommand};
#[cfg(not(target_os = "macos"))]
use rasklad_core::RuVariant;
use rasklad_core::{
    classify_with_variant, encode_text_as_strokes_with_variant, Decision, Layout, RaskladConfig,
};
use rasklad_ipc::{AgentStatus, ControlRequest, ControlResponse};
#[cfg(target_os = "linux")]
use serde::Serialize;
use std::collections::HashSet;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

#[cfg(target_os = "linux")]
const GNOME_EXT_METADATA: &str =
    include_str!("../../../extensions/gnome-shell/rasklad@kissabmi.github.io/metadata.json");
#[cfg(target_os = "linux")]
const GNOME_EXT_JS: &str =
    include_str!("../../../extensions/gnome-shell/rasklad@kissabmi.github.io/extension.js");

#[derive(Parser)]
#[command(
    name = "rasklad",
    version,
    about = "Lightweight cross-platform RU <-> EN automatic keyboard layout switcher"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run the per-user background agent (default tray + IPC + auto-switch)
    Agent {
        /// Disable system tray icon
        #[arg(long)]
        no_tray: bool,
        /// Override Linux helper socket path
        #[arg(long)]
        helper_socket: Option<String>,
    },
    /// Run the privileged Linux evdev/uinput helper (intended for systemd service)
    #[cfg(target_os = "linux")]
    Helper {
        /// Override helper Unix socket path (default: /run/rasklad/helper.sock)
        #[arg(long)]
        socket: Option<PathBuf>,
    },
    /// Show running agent status
    Status {
        /// Output JSON
        #[arg(long)]
        json: bool,
        /// Stream updates every 500ms
        #[arg(long)]
        watch: bool,
    },
    /// Stream privacy-safe JSON status for Waybar custom module (never outputs typed text)
    #[cfg(target_os = "linux")]
    Waybar,
    /// Diagnose environment, permissions, compositor support, layouts, and test detector
    Doctor {
        /// Test how the core detector classifies a sample word (auto-detects EN/RU script)
        #[arg(long)]
        test: Option<String>,
    },
    /// Pause automatic layout switching
    Pause,
    /// Resume automatic layout switching
    Resume,
    /// Toggle paused state
    Toggle,
    /// Reload config.toml in the running agent
    Reload,
    /// Cleanly stop the running agent
    Stop,
    /// Ignore a word from auto-conversion (session by default, or --forever in config.toml)
    Ignore {
        word: String,
        #[arg(long)]
        forever: bool,
    },
    /// Convert currently selected text between EN and RU layouts
    ConvertSelection,
    /// Install optional bundled GNOME Shell 45-51 extension for full GNOME Wayland support
    #[cfg(target_os = "linux")]
    InstallGnomeExt,
}

#[cfg(target_os = "linux")]
#[derive(Serialize)]
struct WaybarPayload {
    text: String,
    tooltip: String,
    class: String,
    alt: String,
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("rasklad: {msg}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), String> {
    match cli.command {
        Commands::Agent {
            no_tray,
            helper_socket,
        } => {
            #[cfg(target_os = "linux")]
            {
                rasklad_linux::agent::run_agent(rasklad_linux::agent::AgentOptions {
                    no_tray,
                    helper_socket,
                })
            }
            #[cfg(target_os = "windows")]
            {
                let _ = helper_socket;
                rasklad_windows::agent::run_agent(rasklad_windows::agent::WinAgentOptions {
                    no_tray,
                })
            }
            #[cfg(target_os = "macos")]
            {
                let _ = helper_socket;
                rasklad_macos::agent::run_agent(rasklad_macos::agent::MacAgentOptions { no_tray })
            }
            #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
            {
                let _ = (no_tray, helper_socket);
                Err("unsupported operating system".into())
            }
        }
        #[cfg(target_os = "linux")]
        Commands::Helper { socket } => {
            rasklad_linux::helper::run_helper(socket.as_deref()).map_err(|e| e.to_string())
        }
        Commands::Status { json, watch } => cmd_status(json, watch),
        #[cfg(target_os = "linux")]
        Commands::Waybar => cmd_waybar(),
        Commands::Doctor { test } => cmd_doctor(test),
        Commands::Pause => send_simple(ControlRequest::SetPaused { paused: true }),
        Commands::Resume => send_simple(ControlRequest::SetPaused { paused: false }),
        Commands::Toggle => send_simple(ControlRequest::TogglePaused),
        Commands::Reload => send_simple(ControlRequest::ReloadConfig),
        Commands::Stop => send_simple(ControlRequest::Shutdown),
        Commands::Ignore { word, forever } => {
            if forever {
                let path = RaskladConfig::default_path();
                let mut cfg = RaskladConfig::load_or_default(&path).map_err(|e| e.to_string())?;
                let lower = word.trim().to_lowercase();
                if !lower.is_empty()
                    && !cfg
                        .ignore_words
                        .iter()
                        .any(|w| w.eq_ignore_ascii_case(&lower))
                {
                    cfg.ignore_words.push(lower);
                    cfg.save(&path).map_err(|e| e.to_string())?;
                }
            }
            let _ = send_control(&ControlRequest::IgnoreWord { word, forever });
            println!("ok");
            Ok(())
        }
        Commands::ConvertSelection => {
            #[cfg(target_os = "linux")]
            {
                let converted = rasklad_linux::selection::convert_primary_selection_to_clipboard()?;
                println!(
                    "converted ({} chars copied to clipboard)",
                    converted.chars().count()
                );
                Ok(())
            }
            #[cfg(target_os = "windows")]
            {
                if let Ok(resp) = send_control(&ControlRequest::ConvertSelection) {
                    match resp {
                        ControlResponse::Ok { message } => {
                            println!("{message}");
                            return Ok(());
                        }
                        ControlResponse::Error { message } => return Err(message),
                        ControlResponse::Status(_) => return Ok(()),
                    }
                }
                let converted = rasklad_windows::selection::convert_selected_text()?;
                println!("converted ({} chars)", converted.chars().count());
                Ok(())
            }
            #[cfg(target_os = "macos")]
            {
                match send_control(&ControlRequest::ConvertSelection) {
                    Ok(ControlResponse::Ok { message }) => {
                        println!("{message}");
                        Ok(())
                    }
                    Ok(ControlResponse::Error { message }) => Err(message),
                    Ok(ControlResponse::Status(_)) => Ok(()),
                    Err(e) => Err(format!(
                        "convert-selection on macOS runs through the running agent ({e})"
                    )),
                }
            }
            #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
            {
                Err("unsupported operating system".into())
            }
        }
        #[cfg(target_os = "linux")]
        Commands::InstallGnomeExt => install_gnome_extension(),
    }
}

fn send_control(req: &ControlRequest) -> Result<ControlResponse, String> {
    #[cfg(target_os = "linux")]
    {
        rasklad_linux::agent::send_control_request(req)
    }
    #[cfg(target_os = "windows")]
    {
        rasklad_windows::control::send_control_request(req)
    }
    #[cfg(target_os = "macos")]
    {
        rasklad_macos::control::send_control_request(req)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = req;
        Err("unsupported operating system".into())
    }
}

fn send_simple(req: ControlRequest) -> Result<(), String> {
    match send_control(&req)? {
        ControlResponse::Ok { message } => {
            println!("{message}");
            Ok(())
        }
        ControlResponse::Status(s) => {
            println!("{}", serde_json::to_string_pretty(&s).unwrap());
            Ok(())
        }
        ControlResponse::Error { message } => Err(message),
    }
}

fn cmd_status(json: bool, watch: bool) -> Result<(), String> {
    loop {
        match send_control(&ControlRequest::GetStatus) {
            Ok(ControlResponse::Status(s)) => {
                if json {
                    println!("{}", serde_json::to_string(&s).map_err(|e| e.to_string())?);
                } else {
                    print_human_status(&s);
                }
            }
            Ok(ControlResponse::Error { message }) => return Err(message),
            Ok(ControlResponse::Ok { message }) => println!("{message}"),
            Err(e) => {
                if !watch {
                    return Err(e);
                }
                if json {
                    println!(r#"{{"running":false}}"#);
                } else {
                    println!("rasklad: not running");
                }
            }
        }
        if !watch {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn print_human_status(s: &AgentStatus) {
    let state = if s.paused { "paused" } else { "active" };
    println!(
        "rasklad: {state} | layout: {} | backend: {} ({}) | profile: {:?} | field: {:?} | corrections: {}",
        s.layout.code(),
        s.backend,
        s.input_mode,
        s.profile,
        s.field_state,
        s.total_corrections
    );
    if let Some(ref reason) = s.degraded_reason {
        println!("note: {reason}");
    }
}

#[cfg(target_os = "linux")]
fn cmd_waybar() -> Result<(), String> {
    // Privacy invariant: NEVER emit converted words in default Waybar JSON!
    let mut last_line = String::new();
    loop {
        let payload = match send_control(&ControlRequest::GetStatus) {
            Ok(ControlResponse::Status(s)) => {
                if s.paused {
                    WaybarPayload {
                        text: format!("{} ⏸", s.layout.code()),
                        tooltip: format!(
                            "rasklad · {} · paused (corrections: {})",
                            s.backend, s.total_corrections
                        ),
                        class: "paused".into(),
                        alt: "paused".into(),
                    }
                } else if s.degraded_reason.is_some() || s.input_mode == "disconnected-from-helper"
                {
                    let reason = s
                        .degraded_reason
                        .as_deref()
                        .unwrap_or("helper disconnected");
                    WaybarPayload {
                        text: format!("{} !", s.layout.code()),
                        tooltip: format!(
                            "rasklad · {} ({}) · degraded: {reason}",
                            s.backend, s.input_mode
                        ),
                        class: "degraded".into(),
                        alt: "degraded".into(),
                    }
                } else {
                    let cls = match s.layout {
                        Layout::En => "active-en",
                        Layout::Ru => "active-ru",
                    };
                    WaybarPayload {
                        text: s.layout.code().into(),
                        tooltip: format!(
                            "rasklad · {} ({}) · active · corrections: {}",
                            s.backend, s.input_mode, s.total_corrections
                        ),
                        class: cls.into(),
                        alt: cls.into(),
                    }
                }
            }
            _ => WaybarPayload {
                text: "OFF".into(),
                tooltip: "rasklad agent is not running".into(),
                class: "stopped".into(),
                alt: "stopped".into(),
            },
        };
        let line = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
        if line != last_line {
            println!("{line}");
            last_line = line;
        }
        std::thread::sleep(Duration::from_millis(350));
    }
}

fn cmd_doctor(test_word: Option<String>) -> Result<(), String> {
    if let Some(word) = test_word {
        let cfg =
            RaskladConfig::load_or_default(&RaskladConfig::default_path()).unwrap_or_default();
        let layout = rasklad_core::detect_dominant_script(&word).unwrap_or(Layout::En);
        #[cfg(target_os = "macos")]
        let ru_variant = rasklad_macos::layout::preferred_ru_variant_main();
        #[cfg(not(target_os = "macos"))]
        let ru_variant = RuVariant::RussianPc;
        let strokes = encode_text_as_strokes_with_variant(&word, layout, ru_variant);
        let empty = HashSet::new();
        let decision =
            classify_with_variant(&strokes, layout, ru_variant, false, &cfg, &empty, &empty);
        println!(
            "input:   {word:?} (detected source layout: {}, ru_variant: {ru_variant:?})",
            layout.code()
        );
        match decision {
            Decision::Keep => println!("result:  Keep (unchanged)"),
            Decision::SwitchLayout {
                target_layout,
                replacement_text,
                reason,
                toggle_capslock,
                ..
            } => println!(
                "result:  Switch -> {} => {replacement_text:?} (reason={reason:?}, toggle_caps={toggle_capslock})",
                target_layout.code()
            ),
            Decision::FixCase {
                replacement_text,
                reason,
                toggle_capslock,
                ..
            } => println!(
                "result:  FixCase => {replacement_text:?} (reason={reason:?}, toggle_caps={toggle_capslock})",
            ),
        }
        return Ok(());
    }

    println!("rasklad doctor (v{})", env!("CARGO_PKG_VERSION"));
    println!("config:  {}", RaskladConfig::default_path().display());

    #[cfg(target_os = "linux")]
    {
        let sess_type = std::env::var("XDG_SESSION_TYPE").unwrap_or_else(|_| "unknown".into());
        let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_else(|_| "unknown".into());
        println!("session: {sess_type} | desktop: {desktop}");

        let mut backend = rasklad_linux::backends::detect_backend();
        let caps = backend.capabilities();
        let curr = backend.current_layout().map(|l| l.code()).unwrap_or("?");
        println!(
            "backend: {} | current_layout: {} | read={} set={} focus={} verified_live={}",
            backend.name(),
            curr,
            caps.can_read_layout,
            caps.can_set_layout,
            caps.can_watch_focus,
            caps.verified_live
        );
        if let Some(ref reason) = caps.degraded_reason {
            println!("warning: {reason}");
        }
        let diag = rasklad_linux::helper::helper_diagnostics();
        println!(
            "helper:  uinput={} helper_socket={}",
            diag.get("uinput_exists").map(String::as_str).unwrap_or("?"),
            diag.get("helper_socket_exists")
                .map(String::as_str)
                .unwrap_or("?")
        );
        if let Ok(ControlResponse::Status(s)) = send_control(&ControlRequest::GetStatus) {
            print_human_status(&s);
        } else {
            println!("agent:   not running");
        }
    }

    #[cfg(target_os = "windows")]
    {
        rasklad_windows::agent::print_windows_diagnostics();
    }

    #[cfg(target_os = "macos")]
    {
        rasklad_macos::agent::print_macos_diagnostics();
    }

    Ok(())
}

#[cfg(target_os = "linux")]
fn install_gnome_extension() -> Result<(), String> {
    let home = std::env::var("HOME").map_err(|_| "HOME is not set".to_string())?;
    let ext_dir =
        PathBuf::from(home).join(".local/share/gnome-shell/extensions/rasklad@kissabmi.github.io");
    std::fs::create_dir_all(&ext_dir).map_err(|e| e.to_string())?;
    std::fs::write(ext_dir.join("metadata.json"), GNOME_EXT_METADATA).map_err(|e| e.to_string())?;
    std::fs::write(ext_dir.join("extension.js"), GNOME_EXT_JS).map_err(|e| e.to_string())?;
    println!("Installed GNOME Shell extension into {}", ext_dir.display());
    println!("Next steps:");
    println!("  1. Log out and log back into GNOME Wayland (required for GNOME Shell to discover a new extension).");
    println!("  2. Run: gnome-extensions enable rasklad@kissabmi.github.io");
    Ok(())
}
