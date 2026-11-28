use axum::serve::ListenerExt;
use tracing_subscriber::EnvFilter;
use yong_drive_server::config::Config;
use yong_drive_server::{App, router};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();

    let config = match Config::from_env() {
        Ok(config) => config,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    if config.auth_password.is_empty() {
        tracing::warn!("AUTH_PASSWORD is empty, so every login will fail");
    }
    let address = format!("{}:{}", config.host, config.port);
    let app = App::new(config).unwrap_or_else(|e| panic!("invalid REDIS_URL: {e}"));
    let listener = tokio::net::TcpListener::bind(&address)
        .await
        .unwrap_or_else(|e| panic!("cannot listen on {address}: {e}"))
        .tap_io(|tcp| {
            let _ = tcp.set_nodelay(true);
        });
    tracing::info!("listening on {address}");
    axum::serve(listener, router(app)).await.expect("server error");
}
