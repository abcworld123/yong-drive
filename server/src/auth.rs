use axum::Json;
use axum::extract::{FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};
use rand::RngExt;

use crate::error::{ApiError, ApiResult};
use crate::models::{ApiResponse, LoginRequest};
use crate::{AppState, JsonBody};

const COOKIE_CID: &str = "cid";
const CID_LENGTH: usize = 32;
const CID_ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// Proof that the request carries a `cid` cookie that Redis still knows. Handlers that take it
/// answer 401 otherwise. An unknown cid (expired, or wiped by FLUSHALL) is just anonymous.
pub struct Authed;

impl FromRequestParts<AppState> for Authed {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, Self::Rejection> {
        if is_logged_in(&parts.headers, state).await? {
            Ok(Authed)
        } else {
            Err(ApiError::Unauthorized("Authentication required".to_owned()))
        }
    }
}

async fn is_logged_in(headers: &HeaderMap, state: &AppState) -> ApiResult<bool> {
    let Some(cid) = cookie(headers, COOKIE_CID) else { return Ok(false) };
    if cid.trim().is_empty() {
        return Ok(false);
    }
    Ok(state.redis.exists(&cid).await?)
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.to_owned())
}

pub async fn check(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Json<ApiResponse>> {
    let success = is_logged_in(&headers, &state).await?;
    Ok(Json(ApiResponse { success, ..Default::default() }))
}

/// A wrong password is a 200 with `success: false`, not an error.
pub async fn login(State(state): State<AppState>, JsonBody(request): JsonBody<LoginRequest>) -> ApiResult<Response> {
    let stored = state.config.auth_password.clone();
    let valid = tokio::task::spawn_blocking(move || verify_password(&request.pw, &stored)).await?;
    if !valid {
        return Ok(Json(ApiResponse::failure()).into_response());
    }
    let cid = generate_cid();
    state.redis.set_ex(&cid, "", state.config.cid_ttl).await?;
    let cookie = format!("{COOKIE_CID}={cid}; Path=/; Max-Age={}; HttpOnly", state.config.cid_ttl.as_secs());
    Ok(([(header::SET_COOKIE, cookie)], Json(ApiResponse::success())).into_response())
}

fn verify_password(raw: &str, stored: &str) -> bool {
    if stored.is_empty() {
        return false;
    }
    match bcrypt::verify(raw, stored) {
        Ok(valid) => valid,
        Err(e) => {
            tracing::warn!("AUTH_PASSWORD is not a usable BCrypt hash: {e}");
            false
        }
    }
}

fn generate_cid() -> String {
    let mut rng = rand::rng();
    (0..CID_LENGTH).map(|_| CID_ALPHABET[rng.random_range(0..CID_ALPHABET.len())] as char).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_spring_bcrypt_hashes() {
        // Spring's BCryptPasswordEncoder writes the $2a$ prefix, which is what AUTH_PASSWORD holds.
        let hash = bcrypt::hash("test-password", 4).unwrap().replacen("$2b$", "$2a$", 1);
        assert!(verify_password("test-password", &hash));
        assert!(!verify_password("wrong", &hash));
        assert!(!verify_password("test-password", ""));
        assert!(!verify_password("test-password", "not-a-hash"));
    }

    #[test]
    fn cids_are_32_alphanumeric_characters() {
        let cid = generate_cid();
        assert_eq!(cid.len(), 32);
        assert!(cid.bytes().all(|b| b.is_ascii_alphanumeric()));
        assert_ne!(cid, generate_cid());
    }

    #[test]
    fn reads_one_cookie_out_of_many() {
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, "a=1; cid=abc; b=2".parse().unwrap());
        assert_eq!(cookie(&headers, "cid").as_deref(), Some("abc"));
        assert_eq!(cookie(&headers, "x"), None);
    }
}
