//! zeta-gate binary entry point.

use std::{env, process::ExitCode};

use zeta_gate::{app, error::Error};

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1);
    let command = args.next();
    let healthcheck = match (command.as_deref(), args.next()) {
        (None, None) => false,
        (Some(command), None) if command == "run" => false,
        (Some(command), None) if command == "healthcheck" => true,
        _ => {
            eprintln!("Usage: zeta-gate [run|healthcheck]");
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
                if healthcheck {
                    app::healthcheck().await
                } else {
                    app::run().await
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
