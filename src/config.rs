use std::env;
use std::net::{IpAddr, SocketAddr};

use crate::error::AppError;

#[derive(Clone, Debug)]
pub struct Config {
    pub database_url: String,
    pub jwt_secret: String,
    pub jwt_expiry_hours: i64,
    pub aladin_ttb_key: String,
    pub bind_addr: String,
    /// Soft-coded title/series rules (default: `config/title_rules.toml`).
    pub title_rules_path: String,
    /// Bootstrap admin email (always admin + auto-verified on register).
    pub admin_email: String,
    /// Public base URL for verification links (e.g. https://linvlib.example.com).
    pub app_base_url: String,
    /// Daily Aladin API query budget (hard cap ~5000).
    pub aladin_daily_quota: i64,
    /// Soft stop threshold; leave headroom under the hard cap.
    pub aladin_soft_quota: i64,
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
            jwt_secret: env::var("JWT_SECRET")
                .map_err(|_| AppError::Internal("JWT_SECRET is not set".into()))?,
            jwt_expiry_hours: env::var("JWT_EXPIRY_HOURS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(168),
            aladin_ttb_key: env::var("ALADIN_TTB_KEY")
                .map_err(|_| AppError::Internal("ALADIN_TTB_KEY is not set".into()))?,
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
            aladin_daily_quota: env::var("ALADIN_DAILY_QUOTA")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(5000),
            aladin_soft_quota: env::var("ALADIN_SOFT_QUOTA")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(4800),
            backup_dir: env::var("BACKUP_DIR").unwrap_or_else(|_| "backups".to_string()),
            backup_retain_days: env::var("BACKUP_RETAIN_DAYS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(14),
            discord_status_webhook_url: env::var("DISCORD_STATUS_WEBHOOK_URL")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            email_dev_mode,
            smtp_host,
            smtp_port: env::var("SMTP_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(587),
            smtp_username: env::var("SMTP_USERNAME").ok().filter(|s| !s.is_empty()),
            smtp_password: env::var("SMTP_PASSWORD").ok().filter(|s| !s.is_empty()),
            smtp_from: env::var("SMTP_FROM").ok().filter(|s| !s.is_empty()),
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

#[cfg(test)]
mod tests {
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
            aladin_ttb_key: "test".into(),
            bind_addr: bind_addr.into(),
            title_rules_path: "config/title_rules.toml".into(),
            admin_email: String::new(),
            app_base_url: "http://localhost:3000".into(),
            aladin_daily_quota: 1,
            aladin_soft_quota: 1,
            backup_dir: "backups".into(),
            backup_retain_days: 1,
            discord_status_webhook_url: None,
            email_dev_mode,
            smtp_host: None,
            smtp_port: 587,
            smtp_username: None,
            smtp_password: None,
            smtp_from: None,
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
}
