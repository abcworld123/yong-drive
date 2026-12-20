use std::path::PathBuf;
use std::time::Duration;

/// Everything comes from environment variables (`run.sh` loads `.env` in dev; the Pi's deploy
/// script exports `data/.env`).
#[derive(Debug, Clone)]
pub struct Config {
    pub host: String,
    pub port: u16,
    /// BCrypt hash of the SHA-256 hex the client sends. Blank → every login fails.
    pub auth_password: String,
    pub storage_root: PathBuf,
    /// URI of the nginx `internal` location aliased to the storage root. Set, single-file
    /// downloads are answered with `X-Accel-Redirect`; unset (dev), this server sends the bytes.
    pub accel_redirect_prefix: Option<String>,
    pub redis_url: String,
    pub cors_allowed_origins: Vec<String>,
    pub cid_ttl: Duration,
    pub object_list_ttl: Duration,
}

impl Config {
    pub fn from_env() -> Result<Self, String> {
        let port = match std::env::var("PORT") {
            Ok(value) => value.trim().parse().map_err(|_| format!("PORT is not a port number: {value}"))?,
            Err(_) => 8080,
        };
        Ok(Config {
            host: env_or("HOST", "0.0.0.0"),
            port,
            auth_password: env_or("AUTH_PASSWORD", "").trim().to_owned(),
            storage_root: PathBuf::from(env_or("STORAGE_ROOT", "./storage")),
            accel_redirect_prefix: std::env::var("ACCEL_REDIRECT_PREFIX").ok().filter(|p| !p.trim().is_empty()),
            redis_url: env_or("REDIS_URL", "redis://127.0.0.1:6379"),
            cors_allowed_origins: env_or("CORS_ALLOWED_ORIGINS", "")
                .split(',')
                .map(str::trim)
                .filter(|o| !o.is_empty())
                .map(String::from)
                .collect(),
            cid_ttl: Duration::from_secs(30 * 24 * 60 * 60),
            object_list_ttl: Duration::from_secs(24 * 60 * 60),
        })
    }
}

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_owned())
}
