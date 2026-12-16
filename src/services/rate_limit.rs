//! In-memory sliding-window rate limits for auth endpoints.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::extract::ConnectInfo;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;

use crate::error::{AppError, AppResult};
use crate::state::AppState;

const LOGIN_LIMIT: usize = 20;
const LOGIN_WINDOW: Duration = Duration::from_secs(15 * 60);

const REGISTER_LIMIT: usize = 10;
const REGISTER_WINDOW: Duration = Duration::from_secs(60 * 60);

const RESEND_LIMIT: usize = 5;
const RESEND_WINDOW: Duration = Duration::from_secs(60 * 60);

const VERIFY_LIMIT: usize = 30;
const VERIFY_WINDOW: Duration = Duration::from_secs(15 * 60);

const FORGOT_LIMIT: usize = 5;
const FORGOT_WINDOW: Duration = Duration::from_secs(60 * 60);

const RESET_LIMIT: usize = 20;
const RESET_WINDOW: Duration = Duration::from_secs(15 * 60);

const MEDIA_LIMIT: usize = 240;
const MEDIA_WINDOW: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, Default)]
pub struct AuthRateLimiter {
    inner: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl AuthRateLimiter {
    pub fn check_login(&self, ip: &str, email: &str) -> AppResult<()> {
        self.check(&format!("login:ip:{ip}"), LOGIN_LIMIT, LOGIN_WINDOW)?;
        let email = email.trim().to_lowercase();
        if !email.is_empty() {
            self.check(&format!("login:email:{email}"), LOGIN_LIMIT, LOGIN_WINDOW)?;
        }
        Ok(())
    }

    pub fn check_register(&self, ip: &str) -> AppResult<()> {
        self.check(&format!("register:ip:{ip}"), REGISTER_LIMIT, REGISTER_WINDOW)
    }

    pub fn check_resend(&self, ip: &str, email: &str) -> AppResult<()> {
        self.check(&format!("resend:ip:{ip}"), RESEND_LIMIT, RESEND_WINDOW)?;
        let email = email.trim().to_lowercase();
        if !email.is_empty() {
            self.check(&format!("resend:email:{email}"), RESEND_LIMIT, RESEND_WINDOW)?;
        }
        Ok(())
    }

    pub fn check_verify(&self, ip: &str) -> AppResult<()> {
        self.check(&format!("verify:ip:{ip}"), VERIFY_LIMIT, VERIFY_WINDOW)
    }

    pub fn check_forgot(&self, ip: &str, email: &str) -> AppResult<()> {
        self.check(&format!("forgot:ip:{ip}"), FORGOT_LIMIT, FORGOT_WINDOW)?;
        let email = email.trim().to_lowercase();
        if !email.is_empty() {
            self.check(
                &format!("forgot:email:{email}"),
                FORGOT_LIMIT,
                FORGOT_WINDOW,
            )?;
        }
        Ok(())
    }

    pub fn check_reset(&self, ip: &str) -> AppResult<()> {
        self.check(&format!("reset:ip:{ip}"), RESET_LIMIT, RESET_WINDOW)
    }

    pub fn check_media(&self, user_id: &str) -> AppResult<()> {
        self.check(&format!("media:{user_id}"), MEDIA_LIMIT, MEDIA_WINDOW)
    }

    fn check(&self, key: &str, limit: usize, window: Duration) -> AppResult<()> {
        let now = Instant::now();
        let mut map = self
            .inner
            .lock()
            .map_err(|_| AppError::Internal("rate limiter poisoned".into()))?;

        let entries = map.entry(key.to_string()).or_default();
        while entries.front().is_some_and(|t| now.duration_since(*t) >= window) {
            entries.pop_front();
        }

        if entries.len() >= limit {
            let retry_after_secs = entries
                .front()
                .map(|oldest| {
                    window
                        .saturating_sub(now.duration_since(*oldest))
                        .as_secs()
                        .max(1)
                })
                .unwrap_or(1);
            return Err(AppError::RateLimited { retry_after_secs });
        }

        entries.push_back(now);

        // Opportunistic cleanup of stale keys.
        if map.len() > 4_096 {
            map.retain(|_, q| q.back().is_some_and(|t| now.duration_since(*t) < window));
        }

        Ok(())
    }
}

/// Best-effort client IP (proxy headers, then socket peer).
pub struct ClientIp(pub String);

impl FromRequestParts<AppState> for ClientIp {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(addr)| addr.ip());
        let x_real = header_str(parts, "x-real-ip");
        let xff = header_str(parts, "x-forwarded-for");
        Ok(ClientIp(resolve_client_ip(
            peer,
            &state.config.trusted_proxies,
            x_real,
            xff,
        )))
    }
}

fn header_str<'a>(parts: &'a Parts, name: &str) -> Option<&'a str> {
    parts.headers.get(name).and_then(|value| value.to_str().ok())
}

/// Use proxy headers only when the TCP peer is a configured trusted proxy.
/// The rightmost X-Forwarded-For address is the one appended by that proxy.
pub fn resolve_client_ip(
    peer: Option<IpAddr>,
    trusted: &[IpAddr],
    x_real_ip: Option<&str>,
    x_forwarded_for: Option<&str>,
) -> String {
    let peer_trusted = peer.is_some_and(|ip| trusted.iter().any(|item| item == &ip));
    if peer_trusted {
        if let Some(ip) = last_forwarded_ip(x_forwarded_for) {
            return ip;
        }
        if let Some(ip) = x_real_ip.and_then(parse_ip) {
            return ip.to_string();
        }
    }
    peer.map(|ip| ip.to_string())
        .unwrap_or("unknown".into())
}

fn last_forwarded_ip(header: Option<&str>) -> Option<String> {
    let header = header?;
    let mut found = None;
    for part in header.split(',') {
        if let Some(ip) = parse_ip(part) {
            found = Some(ip.to_string());
        }
    }
    found
}

fn parse_ip(raw: &str) -> Option<IpAddr> {
    let raw = raw.trim().trim_matches(&['"', '[', ']']);
    raw.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_after_limit() {
        let limiter = AuthRateLimiter::default();
        for _ in 0..LOGIN_LIMIT {
            limiter.check("t:key", LOGIN_LIMIT, LOGIN_WINDOW).unwrap();
        }
        let err = limiter.check("t:key", LOGIN_LIMIT, LOGIN_WINDOW).unwrap_err();
        match err {
            AppError::RateLimited { retry_after_secs } => assert!(retry_after_secs >= 1),
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test]
    fn ignores_spoofed_forwarded_headers() {
        let trusted = [IpAddr::from(std::net::Ipv4Addr::LOCALHOST)];
        let peer = "203.0.113.9".parse().unwrap();
        let ip = resolve_client_ip(
            Some(peer),
            &trusted,
            Some("1.2.3.4"),
            Some("8.8.8.8, 9.9.9.9"),
        );
        assert_eq!(ip, "203.0.113.9");
    }

    #[test]
    fn uses_rightmost_forwarded_ip_from_loopback_proxy() {
        let trusted = [IpAddr::from(std::net::Ipv4Addr::LOCALHOST)];
        let peer = IpAddr::from(std::net::Ipv4Addr::LOCALHOST);
        let ip = resolve_client_ip(
            Some(peer),
            &trusted,
            Some("1.1.1.1"),
            Some("1.2.3.4, 198.51.100.20"),
        );
        assert_eq!(ip, "198.51.100.20");
    }
}
