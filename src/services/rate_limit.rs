//! In-memory sliding-window rate limits for auth endpoints.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::extract::ConnectInfo;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use axum::http::HeaderMap;

use crate::config::{canonicalize_ip, TrustedCidr};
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

    pub fn check_register(&self, ip: &str, email: &str) -> AppResult<()> {
        self.check(
            &format!("register:ip:{ip}"),
            REGISTER_LIMIT,
            REGISTER_WINDOW,
        )?;
        let email = email.trim().to_lowercase();
        if !email.is_empty() {
            self.check(
                &format!("register:email:{email}"),
                REGISTER_LIMIT,
                REGISTER_WINDOW,
            )?;
        }
        Ok(())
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

/// Client address used for auth rate limits.
///
/// `X-Real-IP` and `X-Forwarded-For` are ignored unless the socket peer is in
/// `TRUSTED_PROXIES`. A trusted proxy must append or overwrite the client it
/// saw, so the client is the rightmost `X-Forwarded-For` hop — never an earlier
/// one, which the end user can set. With no `X-Forwarded-For`, a single valid
/// `X-Real-IP` is used (the value a proxy sets with `$remote_addr`).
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
        Ok(ClientIp(resolve_client_ip(
            peer,
            &parts.headers,
            &state.config.trusted_proxies,
        )))
    }
}

enum ForwardedHop {
    Ip(IpAddr),
    Invalid,
}

fn resolve_client_ip(peer: Option<IpAddr>, headers: &HeaderMap, trusted: &[TrustedCidr]) -> String {
    let Some(peer) = peer else {
        return "unknown".into();
    };
    let peer = canonicalize_ip(peer);
    if !trusted.iter().any(|net| net.contains(peer)) {
        return peer.to_string();
    }

    // Header present but not a proxy-appended chain: do not fall back to
    // X-Real-IP, which the client may have set alongside it.
    if headers.contains_key("x-forwarded-for") {
        if let Some(ip) = rightmost_forwarded_hop(&forwarded_hops(headers)) {
            return ip.to_string();
        }
        return peer.to_string();
    }

    if let Some(ip) = proxy_set_real_ip(headers) {
        return canonicalize_ip(ip).to_string();
    }
    peer.to_string()
}

fn forwarded_hops(headers: &HeaderMap) -> Vec<ForwardedHop> {
    let mut hops = Vec::new();
    for value in headers.get_all("x-forwarded-for") {
        let Ok(text) = value.to_str() else {
            hops.push(ForwardedHop::Invalid);
            continue;
        };
        for part in text.split(',') {
            let part = part.trim().trim_matches('"');
            if part.is_empty() {
                continue;
            }
            match part.parse::<IpAddr>() {
                Ok(ip) => hops.push(ForwardedHop::Ip(canonicalize_ip(ip))),
                Err(_) => hops.push(ForwardedHop::Invalid),
            }
        }
    }
    hops
}

/// The hop a trusted proxy appended. Anything to its left is client-controlled,
/// including a forged trusted-proxy address, so it is never consulted.
fn rightmost_forwarded_hop(hops: &[ForwardedHop]) -> Option<IpAddr> {
    match hops.last()? {
        ForwardedHop::Ip(ip) => Some(*ip),
        ForwardedHop::Invalid => None,
    }
}

fn proxy_set_real_ip(headers: &HeaderMap) -> Option<IpAddr> {
    // The last header is the one a proxy appends. An earlier value is the client's.
    let mut last = None;
    for value in headers.get_all("x-real-ip") {
        last = Some(value);
    }
    let value = last?.to_str().ok()?.trim().trim_matches('"');
    if value.is_empty() {
        return None;
    }
    value.parse().ok()
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use super::*;
    use crate::config::parse_trusted_proxies;

    fn peer(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.append(*name, value.parse().unwrap());
        }
        headers
    }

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
    fn register_email_limit_is_independent_of_ip() {
        let limiter = AuthRateLimiter::default();
        for i in 0..REGISTER_LIMIT {
            limiter
                .check_register(&format!("203.0.113.{i}"), "Victim@Example.com")
                .unwrap();
        }
        let err = limiter
            .check_register("203.0.113.99", "victim@example.com")
            .unwrap_err();
        assert!(matches!(err, AppError::RateLimited { .. }));
    }

    #[test]
    fn register_ip_limit_applies_across_emails() {
        let limiter = AuthRateLimiter::default();
        for i in 0..REGISTER_LIMIT {
            limiter
                .check_register("203.0.113.5", &format!("user{i}@example.com"))
                .unwrap();
        }
        let err = limiter
            .check_register("203.0.113.5", "other@example.com")
            .unwrap_err();
        assert!(matches!(err, AppError::RateLimited { .. }));
    }

    #[test]
    fn ignores_spoofed_forwarding_headers_from_untrusted_peer() {
        let trusted = parse_trusted_proxies("127.0.0.1/32,::1/128").unwrap();
        let headers = headers(&[
            ("x-real-ip", "1.2.3.4"),
            ("x-forwarded-for", "1.2.3.4, 5.6.7.8"),
        ]);
        let ip = resolve_client_ip(Some(peer("203.0.113.9")), &headers, &trusted);
        assert_eq!(ip, "203.0.113.9");
    }

    #[test]
    fn empty_allowlist_ignores_headers_even_from_loopback() {
        let headers = headers(&[("x-forwarded-for", "1.2.3.4"), ("x-real-ip", "8.8.8.8")]);
        let ip = resolve_client_ip(Some(peer("127.0.0.1")), &headers, &[]);
        assert_eq!(ip, "127.0.0.1");
    }

    #[test]
    fn trusted_proxy_uses_rightmost_untrusted_hop_not_real_ip() {
        let trusted = parse_trusted_proxies("127.0.0.1/32,::1/128").unwrap();
        let headers = headers(&[
            ("x-real-ip", "9.9.9.9"),
            ("x-forwarded-for", "9.9.9.9, 198.51.100.20"),
        ]);
        let ip = resolve_client_ip(Some(peer("127.0.0.1")), &headers, &trusted);
        assert_eq!(ip, "198.51.100.20");
    }

    #[test]
    fn trusted_proxy_does_not_walk_left_of_the_rightmost_hop() {
        // A client can append a trusted address. Only the last hop counts.
        let trusted = parse_trusted_proxies("127.0.0.1/32,10.0.0.0/8").unwrap();
        let headers = headers(&[("x-forwarded-for", "203.0.113.4, 10.1.2.3")]);
        let ip = resolve_client_ip(Some(peer("127.0.0.1")), &headers, &trusted);
        assert_eq!(ip, "10.1.2.3");
    }

    #[test]
    fn multiple_forwarded_for_headers_keep_append_order() {
        let trusted = parse_trusted_proxies("127.0.0.1").unwrap();
        let headers = headers(&[
            ("x-forwarded-for", "9.9.9.9"),
            ("x-forwarded-for", "198.51.100.50"),
        ]);
        let ip = resolve_client_ip(Some(peer("127.0.0.1")), &headers, &trusted);
        assert_eq!(ip, "198.51.100.50");
    }

    #[test]
    fn garbage_at_the_right_of_forwarded_for_drops_the_chain() {
        let trusted = parse_trusted_proxies("127.0.0.1").unwrap();
        let headers = headers(&[
            ("x-forwarded-for", "1.2.3.4, not-an-ip"),
            ("x-real-ip", "1.2.3.4"),
        ]);
        let ip = resolve_client_ip(Some(peer("127.0.0.1")), &headers, &trusted);
        assert_eq!(ip, "127.0.0.1");
    }

    #[test]
    fn trusted_proxy_without_forwarded_for_uses_single_real_ip() {
        let trusted = parse_trusted_proxies("::1/128").unwrap();
        let headers = headers(&[("x-real-ip", "198.51.100.8")]);
        let ip = resolve_client_ip(Some(peer("::1")), &headers, &trusted);
        assert_eq!(ip, "198.51.100.8");
    }

    #[test]
    fn real_ip_list_is_not_a_proxy_set_address() {
        let trusted = parse_trusted_proxies("127.0.0.1").unwrap();
        let headers = headers(&[("x-real-ip", "9.9.9.9, 198.51.100.8")]);
        let ip = resolve_client_ip(Some(peer("127.0.0.1")), &headers, &trusted);
        assert_eq!(ip, "127.0.0.1");
    }

    #[test]
    fn last_real_ip_header_wins_when_forwarded_for_is_absent() {
        let trusted = parse_trusted_proxies("127.0.0.1").unwrap();
        let headers = headers(&[("x-real-ip", "9.9.9.9"), ("x-real-ip", "198.51.100.8")]);
        let ip = resolve_client_ip(Some(peer("127.0.0.1")), &headers, &trusted);
        assert_eq!(ip, "198.51.100.8");
    }

    #[test]
    fn no_socket_peer_ignores_forwarding_headers() {
        let trusted = parse_trusted_proxies("0.0.0.0/0,::/0").unwrap();
        let headers = headers(&[("x-real-ip", "1.2.3.4")]);
        assert_eq!(resolve_client_ip(None, &headers, &trusted), "unknown");
    }

    #[test]
    fn ipv4_mapped_loopback_peer_is_trusted() {
        let trusted = parse_trusted_proxies("127.0.0.1/32").unwrap();
        let headers = headers(&[("x-forwarded-for", "198.51.100.7")]);
        let ip = resolve_client_ip(Some(peer("::ffff:127.0.0.1")), &headers, &trusted);
        assert_eq!(ip, "198.51.100.7");
    }

    #[test]
    fn mapped_client_address_canonicalizes_to_ipv4() {
        let trusted = parse_trusted_proxies("127.0.0.1").unwrap();
        let headers = headers(&[("x-forwarded-for", "::ffff:198.51.100.7")]);
        let ip = resolve_client_ip(Some(peer("127.0.0.1")), &headers, &trusted);
        assert_eq!(ip, "198.51.100.7");
    }
}
