use anyhow::Result;
use axum::http::HeaderMap;
use chrono::{Duration, Utc};
use hmac::{Hmac, Mac};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::env;

type HmacSha256 = Hmac<Sha256>;

pub const AUTH_COOKIE_NAME: &str = "rfb_auth";
pub const SHARE_COOKIE_PREFIX: &str = "rfb_share_";

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Claims {
    pub sub: String, // user_id
    pub exp: usize,
    pub jti: String,
}

pub fn create_jwt(user_id: &str, secret: &str) -> Result<String> {
    create_jwt_with_expiry(user_id, secret, 24)
}

/// Create a JWT with a custom expiry in hours (used by device auth for long-lived desktop tokens)
pub fn create_jwt_with_expiry(user_id: &str, secret: &str, hours: i64) -> Result<String> {
    let expiration = Utc::now()
        .checked_add_signed(Duration::hours(hours))
        .expect("valid timestamp")
        .timestamp();

    let claims = Claims {
        sub: user_id.to_owned(),
        exp: expiration as usize,
        jti: uuid::Uuid::new_v4().to_string(),
    };

    let token = encode(
        &Header::default(),
        &claims,
        &EncodingKey::from_secret(secret.as_ref()),
    )?;

    Ok(token)
}

pub fn validate_jwt(token: &str, secret: &str) -> Result<Claims> {
    let (decoding_key, validation) = if let Ok(public_key) = env::var("JWT_PUBLIC_KEY") {
        let mut val = Validation::new(Algorithm::RS256);
        val.validate_aud = false; // Allow any audience for generic OIDC compatibility
        (DecodingKey::from_rsa_pem(public_key.as_bytes())?, val)
    } else {
        (
            DecodingKey::from_secret(secret.as_ref()),
            Validation::default(),
        )
    };

    let token_data = decode::<Claims>(token, &decoding_key, &validation)?;

    Ok(token_data.claims)
}

/// Domain-separated HMAC-SHA256 signature helper returning lowercase hex.
pub fn sign_hmac(secret: &str, domain: &str, payload: &str) -> String {
    let key = format!("{}:{}", domain, secret);
    let mut mac =
        HmacSha256::new_from_slice(key.as_bytes()).expect("HMAC accepts keys of any size");
    mac.update(payload.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

/// Constant-time HMAC-SHA256 verification helper.
pub fn verify_hmac(secret: &str, domain: &str, payload: &str, sig_hex: &str) -> bool {
    let Ok(sig_bytes) = hex::decode(sig_hex) else {
        return false;
    };
    let key = format!("{}:{}", domain, secret);
    let Ok(mut mac) = HmacSha256::new_from_slice(key.as_bytes()) else {
        return false;
    };
    mac.update(payload.as_bytes());
    mac.verify_slice(&sig_bytes).is_ok()
}

fn password_fingerprint(password_hash: &str) -> String {
    let digest = Sha256::digest(password_hash.as_bytes());
    hex::encode(&digest[..8])
}

/// Create a short-lived signed capability token after `/share/:token/verify` succeeds.
/// Bound to `share_id` and password hash fingerprint so password changes invalidate tokens.
pub fn create_share_access_token(
    share_id: &str,
    password_hash: &str,
    secret: &str,
    ttl_secs: i64,
) -> String {
    let exp = Utc::now().timestamp() + ttl_secs;
    let fp = password_fingerprint(password_hash);
    let payload = format!("{}:{}:{}", share_id, fp, exp);
    let sig = sign_hmac(secret, "share-access", &payload);
    format!("{}.{}", exp, sig)
}

/// Verify a share access token created by `create_share_access_token`.
pub fn verify_share_access_token(
    token: &str,
    share_id: &str,
    password_hash: &str,
    secret: &str,
) -> bool {
    let Some((exp_str, sig)) = token.split_once('.') else {
        return false;
    };
    let Ok(exp) = exp_str.parse::<i64>() else {
        return false;
    };
    if Utc::now().timestamp() > exp {
        return false;
    }
    let fp = password_fingerprint(password_hash);
    let payload = format!("{}:{}:{}", share_id, fp, exp);
    verify_hmac(secret, "share-access", &payload, sig)
}

/// Build an HMAC-signed avatar URL path valid for 24 hours so browsers/desktop clients
/// can load `<img>` safely without allowing arbitrary user avatar enumeration.
pub fn build_signed_avatar_url(user_id: &str, cache_tag: Option<&str>, secret: &str) -> String {
    let exp = Utc::now().timestamp() + 86400;
    let payload = format!("{}:{}", user_id, exp);
    let sig = sign_hmac(secret, "avatar-access", &payload);
    match cache_tag {
        Some(tag) if !tag.is_empty() => {
            format!("/users/avatar/{}?t={}&exp={}&sig={}", user_id, tag, exp, sig)
        }
        _ => format!("/users/avatar/{}?exp={}&sig={}", user_id, exp, sig),
    }
}

/// Verify HMAC signature on `/users/avatar/:user_id?exp=...&sig=...`.
pub fn verify_avatar_signature(user_id: &str, exp: i64, sig: &str, secret: &str) -> bool {
    if Utc::now().timestamp() > exp {
        return false;
    }
    let payload = format!("{}:{}", user_id, exp);
    verify_hmac(secret, "avatar-access", &payload, sig)
}

/// Extract a named cookie value from the HTTP `Cookie` header.
pub fn extract_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let cookie_header = headers.get(axum::http::header::COOKIE)?.to_str().ok()?;
    for part in cookie_header.split(';') {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=')
            && k.trim() == name
        {
            return Some(v.trim().to_string());
        }
    }
    None
}

/// Extract a Bearer token from `Authorization`, optional query param, or fallback cookie.
pub fn extract_bearer_or_cookie(
    headers: &HeaderMap,
    query_token: Option<&str>,
    cookie_name: &str,
) -> Option<String> {
    if let Some(bearer) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
    {
        return Some(bearer.trim().to_string());
    }
    if let Some(q) = query_token
        && !q.is_empty()
    {
        return Some(q.to_string());
    }
    extract_cookie(headers, cookie_name)
}

/// Format an `HttpOnly; SameSite=Lax; Path=/` cookie string, adding `; Secure` behind TLS proxies.
pub fn build_http_only_cookie(
    name: &str,
    value: &str,
    max_age_secs: i64,
    headers: Option<&HeaderMap>,
) -> String {
    let is_https = headers
        .and_then(|h| h.get("x-forwarded-proto"))
        .and_then(|v| v.to_str().ok())
        .is_some_and(|p| p.eq_ignore_ascii_case("https"));

    let secure_attr = if is_https { "; Secure" } else { "" };
    format!(
        "{}={}; HttpOnly; SameSite=Lax; Path=/; Max-Age={}{}",
        name, value, max_age_secs, secure_attr
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_jwt_cycle() {
        let secret = "test_secret";
        let user_id = "user_123";
        let token = create_jwt(user_id, secret).unwrap();
        let claims = validate_jwt(&token, secret).unwrap();
        assert_eq!(claims.sub, user_id);
    }
}
