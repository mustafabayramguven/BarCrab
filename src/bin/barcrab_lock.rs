//! Standalone `barcrab-lock` binary — invokes the shared BarCrab Wayland lockscreen engine.

use std::process::ExitCode;

fn main() -> ExitCode {
    barcrab::lock::run_standalone_cli(std::env::args())
}
