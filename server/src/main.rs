mod auth;
mod config;
mod domain;
mod error;
mod images;
mod mail;
mod notifications;
mod routes;
mod schedule;
mod scoring;
mod state;
mod telemetry;
mod util;
mod worker;

use std::net::SocketAddr;
use std::time::Duration;

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use crate::config::Config;
use crate::state::AppState;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let config = Config::from_env()?;
    let db_options: PgConnectOptions = config.database_url.parse()?;
    let traces = telemetry::init(&db_options);

    let db = PgPoolOptions::new()
        .max_connections(10)
        .acquire_timeout(Duration::from_secs(10))
        .connect_with(db_options)
        .await?;
    sqlx::migrate!("./migrations").run(&db).await?;

    let port = config.port;
    tracing::info!(
        app_url = %config.app_url,
        mail_driver = ?config.mail_driver,
        "starting TimeGuessr"
    );
    let state = AppState::new(db, config);
    worker::spawn(state.clone());

    let app = routes::router(state);
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, "listening");
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    if let Some(traces) = traces {
        if let Err(error) = traces.shutdown() {
            tracing::warn!(%error, "last spans were not exported");
        }
    }
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
