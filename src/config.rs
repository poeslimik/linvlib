use std::env;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::error::AppError;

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
    /// When explicitly true, register/reset responses may include tokens.
    /// Allowed only for a localhost bind and localhost APP_BASE_URL.
    pub email_dev_mode: bool,
    /// Reverse proxies whose X-Forwarded-For / X-Real-IP headers are trusted.
    pub trusted_proxies: Vec<IpAddr>,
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
        let email_dev_mode = env_flag("EMAIL_DEV_MODE").unwrap_or(false);

        let config = Self {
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
            trusted_proxies: trusted_proxies_from_env()?,
            smtp_host,
            smtp_port: env::var("SMTP_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(587),
            smtp_username: env::var("SMTP_USERNAME").ok().filter(|s| !s.is_empty()),
            smtp_password: env::var("SMTP_PASSWORD").ok().filter(|s| !s.is_empty()),
            smtp_from: env::var("SMTP_FROM").ok().filter(|s| !s.is_empty()),
        };
        config.ensure_runtime_safety()?;
        Ok(config)
    }

    pub fn ensure_runtime_safety(&self) -> Result<(), AppError> {
        if self.email_dev_mode
            && (!is_loopback_app_url(&self.app_base_url) || !is_loopback_bind(&self.bind_addr))
        {
            return Err(AppError::Internal(
                "EMAIL_DEV_MODE requires BIND_ADDR and APP_BASE_URL to be localhost. On a public server set EMAIL_DEV_MODE=false.".into(),
            ));
        }
        Ok(())
    }

    pub fn is_admin_email(&self, email: &str) -> bool {
        !self.admin_email.is_empty() && email.trim().eq_ignore_ascii_case(&self.admin_email)
    }
}

fn env_flag(name: &str) -> Option<bool> {
    env::var(name).ok().map(|value| {
        let value = value.trim();
        value == "1" || value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("yes")
    })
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

fn trusted_proxies_from_env() -> Result<Vec<IpAddr>, AppError> {
    match env::var("TRUSTED_PROXIES") {
        Err(_) => Ok(vec![
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ]),
        Ok(raw) if raw.trim().is_empty() => Ok(Vec::new()),
        Ok(raw) => {
            let list: Vec<IpAddr> = raw
                .split(',')
                .filter_map(|part| part.trim().parse().ok())
                .collect();
            if list.is_empty() {
                return Err(AppError::Internal(
                    "TRUSTED_PROXIES has no valid IP addresses".into(),
                ));
            }
            Ok(list)
        }
    }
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
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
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

fn is_loopback_app_url(raw: &str) -> bool {
    reqwest::Url::parse(raw)
        .ok()
        .and_then(|url| url.host_str().map(|host| host.to_ascii_lowercase()))
        .is_some_and(|host| host == "localhost" || host == "127.0.0.1" || host == "::1")
}

fn is_loopback_bind(bind: &str) -> bool {
    let host = if let Some(rest) = bind.trim().strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        bind.trim()
            .rsplit_once(':')
            .map(|(host, _)| host)
            .unwrap_or(bind.trim())
    };
    let host = host.trim().to_ascii_lowercase();
    host == "127.0.0.1" || host == "localhost" || host == "::1"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_short_and_placeholder_secrets() {
        assert!(require_jwt_secret("short".into()).is_err());
        assert!(require_jwt_secret("change-me-to-a-long-random-string".into()).is_err());
        assert!(require_jwt_secret("0123456789abcdef0123456789abcdef".into()).is_ok());
    }

    #[test]
    fn dev_mode_only_on_loopback() {
        assert!(is_loopback_bind("127.0.0.1:3000"));
        assert!(is_loopback_bind("[::1]:3000"));
        assert!(!is_loopback_bind("0.0.0.0:3000"));
        assert!(is_loopback_app_url("http://localhost:3000"));
        assert!(!is_loopback_app_url("https://linvlib.cloud"));
    }
}
