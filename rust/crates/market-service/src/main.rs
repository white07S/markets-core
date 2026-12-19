//! `markets-engine`: the engine as one process.
//!
//! ```text
//! markets-engine            run until SIGTERM or SIGINT
//! markets-engine migrate    bring the store's schema forward, then exit
//! markets-engine backfill-digests
//!                           record the line digests of trade reports stored without one, then exit
//! markets-engine ready      exit 0 if the running engine is ready (a health check's probe)
//! ```
//!
//! The configuration is `markets.toml` in the working directory, or the file `MARKETS_CONFIG`
//! names. Logs are JSON lines on standard error. Exit status: 0 when stopped as asked, 1 when the
//! engine failed, 2 when the configuration or the command line is refused.

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use market_service::Settings;

const USAGE: &str = "usage: markets-engine [migrate | backfill-digests | ready]\n\
    Runs the engine (landing, scheduler, batch ledger and projector) until SIGTERM or SIGINT;\n\
    `migrate` brings the store's schema forward and exits; `backfill-digests` records the line\n\
    digest of every trade report stored without one (before raw lines are dropped) and exits;\n\
    `ready` asks the running engine's\n\
    /readyz, where engine.host and engine.port say it listens, and exits 0 if it is ready.\n\
    The configuration is markets.toml, or the file MARKETS_CONFIG names.";

/// What the command line asks for.
enum Command {
    Run,
    Migrate,
    BackfillDigests,
    Ready,
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .json()
        .flatten_event(true)
        .with_current_span(false)
        .with_span_list(false)
        .with_writer(std::io::stderr)
        .init();
    std::panic::set_hook(Box::new(|panic| {
        tracing::error!(panic = %panic, "panic");
    }));

    let args: Vec<String> = env::args().skip(1).collect();
    let command = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        [] | ["run"] => Command::Run,
        ["migrate"] => Command::Migrate,
        ["backfill-digests"] => Command::BackfillDigests,
        ["ready"] => Command::Ready,
        ["--help" | "-h"] => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let path = env::var_os("MARKETS_CONFIG").map_or_else(|| PathBuf::from("markets.toml"), PathBuf::from);
    let home = env::var_os("HOME").map(PathBuf::from);
    let settings = match Settings::load(&path, home.as_deref(), |name| env::var(name).ok()) {
        Ok(settings) => settings,
        Err(error) => {
            tracing::error!(error = %error, "configuration refused");
            return ExitCode::from(2);
        }
    };
    let result = match command {
        Command::Migrate => {
            market_service::migrate(&settings).map(|()| tracing::info!("the store's schema is current"))
        }
        Command::BackfillDigests => market_service::backfill_digests(&settings).map(|done| {
            tracing::info!(
                versions = done.versions,
                written = done.written,
                left = done.left,
                "line digests backfilled"
            );
        }),
        Command::Ready => {
            return match market_service::probe_ready(&settings) {
                Ok(()) => ExitCode::SUCCESS,
                Err(why) => {
                    eprintln!("not ready: {why}");
                    ExitCode::FAILURE
                }
            };
        }
        Command::Run => market_service::run(&settings)
            .map(|()| tracing::info!("stopped"))
            .map_err(Into::into),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(error = %market_service::describe(error.as_ref()), "failed");
            ExitCode::FAILURE
        }
    }
}
