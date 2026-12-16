use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use reqwest::Client;
use sqlx::SqlitePool;

use crate::config::Config;
use crate::services::rate_limit::AuthRateLimiter;
use crate::services::title_rules::TitleRules;
use crate::services::yes24_limit::Yes24Limiter;

/// Prevents overlapping new-release refresh jobs (manual + scheduled).
#[derive(Default)]
pub struct RefreshGate {
    running: AtomicBool,
}

impl RefreshGate {
    pub fn try_begin(&self) -> bool {
        self.running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    pub fn end(&self) {
        self.running.store(false, Ordering::SeqCst);
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }
}

#[derive(Clone)]
pub struct AppState {
    pub pool: SqlitePool,
    pub config: Arc<Config>,
    pub http: Client,
    pub title_rules: Arc<TitleRules>,
    pub auth_rate_limiter: Arc<AuthRateLimiter>,
    pub yes24_limiter: Arc<Yes24Limiter>,
    pub refresh_gate: Arc<RefreshGate>,
}

fn http_client() -> Client {
    Client::builder()
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 3 {
                return attempt.error(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    "too many redirects",
                ));
            }
            let Some(prev) = attempt.previous().last() else {
                return attempt.stop();
            };
            let next = attempt.url();
            // Do not follow a redirect onto another host: custom headers such as
            // X-Api-Key would otherwise be sent to that host.
            if prev.host_str() == next.host_str() && next.scheme() == "https" {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build()
        .expect("http client")
}

impl AppState {
    pub fn new(pool: SqlitePool, config: Config) -> Self {
        let title_rules = TitleRules::load_or_embedded(&config.title_rules_path);
        Self {
            pool,
            config: Arc::new(config),
            http: http_client(),
            title_rules: Arc::new(title_rules),
            auth_rate_limiter: Arc::new(AuthRateLimiter::default()),
            yes24_limiter: Arc::new(Yes24Limiter::default()),
            refresh_gate: Arc::new(RefreshGate::default()),
        }
    }
}
