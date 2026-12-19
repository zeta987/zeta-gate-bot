//! zeta-gate binary entry point.

use std::{env, process::ExitCode};

use zeta_gate::{app, error::Error};

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let command = args.next();
    let operation = match (command.as_deref().and_then(|s| s.to_str()), args.next()) {
        (None, None) if command.is_none() => "run",
        (Some(op @ ("run" | "healthcheck" | "maintain")), None) => op,
        _ => {
            eprintln!("Usage: zeta-gate [run|healthcheck|maintain]");
            return ExitCode::FAILURE;
        }
    };
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(4)
        .build()
        .map_err(Error::from)
        .and_then(|runtime| {
            runtime.block_on(async {
                match operation {
                    "healthcheck" => app::healthcheck().await,
                    "maintain" => app::maintain().await,
                    _ => app::run().await,
                }
            })
        });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("zeta-gate: {error}");
            ExitCode::FAILURE
        }
    }
}
