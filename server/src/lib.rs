pub mod auth;
pub mod cache;
pub mod config;
pub mod error;
pub mod models;
pub mod objects;
pub mod paste;
pub mod paths;
pub mod storage;
pub mod transfer;

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, FromRequest, Request};
use axum::http::{HeaderValue, Method, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::de::DeserializeOwned;
use tower_http::cors::{AllowHeaders, AllowOrigin, CorsLayer};

use crate::cache::{ObjectCache, Redis};
use crate::config::Config;
use crate::error::{ApiError, ApiResult};
use crate::storage::Storage;

pub struct App {
    pub config: Config,
    pub storage: Storage,
    pub redis: Arc<Redis>,
    pub cache: ObjectCache,
}

pub type AppState = Arc<App>;

impl App {
    pub fn new(config: Config) -> redis::RedisResult<AppState> {
        let redis = Arc::new(Redis::new(&config.redis_url)?);
        let cache = ObjectCache::Redis { redis: redis.clone(), ttl: config.object_list_ttl };
        let storage = Storage::new(&config.storage_root);
        Ok(Arc::new(App { config, storage, redis, cache }))
    }
}

pub fn router(state: AppState) -> Router {
    let mut router = Router::new()
        .route("/auth/check", get(auth::check))
        .route("/auth/login", post(auth::login))
        .route("/bucket/get", post(objects::list_buckets))
        .route("/object/get", post(objects::list))
        .route("/object/create", post(objects::create_folder))
        .route("/object/delete", post(objects::delete))
        .route("/object/paste/conflicts", post(paste::check_handler))
        .route("/object/paste", post(paste::paste_handler))
        .route("/object/upload", post(transfer::upload))
        .route("/object/download", post(transfer::download))
        .fallback(|| async { ApiError::NotFound })
        // Uploads stream their body; JSON bodies (long paste lists) are not capped either.
        .layer(DefaultBodyLimit::disable());
    if let Some(cors) = cors_layer(&state.config.cors_allowed_origins) {
        router = router.layer(cors);
    }
    router.with_state(state)
}

/// Only dev needs CORS (client on :3000, API on :8080). In prod nginx serves both on one origin.
fn cors_layer(origins: &[String]) -> Option<CorsLayer> {
    let origins: Vec<HeaderValue> = origins.iter().filter_map(|o| HeaderValue::from_str(o).ok()).collect();
    if origins.is_empty() {
        return None;
    }
    let layer = CorsLayer::new()
        .allow_origin(AllowOrigin::list(origins))
        .allow_methods([Method::GET, Method::POST, Method::PUT, Method::DELETE, Method::OPTIONS])
        .allow_headers(AllowHeaders::mirror_request())
        .expose_headers([header::CONTENT_DISPOSITION])
        .allow_credentials(true)
        .max_age(std::time::Duration::from_secs(1800));
    Some(layer)
}

/// `axum::Json` whose rejections are problem details like every other error.
pub struct JsonBody<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for JsonBody<T> {
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(value)) => Ok(JsonBody(value)),
            Err(rejection) => {
                tracing::debug!("rejected JSON body: {}", rejection.body_text());
                Err(ApiError::Rejected(rejection.status()))
            }
        }
    }
}

/// Runs blocking filesystem work off the async workers.
pub async fn blocking<T, F>(f: F) -> ApiResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> ApiResult<T> + Send + 'static,
{
    tokio::task::spawn_blocking(f).await?
}
