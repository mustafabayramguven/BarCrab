//! BarCrab — Ultra-Lightweight, Animated, Toolkit-Free Wayland Dynamic Notch & Lockscreen.

use std::process::ExitCode;

use tracing_subscriber::EnvFilter;

use barcrab::cli::{parse_args, CliAction, HELP_TEXT};
use barcrab::{app, config, ipc, lock};

fn main() -> ExitCode {
    let action = match parse_args(std::env::args()) {
        Ok(a) => a,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(2);
        }
    };

    match action {
        CliAction::PrintHelp => {
            print!("{HELP_TEXT}");
            ExitCode::SUCCESS
        }
        CliAction::PrintVersion => {
            println!("barcrab {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        CliAction::RunLock(opts) => lock::execute(opts),
        CliAction::Control(req) => match ipc::send_request(&req) {
            Ok(reply) => {
                if !reply.is_empty() {
                    println!("{reply}");
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        CliAction::RunDaemon { config_path } => {
            init_logging();
            let path = config_path.unwrap_or_else(config::default_config_path);
            let cfg = config::load_or_create(&path);
            if let Err(err) = app::run(path, cfg) {
                tracing::error!("{err}");
                eprintln!("error: {err}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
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
