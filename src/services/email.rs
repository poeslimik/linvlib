use chrono::{Duration, Utc};
use lettre::{
    AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor,
    message::{Mailbox, MultiPart},
    transport::smtp::authentication::Credentials,
};
use rand::distr::{Alphanumeric, SampleString};

use crate::{
    error::{AppError, AppResult},
    models::{ForgotPasswordResponse, RegisterResponse, User},
    repositories::users,
    state::AppState,
};

pub const LEGAL_VERSION: &str = "2026-07-25";
const RESET_TOKEN_HOURS: i64 = 2;

pub fn new_verify_token() -> String {
    Alphanumeric.sample_string(&mut rand::rng(), 48)
}

pub fn verify_expiry_iso() -> String {
    (Utc::now() + Duration::hours(48))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

pub fn reset_expiry_iso() -> String {
    (Utc::now() + Duration::hours(RESET_TOKEN_HOURS))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

pub async fn register_user(
    state: &AppState,
    email: &str,
    password: &str,
    accept_terms: bool,
    accept_privacy: bool,
) -> AppResult<RegisterResponse> {
    if !accept_terms || !accept_privacy {
        return Err(AppError::BadRequest(
            "약관 및 개인정보 처리방침에 동의해 주세요".into(),
        ));
    }

    let email = normalize_email(email)?;
    crate::auth::validate_new_password(password)?;

    let accepted_at = Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let password_hash = crate::auth::hash_password(password)?;

    // Unverified account: refresh credentials/consent and resend verification instead of conflict.
    // Admin is granted only after the address is verified, so registering ADMIN_EMAIL
    // does not skip the inbox check.
    if let Some(existing) = users::find_by_email(&state.pool, &email).await? {
        if existing.email_verified {
            return Err(AppError::Conflict("이미 가입된 이메일입니다".into()));
        }

        let verify_token = new_verify_token();
        let expires = verify_expiry_iso();
        let user = users::refresh_unverified_registration(
            &state.pool,
            existing.id,
            &password_hash,
            false,
            false,
            Some(&verify_token),
            Some(&expires),
            Some(&accepted_at),
            Some(&accepted_at),
            Some(LEGAL_VERSION),
        )
        .await?;
        send_verification_email(state, &user, &verify_token).await?;

        return Ok(RegisterResponse {
            message: "이메일 인증이 완료되지 않은 계정입니다. 인증 메일을 다시 보냈습니다.".into(),
            access_token: None,
            token_type: "Bearer",
            verification_token: state.config.dev_auth_token(verify_token),
        });
    }

    let verify_token = new_verify_token();
    let expires = verify_expiry_iso();

    let user = users::create_user(
        &state.pool,
        &email,
        &password_hash,
        false,
        false,
        Some(&verify_token),
        Some(&expires),
        Some(&accepted_at),
        Some(&accepted_at),
        Some(LEGAL_VERSION),
    )
    .await?;

    send_verification_email(state, &user, &verify_token).await?;

    Ok(RegisterResponse {
        message: "가입되었습니다. 이메일로 보낸 인증 링크를 확인해 주세요.".into(),
        access_token: None,
        token_type: "Bearer",
        verification_token: state.config.dev_auth_token(verify_token),
    })
}

pub async fn resend_verification(state: &AppState, email: &str) -> AppResult<RegisterResponse> {
    let email = normalize_email(email)?;
    let generic = RegisterResponse {
        message: "가입 대기 중인 계정이면 인증 메일을 다시 보냈습니다.".into(),
        access_token: None,
        token_type: "Bearer",
        verification_token: None,
    };
    let Some(user) = users::find_by_email(&state.pool, &email).await? else {
        return Ok(generic);
    };
    if user.email_verified {
        return Ok(generic);
    }

    let token = new_verify_token();
    let expires = verify_expiry_iso();
    users::set_verify_token(&state.pool, user.id, &token, &expires).await?;
    send_verification_email(state, &user, &token).await?;

    Ok(RegisterResponse {
        message: generic.message,
        access_token: None,
        token_type: "Bearer",
        verification_token: state.config.dev_auth_token(token),
    })
}

pub async fn verify_email(state: &AppState, token: &str) -> AppResult<(User, String)> {
    let token = token.trim();
    if token.is_empty() {
        return Err(AppError::BadRequest("token is required".into()));
    }
    let mut user = users::verify_email_by_token(&state.pool, token)
        .await?
        .ok_or_else(|| AppError::BadRequest("유효하지 않거나 만료된 인증 링크입니다".into()))?;
    if state.config.is_admin_email(&user.email) {
        users::ensure_admin_by_email(&state.pool, &user.email).await?;
        user.is_admin = true;
    }
    if let Err(err) = users::touch_last_seen(&state.pool, user.id, true).await {
        tracing::warn!(error = %err, user_id = %user.id, "failed to update last_seen_at on verify");
    }
    let access_token = crate::auth::create_token(
        user.id,
        &state.config.jwt_secret,
        state.config.jwt_expiry_hours,
    )?;
    Ok((user, access_token))
}

/// Unknown, unverified, and verified emails share one JSON shape.
/// A usable reset token is attached only for a verified account when local
/// loopback dev mode is explicitly enabled. Otherwise the field is omitted,
/// and in that dev mode other emails get an unusable placeholder so the
/// field's presence does not reveal whether the mailbox is registered.
pub async fn request_password_reset(
    state: &AppState,
    email: &str,
) -> AppResult<ForgotPasswordResponse> {
    let Ok(email) = normalize_email(email) else {
        return Err(AppError::BadRequest("email is required".into()));
    };

    let Some(user) = users::find_by_email(&state.pool, &email).await? else {
        return Ok(forgot_password_response(state, None));
    };
    if !user.email_verified {
        // Unverified accounts should use the verification flow, not password reset.
        return Ok(forgot_password_response(state, None));
    }

    let token = new_verify_token();
    let expires = reset_expiry_iso();
    users::set_reset_token(&state.pool, user.id, &token, &expires).await?;
    send_password_reset_email(state, &user, &token).await?;

    Ok(forgot_password_response(state, Some(token)))
}

fn forgot_password_response(
    state: &AppState,
    reset_token: Option<String>,
) -> ForgotPasswordResponse {
    let reset_token = if state.config.exposes_auth_tokens() {
        Some(reset_token.unwrap_or_else(new_verify_token))
    } else {
        None
    };
    ForgotPasswordResponse {
        message: "가입된 이메일이면 비밀번호 재설정 안내를 보냈습니다. 메일함을 확인해 주세요."
            .into(),
        reset_token,
    }
}

pub async fn reset_password(
    state: &AppState,
    token: &str,
    password: &str,
) -> AppResult<(User, String)> {
    let token = token.trim();
    if token.is_empty() {
        return Err(AppError::BadRequest("token is required".into()));
    }
    crate::auth::validate_new_password(password)?;
    let password_hash = crate::auth::hash_password(password)?;
    let user = users::reset_password_by_token(&state.pool, token, &password_hash)
        .await?
        .ok_or_else(|| AppError::BadRequest("유효하지 않거나 만료된 재설정 링크입니다".into()))?;
    if let Err(err) = users::touch_last_seen(&state.pool, user.id, true).await {
        tracing::warn!(error = %err, user_id = %user.id, "failed to update last_seen_at on reset");
    }
    let access_token = crate::auth::create_token(
        user.id,
        &state.config.jwt_secret,
        state.config.jwt_expiry_hours,
    )?;
    Ok((user, access_token))
}

async fn send_verification_email(state: &AppState, user: &User, token: &str) -> AppResult<()> {
    let link = format!(
        "{}/verify?token={}",
        state.config.app_base_url,
        urlencoding_encode(token)
    );
    let vars = email_vars(&link, &state.config.app_base_url, None);
    let plain = render_template(
        include_str!("../../templates/email/verify.txt"),
        &vars,
        false,
    );
    let html = render_template(
        include_str!("../../templates/email/verify.html"),
        &vars,
        true,
    );
    send_auth_email(
        state,
        user,
        "[linvlib] 이메일 인증",
        &plain,
        &html,
        "verification",
        &link,
    )
    .await
}

async fn send_password_reset_email(state: &AppState, user: &User, token: &str) -> AppResult<()> {
    let link = format!(
        "{}/reset-password?token={}",
        state.config.app_base_url,
        urlencoding_encode(token)
    );
    let vars = email_vars(
        &link,
        &state.config.app_base_url,
        Some(RESET_TOKEN_HOURS.to_string()),
    );
    let plain = render_template(
        include_str!("../../templates/email/reset.txt"),
        &vars,
        false,
    );
    let html = render_template(
        include_str!("../../templates/email/reset.html"),
        &vars,
        true,
    );
    send_auth_email(
        state,
        user,
        "[linvlib] 비밀번호 재설정",
        &plain,
        &html,
        "password reset",
        &link,
    )
    .await
}

fn normalize_email(email: &str) -> AppResult<String> {
    let email = email.trim().to_lowercase();
    let Some((local, domain)) = email.split_once('@') else {
        return Err(AppError::BadRequest("invalid email".into()));
    };
    if local.is_empty()
        || domain.is_empty()
        || !domain.contains('.')
        || email.len() > 320
        || email
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(AppError::BadRequest("invalid email".into()));
    }
    Ok(email)
}

fn display_site_host(base_url: &str) -> &str {
    base_url
        .trim()
        .trim_end_matches('/')
        .strip_prefix("https://")
        .or(base_url.strip_prefix("http://"))
        .unwrap_or(base_url)
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn email_vars(
    link: &str,
    base_url: &str,
    reset_hours: Option<String>,
) -> Vec<(&'static str, String)> {
    let base = base_url.trim_end_matches('/');
    let mut vars = vec![
        ("LINK", link.to_string()),
        ("BASE_URL", base.to_string()),
        ("SITE_HOST", display_site_host(base_url).to_string()),
    ];
    if let Some(hours) = reset_hours {
        vars.push(("RESET_HOURS", hours));
    }
    vars
}

fn render_template(template: &str, vars: &[(&str, String)], escape_html: bool) -> String {
    let mut out = template.to_string();
    for (key, value) in vars {
        let value = if escape_html {
            html_escape(value)
        } else {
            value.clone()
        };
        out = out.replace(&format!("{{{{{key}}}}}"), &value);
    }
    out
}

async fn send_auth_email(
    state: &AppState,
    user: &User,
    subject: &str,
    plain: &str,
    html: &str,
    kind: &str,
    link: &str,
) -> AppResult<()> {
    if state.config.smtp_host.is_none() {
        tracing::warn!(
            email = %user.email,
            %link,
            kind,
            "SMTP not configured; auth link logged for the operator"
        );
        return Ok(());
    }

    let from = state
        .config
        .smtp_from
        .clone()
        .or(state.config.smtp_username.clone())
        .ok_or_else(|| {
            tracing::error!("SMTP_FROM or SMTP_USERNAME required");
            AppError::BadRequest("메일을 보내지 못했습니다. 잠시 후 다시 시도해 주세요.".into())
        })?;

    let email = Message::builder()
        .from(from.parse::<Mailbox>().map_err(|err| {
            tracing::error!(error = %err, "invalid SMTP_FROM");
            AppError::BadRequest("메일을 보내지 못했습니다. 잠시 후 다시 시도해 주세요.".into())
        })?)
        .to(user.email.parse::<Mailbox>().map_err(|err| {
            tracing::error!(error = %err, "invalid mail recipient");
            AppError::BadRequest("메일을 보내지 못했습니다. 잠시 후 다시 시도해 주세요.".into())
        })?)
        .subject(subject)
        .multipart(MultiPart::alternative_plain_html(
            plain.to_string(),
            html.to_string(),
        ))
        .map_err(|err| {
            tracing::error!(error = %err, "email build error");
            AppError::BadRequest("메일을 보내지 못했습니다. 잠시 후 다시 시도해 주세요.".into())
        })?;

    let host = state.config.smtp_host.as_deref().unwrap();
    let mut builder = AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(host)
        .map_err(|err| {
            tracing::error!(error = %err, "smtp relay");
            AppError::BadRequest("메일을 보내지 못했습니다. 잠시 후 다시 시도해 주세요.".into())
        })?
        .port(state.config.smtp_port);

    if let (Some(user), Some(pass)) = (
        state.config.smtp_username.as_deref(),
        state.config.smtp_password.as_deref(),
    ) {
        builder = builder.credentials(Credentials::new(user.to_string(), pass.to_string()));
    }

    let mailer = builder.build();
    mailer.send(email).await.map_err(|err| {
        tracing::error!(error = %err, "smtp send failed");
        AppError::BadRequest("메일을 보내지 못했습니다. 잠시 후 다시 시도해 주세요.".into())
    })?;
    Ok(())
}

fn urlencoding_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Periodically purge unverified users whose verification token has expired (48h).
pub fn spawn_unverified_user_cleanup(state: crate::state::AppState) {
    tokio::spawn(async move {
        // Run soon after boot, then every hour.
        let mut first = true;
        loop {
            if !first {
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            }
            first = false;
            match crate::repositories::users::delete_expired_unverified_users(&state.pool).await {
                Ok(0) => {}
                Ok(n) => tracing::info!(deleted = n, "purged expired unverified users"),
                Err(e) => tracing::warn!(error = %e, "failed to purge expired unverified users"),
            }
        }
    });
}
