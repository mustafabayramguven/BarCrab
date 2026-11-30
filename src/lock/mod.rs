//! Native Wayland Lockscreen (`barcrab-lock` / `barcrab lock`) using `ext-session-lock-v1`,
//! real async Linux PAM authentication, and the shared Concept B shadow-cat eye engine.

pub mod background;
pub mod config;
pub mod pam;
pub mod render;
pub mod state;
pub mod wayland;

use std::path::PathBuf;
use std::process::ExitCode;

use tracing_subscriber::EnvFilter;

use crate::lock::config::load_or_create_lock_config;
use crate::lock::render::export_preview_screenshots;
use crate::lock::wayland::run_wayland_lock;

pub const LOCK_HELP_TEXT: &str = r#"barcrab-lock — Native Wayland Lockscreen with BarCrab Concept B Cat Eyes

USAGE:
  barcrab-lock [OPTIONS]
  barcrab lock [OPTIONS]

OPTIONS:
  -c, --config <PATH>            Use a custom lock.toml path
      --preview, --windowed      Run in a normal resizable Wayland window (safe testing, no lock)
      --preview-password <PASS>  Password accepted in --preview mode (default: "1234")
      --export-previews <DIR>    Render headless 2x HiDPI PNG screenshots of all eye states and exit
  -v, --version                  Print version and exit
  -h, --help                     Print this help message

KEYS:
  Enter          Authenticate via Linux PAM (or preview password in --preview mode)
  Backspace      Delete previous UTF-8 character
  Ctrl+W         Delete previous word
  Ctrl+U / Esc   Clear password input and return eyes to calm Idle gaze
"#;

/// Parsed CLI options shared by both `barcrab lock ...` and standalone `barcrab-lock ...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockCliOptions {
    pub config_path: Option<PathBuf>,
    pub preview: bool,
    pub preview_password: String,
    pub export_previews: Option<PathBuf>,
    pub print_help: bool,
    pub print_version: bool,
}

impl Default for LockCliOptions {
    fn default() -> Self {
        Self {
            config_path: None,
            preview: false,
            preview_password: "1234".into(),
            export_previews: None,
            print_help: false,
            print_version: false,
        }
    }
}

/// Parse flags following either `barcrab-lock` or `barcrab lock`.
pub fn parse_lock_flags(args: &[&str]) -> Result<LockCliOptions, String> {
    let mut opts = LockCliOptions::default();
    let mut i = 0;
    while i < args.len() {
        match args[i] {
            "-h" | "--help" | "help" => {
                opts.print_help = true;
                return Ok(opts);
            }
            "-v" | "--version" | "version" => {
                opts.print_version = true;
                return Ok(opts);
            }
            "--preview" | "--windowed" => {
                opts.preview = true;
                i += 1;
            }
            "--preview-password" => {
                let Some(&val) = args.get(i + 1) else {
                    return Err("Missing value after --preview-password".into());
                };
                opts.preview_password = val.to_string();
                i += 2;
            }
            "-c" | "--config" => {
                let Some(&val) = args.get(i + 1) else {
                    return Err("Missing path after --config".into());
                };
                opts.config_path = Some(PathBuf::from(val));
                i += 2;
            }
            "--export-previews" => {
                let Some(&val) = args.get(i + 1) else {
                    return Err("Missing directory after --export-previews".into());
                };
                opts.export_previews = Some(PathBuf::from(val));
                i += 2;
            }
            other => {
                if let Some(val) = other.strip_prefix("--preview-password=") {
                    opts.preview_password = val.to_string();
                    i += 1;
                } else if let Some(val) = other.strip_prefix("--config=") {
                    opts.config_path = Some(PathBuf::from(val));
                    i += 1;
                } else if let Some(val) = other.strip_prefix("--export-previews=") {
                    opts.export_previews = Some(PathBuf::from(val));
                    i += 1;
                } else {
                    return Err(format!(
                        "Unknown lock argument `{other}`. Run `barcrab-lock --help` for usage."
                    ));
                }
            }
        }
    }
    Ok(opts)
}

/// Execute `barcrab-lock` using pre-parsed options (called by both `barcrab lock` and `barcrab-lock`).
pub fn execute(opts: LockCliOptions) -> ExitCode {
    if opts.print_help {
        print!("{LOCK_HELP_TEXT}");
        return ExitCode::SUCCESS;
    }
    if opts.print_version {
        println!("barcrab-lock {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    init_logging();
    let cfg = load_or_create_lock_config(opts.config_path.as_deref());

    if let Some(ref dir) = opts.export_previews {
        return match export_preview_screenshots(&cfg, dir) {
            Ok(paths) => {
                for p in paths {
                    println!("{p}");
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        };
    }

    if let Err(err) = run_wayland_lock(cfg, opts.preview, opts.preview_password) {
        tracing::error!("{err}");
        eprintln!("error: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// Entrypoint for the standalone `barcrab-lock` binary.
pub fn run_standalone_cli<I, S>(args: I) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let raw: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
    let slice: Vec<&str> = raw.iter().map(String::as_str).collect();
    let rest = if slice.len() > 1 { &slice[1..] } else { &[] };
    match parse_lock_flags(rest) {
        Ok(opts) => execute(opts),
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(2)
        }
    }
}

fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .compact()
        .try_init();
}
