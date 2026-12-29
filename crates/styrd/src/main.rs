use styr_core::paths::Paths;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_env("STYR_LOG").unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("styrd {}", styr_core::VERSION);
        return Ok(());
    }

    // Started by a running styrd: carries out one ship and ends.
    if std::env::args().nth(1).as_deref() == Some("ship-run") {
        return styrd::run_ship(std::env::args().nth(2).as_deref());
    }

    // Before any socket is bound: launchd's default of 256 is too few for many helpers.
    styrd::fd_limit::raise_nofile_limit();

    let paths = Paths::resolve();
    if styrd::run(paths, shutdown_signal()).await? == styrd::Stopped::ToRestart {
        std::process::exit(styrd::RESTART_EXIT_CODE);
    }
    Ok(())
}

async fn shutdown_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}
