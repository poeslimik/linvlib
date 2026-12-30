use std::env;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use crate::error::AppError;

/// One entry from `TRUSTED_PROXIES`. Forwarding headers are honored only when
/// the socket peer falls inside one of these networks.
#[derive(Clone)]
pub struct TrustedCidr {
    addr: IpAddr,
    prefix: u8,
}

impl std::fmt::Debug for TrustedCidr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}

impl TrustedCidr {
    pub(crate) fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => ipv4_in_cidr(net, self.prefix, ip),
            (IpAddr::V4(net), IpAddr::V6(ip)) => ip
                .to_ipv4_mapped()
                .is_some_and(|mapped| ipv4_in_cidr(net, self.prefix, mapped)),
            (IpAddr::V6(net), IpAddr::V6(ip)) => ipv6_in_cidr(net, self.prefix, ip),
            (IpAddr::V6(net), IpAddr::V4(ip)) => {
                ipv6_in_cidr(net, self.prefix, ip.to_ipv6_mapped())
            }
        }
    }
}

/// Collapse IPv4-mapped IPv6 into IPv4 so rate-limit keys do not split.
pub(crate) fn canonicalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        other => other,
    }
}

fn ipv4_in_cidr(net: Ipv4Addr, prefix: u8, ip: Ipv4Addr) -> bool {
    let mask = ipv4_mask(prefix);
    (u32::from(net) & mask) == (u32::from(ip) & mask)
}

fn ipv6_in_cidr(net: Ipv6Addr, prefix: u8, ip: Ipv6Addr) -> bool {
    let mask = ipv6_mask(prefix);
    (u128::from(net) & mask) == (u128::from(ip) & mask)
}

fn ipv4_mask(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix))
    }
}

fn ipv6_mask(prefix: u8) -> u128 {
    if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - u32::from(prefix))
    }
}

pub(crate) fn parse_trusted_proxies(raw: &str) -> Result<Vec<TrustedCidr>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    raw.split(',').map(parse_trusted_cidr).collect()
}

fn parse_trusted_cidr(raw: &str) -> Result<TrustedCidr, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("empty entry".into());
    }
    let (addr_str, prefix) = if let Some((addr, prefix)) = raw.split_once('/') {
        let prefix: u8 = prefix
            .parse()
            .map_err(|_| format!("invalid prefix in '{raw}'"))?;
        (addr.trim(), prefix)
    } else {
        let addr: IpAddr = raw
            .parse()
            .map_err(|_| format!("invalid IP or CIDR '{raw}'"))?;
        let prefix = if addr.is_ipv4() { 32 } else { 128 };
        return Ok(TrustedCidr { addr, prefix });
    };
    if addr_str.is_empty() {
        return Err(format!("invalid IP or CIDR '{raw}'"));
    }
    let addr: IpAddr = addr_str
        .parse()
        .map_err(|_| format!("invalid IP or CIDR '{raw}'"))?;
    let max = if addr.is_ipv4() { 32 } else { 128 };
    if prefix > max {
        return Err(format!("prefix /{prefix} is out of range for '{raw}'"));
    }
    Ok(TrustedCidr { addr, prefix })
}

#[derive(Clone, Debug)]
pub struct Config {
    pub database_url: String,
    pub jwt_secret: String,
    pub jwt_expiry_hours: i64,
    /// Yes24 Open API key (`X-Api-Key`).
    pub yes24_api_key: String,
    pub bind_addr: String,
    /// Soft-coded title/series rules (default: `config/title_rules.toml`).
    pub title_rules_path: String,
    /// Bootstrap admin email. Promoted only after the address is verified.
    pub admin_email: String,
    /// Public base URL for verification links (e.g. https://linvlib.example.com).
    pub app_base_url: String,
    /// Directory for SQLite snapshots (relative to process CWD unless absolute).
    pub backup_dir: String,
    /// How many days of backup files to keep.
    pub backup_retain_days: i64,
    /// Discord Incoming Webhook URL for daily status reports (optional).
    pub discord_status_webhook_url: Option<String>,
    /// Explicit opt-in (`EMAIL_DEV_MODE=true` or `1`). Defaults to false.
    /// Empty `SMTP_HOST` does not enable it. Tokens are returned only when
    /// this is true and `bind_addr` is loopback; see `exposes_auth_tokens`.
    pub email_dev_mode: bool,
    pub smtp_host: Option<String>,
    pub smtp_port: u16,
    pub smtp_username: Option<String>,
    pub smtp_password: Option<String>,
    pub smtp_from: Option<String>,
    /// Socket peers allowed to supply `X-Real-IP` / `X-Forwarded-For`.
    /// Empty means those headers are ignored.
    pub trusted_proxies: Vec<TrustedCidr>,
}

impl Config {
    pub fn from_env() -> Result<Self, AppError> {
        dotenvy::dotenv().ok();

        let smtp_host = env::var("SMTP_HOST").ok().filter(|s| !s.trim().is_empty());
        // Fail closed. An unset flag must not turn on just because SMTP_HOST is empty.
        let email_dev_mode_raw = env::var("EMAIL_DEV_MODE").ok();
        let email_dev_mode = email_dev_mode_enabled(email_dev_mode_raw.as_deref());

        Ok(Self {
            database_url: env::var("DATABASE_URL")
                .unwrap_or_else(|_| "sqlite:linvlib.db".to_string()),
            jwt_secret: require_jwt_secret(
                env::var("JWT_SECRET")
                    .map_err(|_| AppError::Internal("JWT_SECRET is not set".into()))?,
            )?,
            jwt_expiry_hours: env::var("JWT_EXPIRY_HOURS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(168),
            yes24_api_key: env::var("YES24_API_KEY")
                .map_err(|_| AppError::Internal("YES24_API_KEY is not set".into()))?
                .trim()
                .to_string(),
            bind_addr: env::var("BIND_ADDR").unwrap_or_else(|_| "0.0.0.0:3000".to_string()),
            title_rules_path: env::var("TITLE_RULES_PATH")
                .unwrap_or_else(|_| "config/title_rules.toml".to_string()),
            admin_email: env::var("ADMIN_EMAIL")
                .unwrap_or_default()
                .trim()
                .to_lowercase(),
            app_base_url: env::var("APP_BASE_URL")
                .unwrap_or_else(|_| "http://localhost:3000".to_string())
                .trim_end_matches('/')
                .to_string(),
            backup_dir: env::var("BACKUP_DIR").unwrap_or_else(|_| "backups".to_string()),
            backup_retain_days: env::var("BACKUP_RETAIN_DAYS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(14),
            discord_status_webhook_url: parse_discord_webhook(
                env::var("DISCORD_STATUS_WEBHOOK_URL")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
            )?,
            email_dev_mode,
            smtp_host,
            smtp_port: env::var("SMTP_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(587),
            smtp_username: env::var("SMTP_USERNAME").ok().filter(|s| !s.is_empty()),
            smtp_password: env::var("SMTP_PASSWORD").ok().filter(|s| !s.is_empty()),
            smtp_from: env::var("SMTP_FROM").ok().filter(|s| !s.is_empty()),
            trusted_proxies: parse_trusted_proxies(
                &env::var("TRUSTED_PROXIES").unwrap_or_default(),
            )
            .map_err(|err| AppError::Internal(format!("TRUSTED_PROXIES is invalid: {err}")))?,
        })
    }

    pub fn is_admin_email(&self, email: &str) -> bool {
        !self.admin_email.is_empty() && email.trim().eq_ignore_ascii_case(&self.admin_email)
    }

    /// Verification and reset tokens may appear in JSON only as a local
    /// mailbox substitute: the operator set `EMAIL_DEV_MODE` and the process
    /// is bound to loopback. Any other deployment keeps them out of the body.
    pub fn exposes_auth_tokens(&self) -> bool {
        self.email_dev_mode && bind_addr_is_loopback(&self.bind_addr)
    }

    /// `Some(token)` only when `exposes_auth_tokens` is set.
    pub fn dev_auth_token(&self, token: String) -> Option<String> {
        if self.exposes_auth_tokens() {
            Some(token)
        } else {
            None
        }
    }
}

/// `None` is false. Only the explicit values `1` and `true` enable the flag.
fn email_dev_mode_enabled(raw: Option<&str>) -> bool {
    match raw {
        Some(value) => value == "1" || value.eq_ignore_ascii_case("true"),
        None => false,
    }
}

fn bind_addr_is_loopback(bind_addr: &str) -> bool {
    let addr = bind_addr.trim();
    if addr.is_empty() {
        return false;
    }
    if let Ok(sock) = addr.parse::<SocketAddr>() {
        return sock.ip().is_loopback();
    }
    let host = bind_host(addr);
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn bind_host(addr: &str) -> &str {
    if let Some(rest) = addr.strip_prefix('[') {
        if let Some((host, _)) = rest.split_once(']') {
            return host;
        }
    }
    match addr.rsplit_once(':') {
        Some((host, port))
            if !host.is_empty() && !host.contains(':') && port.parse::<u16>().is_ok() =>
        {
            host
        }
        _ => addr,
    }
}

fn require_jwt_secret(raw: String) -> Result<String, AppError> {
    let secret = raw.trim().to_string();
    if secret.len() < 32 {
        return Err(AppError::Internal(
            "JWT_SECRET must be at least 32 bytes".into(),
        ));
    }
    let lower = secret.to_ascii_lowercase();
    if lower.contains("change-me") || lower.contains("changeme") || lower == "secret" {
        return Err(AppError::Internal(
            "JWT_SECRET is a placeholder; set a long random string".into(),
        ));
    }
    Ok(secret)
}

fn parse_discord_webhook(raw: Option<String>) -> Result<Option<String>, AppError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let url = reqwest::Url::parse(&raw).map_err(|_| {
        AppError::Internal(
            "DISCORD_STATUS_WEBHOOK_URL must be an https://discord.com/api/webhooks/… URL".into(),
        )
    })?;
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let host_ok = matches!(
        host.as_str(),
        "discord.com" | "discordapp.com" | "canary.discord.com" | "ptb.discord.com"
    );
    if url.scheme() != "https" || !host_ok || !url.path().starts_with("/api/webhooks/") {
        return Err(AppError::Internal(
            "DISCORD_STATUS_WEBHOOK_URL must be an https://discord.com/api/webhooks/… URL".into(),
        ));
    }
    Ok(Some(raw))
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use super::*;

    #[test]
    fn email_dev_mode_defaults_closed() {
        assert!(!email_dev_mode_enabled(None));
        assert!(!email_dev_mode_enabled(Some("")));
        assert!(!email_dev_mode_enabled(Some("false")));
        assert!(!email_dev_mode_enabled(Some("yes")));
        assert!(email_dev_mode_enabled(Some("true")));
        assert!(email_dev_mode_enabled(Some("TRUE")));
        assert!(email_dev_mode_enabled(Some("1")));
    }

    fn token_config(email_dev_mode: bool, bind_addr: &str) -> Config {
        Config {
            database_url: "sqlite::memory:".into(),
            jwt_secret: "test".into(),
            jwt_expiry_hours: 1,
            yes24_api_key: "test".into(),
            bind_addr: bind_addr.into(),
            title_rules_path: "config/title_rules.toml".into(),
            admin_email: String::new(),
            app_base_url: "http://localhost:3000".into(),
            backup_dir: "backups".into(),
            backup_retain_days: 1,
            discord_status_webhook_url: None,
            email_dev_mode,
            smtp_host: None,
            smtp_port: 587,
            smtp_username: None,
            smtp_password: None,
            smtp_from: None,
            trusted_proxies: Vec::new(),
        }
    }

    #[test]
    fn auth_tokens_require_explicit_flag_and_loopback_bind() {
        assert!(token_config(true, "127.0.0.1:3000").exposes_auth_tokens());
        assert!(token_config(true, "127.0.0.1:0").exposes_auth_tokens());
        assert!(token_config(true, "[::1]:3000").exposes_auth_tokens());
        assert!(token_config(true, "localhost:3000").exposes_auth_tokens());
        assert!(token_config(true, "LOCALHOST:3000").exposes_auth_tokens());

        assert!(!token_config(true, "0.0.0.0:3000").exposes_auth_tokens());
        assert!(!token_config(true, "[::]:3000").exposes_auth_tokens());
        assert!(!token_config(true, "192.168.1.10:3000").exposes_auth_tokens());
        assert!(!token_config(false, "127.0.0.1:3000").exposes_auth_tokens());
        assert!(!token_config(false, "0.0.0.0:3000").exposes_auth_tokens());
        assert!(!token_config(true, "").exposes_auth_tokens());
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn empty_trusted_proxies() {
        assert!(parse_trusted_proxies("").unwrap().is_empty());
        assert!(parse_trusted_proxies("  ").unwrap().is_empty());
    }

    #[test]
    fn cidr_matches_network_and_mapped_ipv4() {
        let nets = parse_trusted_proxies("10.0.0.0/8, 127.0.0.1, ::1/128").unwrap();
        assert!(nets[0].contains(ip("10.1.2.3")));
        assert!(!nets[0].contains(ip("11.0.0.1")));
        assert!(nets[1].contains(ip("127.0.0.1")));
        assert!(nets[1].contains(ip("::ffff:127.0.0.1")));
        assert!(!nets[1].contains(ip("127.0.0.2")));
        assert!(nets[2].contains(ip("::1")));
        assert!(!nets[2].contains(ip("::2")));
    }

    #[test]
    fn rejects_bad_cidr() {
        assert!(parse_trusted_proxies("10.0.0.0/99").is_err());
        assert!(parse_trusted_proxies("nope").is_err());
        assert!(parse_trusted_proxies("10.0.0.1, nope").is_err());
    }

    #[test]
    fn rejects_short_and_placeholder_secrets() {
        assert!(require_jwt_secret("short".into()).is_err());
        assert!(require_jwt_secret("change-me-to-a-long-random-string".into()).is_err());
        assert!(require_jwt_secret("0123456789abcdef0123456789abcdef".into()).is_ok());
    }
}
