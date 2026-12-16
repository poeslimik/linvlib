use std::net::SocketAddr;
use std::time::Duration;

use axum::{
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::IntoResponse,
};
use reqwest::redirect::Policy;
use serde::Deserialize;

use crate::{
    auth::AuthUser,
    error::{AppError, AppResult},
    safe_url::is_public_ip,
    state::AppState,
};

const MAX_BYTES: usize = 5 * 1024 * 1024;
const MAX_REDIRECTS: usize = 3;

#[derive(Debug, Deserialize)]
pub struct ProxyQuery {
    url: String,
}

/// Same-origin image proxy so html-to-image can embed covers without CORS failures.
/// The URL is resolved first and the connection is pinned to that address so a DNS
/// name cannot rebind to a private IP between the check and the request.
pub async fn proxy_image(
    State(state): State<AppState>,
    AuthUser(user): AuthUser,
    Query(query): Query<ProxyQuery>,
) -> AppResult<impl IntoResponse> {
    state
        .auth_rate_limiter
        .check_media(&user.id.to_string())?;

    let url = reqwest::Url::parse(query.url.trim())
        .map_err(|_| AppError::BadRequest("invalid image url".into()))?;
    let bytes = fetch_public_image(url).await?;
    let content_type = sniff_image(&bytes)
        .ok_or( AppError::BadRequest("url is not an image".into()))?;

    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=3600"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );

    Ok((StatusCode::OK, headers, bytes))
}

async fn fetch_public_image(start: reqwest::Url) -> AppResult<Vec<u8>> {
    let mut url = start;
    for _ in 0..=MAX_REDIRECTS {
        let socket = resolve_public(&url).await?;
        let host = url
            .host_str()
            .ok_or( AppError::BadRequest("image url missing host".into()))?
            .to_string();
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .resolve(&host, socket)
            .timeout(Duration::from_secs(12))
            .build()
            .map_err(|err| {
                tracing::error!(error = %err, "image proxy client");
                AppError::Internal("image proxy client".into())
            })?;

        let response = client
            .get(url.clone())
            .header(header::USER_AGENT, "linvlib/0.1 (+https://linvlib.cloud)")
            .header(header::ACCEPT, "image/jpeg,image/png,image/gif,image/webp")
            .send()
            .await
            .map_err(|err| {
                tracing::warn!(error = %err, "image fetch failed");
                AppError::BadRequest("이미지를 가져오지 못했습니다".into())
            })?;

        if response.status().is_redirection() {
            let loc = response
                .headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or(AppError::BadRequest("image redirect is invalid".into()))?;
            url = url
                .join(loc)
                .map_err(|_| AppError::BadRequest("image redirect is invalid".into()))?;
            continue;
        }

        if !response.status().is_success() {
            return Err(AppError::NotFound("image not found".into()));
        }
        if let Some(len) = response.content_length() {
            if len > MAX_BYTES as u64 {
                return Err(AppError::BadRequest("image too large".into()));
            }
        }

        let mut buf = Vec::new();
        let mut response = response;
        while let Some(chunk) = response.chunk().await.map_err(|err| {
            tracing::warn!(error = %err, "image body failed");
            AppError::BadRequest("이미지를 가져오지 못했습니다".into())
        })? {
            if buf.len().saturating_add(chunk.len()) > MAX_BYTES {
                return Err(AppError::BadRequest("image too large".into()));
            }
            buf.extend_from_slice(&chunk);
        }
        return Ok(buf);
    }
    Err(AppError::BadRequest("too many image redirects".into()))
}

async fn resolve_public(url: &reqwest::Url) -> AppResult<SocketAddr> {
    if url.scheme() != "https" && url.scheme() != "http" {
        return Err(AppError::BadRequest("image url must be http(s)".into()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(AppError::BadRequest(
            "image url must not include credentials".into(),
        ));
    }
    let port = url.port_or_known_default().unwrap_or(0);
    if port != 80 && port != 443 {
        return Err(AppError::BadRequest(
            "image url port is not allowed".into(),
        ));
    }
    let host = url
        .host_str()
        .ok_or( AppError::BadRequest("image url missing host".into()))?;
    if crate::safe_url::is_blocked_hostname(host) {
        return Err(AppError::BadRequest("image host is not allowed".into()));
    }

    if let Ok(ip) = host.trim_end_matches('.').parse() {
        return if is_public_ip(ip) {
            Ok(SocketAddr::new(ip, port))
        } else {
            Err(AppError::BadRequest("image host is not allowed".into()))
        }
    }

    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| AppError::BadRequest("image host could not be resolved".into()))?
        .collect();
    if addrs.is_empty() || addrs.iter().any(|addr| !is_public_ip(addr.ip())) {
        return Err(AppError::BadRequest("image host is not allowed".into()));
    }
    Ok(addrs[0])
}

fn sniff_image(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}
