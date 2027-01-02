//! `kiseki-keyserver` — a member of the system key manager's Raft group
//! (ADR-007). See [`kiseki_keymanager::keyserver`] for configuration.

use kiseki_common::profile::Profile;
use kiseki_keymanager::keyserver::{run, KeyserverConfig};

fn main() -> std::process::ExitCode {
    // I-O7, before anything else: a file on this process's memory that is opened now can be read
    // later on. If this fails, the watch says so.
    if Profile::from_env().is_ok_and(|profile| profile != Profile::Dev) {
        let _ = kiseki_crypto::onlookers::shut_out();
    }
    serve()
}

#[tokio::main]
async fn serve() -> std::process::ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let config = match KeyserverConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "kiseki-keyserver: refusing to start");
            return std::process::ExitCode::FAILURE;
        }
    };
    let shutdown = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    match run(config, shutdown).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!(error = %e, "kiseki-keyserver: stopped");
            std::process::ExitCode::FAILURE
        }
    }
}
