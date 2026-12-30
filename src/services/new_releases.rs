//! New-release driven catalog refresh.
//!
//! Pull Yes24 new titles for LN categories/imprints, refresh catalog matches,
//! and queue unmatched titles as admin suggestions.

use std::collections::HashMap;
use std::time::Duration;

use chrono::Utc;
use tokio::time::sleep;
use uuid::Uuid;

use crate::{
    error::{AppError, AppResult},
    models::{NewReleaseRefreshResult, RefreshStartResponse},
    repositories,
    services::catalog::{group, group::CatalogVolume, yes24},
    state::AppState,
};

const REFRESH_RUNNING_KEY: &str = "refresh_running";

/// Who started the refresh. Only the daily schedule posts a Discord status report.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshOrigin {
    Scheduled,
    Manual,
}

/// Start a background refresh. Returns immediately.
///
/// If a job is already running, `started` is false and `already_running` is true.
/// A [`RefreshOrigin::Scheduled`] run sends the Discord status report after it finishes.
pub async fn start_background(
    state: AppState,
    origin: RefreshOrigin,
) -> AppResult<RefreshStartResponse> {
    if !state.refresh_gate.try_begin() {
        return Ok(RefreshStartResponse {
            started: false,
            already_running: true,
            message: "신간 갱신이 이미 진행 중입니다.".into(),
        });
    }

    let started_at = Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let _ = repositories::set_app_meta(&state.pool, REFRESH_RUNNING_KEY, "1").await;
    let _ = repositories::set_app_meta(
        &state.pool,
        "last_refresh_note",
        &format!("running: started_at={started_at}"),
    )
    .await;

    tokio::spawn(async move {
        let result = refresh(&state).await;
        match &result {
            Ok(res) => {
                tracing::info!(
                    scanned = res.scanned_items,
                    matched = res.matched_series,
                    refreshed = res.refreshed,
                    failed = res.failed,
                    suggested = res.suggested,
                    "background new-release refresh finished"
                );
            }
            Err(err) => {
                let note = format!("refresh failed: {err}");
                let _ = repositories::set_app_meta(&state.pool, "last_refresh_note", &note).await;
                let _ = repositories::set_app_meta(
                    &state.pool,
                    "last_refresh_at",
                    &Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
                )
                .await;
                tracing::error!(error = %err, "background new-release refresh failed");
            }
        }
        let _ = repositories::set_app_meta(&state.pool, REFRESH_RUNNING_KEY, "0").await;
        state.refresh_gate.end();
        if origin == RefreshOrigin::Scheduled {
            crate::services::status_report::send_after_scheduled_refresh(&state).await;
        }
    });

    Ok(RefreshStartResponse {
        started: true,
        already_running: false,
        message: "신간 갱신을 백그라운드에서 시작했습니다. 완료까지 수 분 걸릴 수 있습니다.".into(),
    })
}

/// Prefer this for admin status: gate (same process) or persisted flag.
pub async fn is_running_persisted(state: &AppState) -> bool {
    if state.refresh_gate.is_running() {
        return true;
    }
    matches!(
        repositories::get_app_meta(&state.pool, REFRESH_RUNNING_KEY).await,
        Ok(Some(v)) if v == "1"
    )
}

/// Run a full new-release refresh (manual / scheduled).
pub async fn refresh(state: &AppState) -> AppResult<NewReleaseRefreshResult> {
    let items = yes24::fetch_new_release_items(state).await?;
    let scanned_items = items.len() as i64;

    let mut matched_jobs: HashMap<Uuid, MatchedSeries> = HashMap::new();
    let mut suggestion_items: HashMap<String, CatalogVolume> = HashMap::new();

    for item in items {
        match resolve_catalog_match(state, &item).await? {
            Some((series_id, title, catalog_key)) => {
                remember_matched(&mut matched_jobs, series_id, title, catalog_key, item);
            }
            None => {
                if state.title_rules.is_bundle_or_set(&item.title) {
                    continue;
                }
                let key = suggestion_key_for_item(&item);
                suggestion_items
                    .entry(key)
                    .and_modify(|existing| {
                        if group::prefer_same_isbn_title(&item.title, &existing.title) {
                            *existing = item.clone();
                        }
                    })
                    .or_insert(item);
            }
        }
    }

    let suggested = upsert_suggestions(state, &suggestion_items).await?;
    let matched_series = matched_jobs.len() as i64;
    let (refreshed, failed, note) =
        refresh_matched(state, matched_jobs, scanned_items, suggested).await?;

    if let Ok(n) = repositories::dismiss_suggestions_already_in_catalog(&state.pool).await {
        if n > 0 {
            tracing::info!(dismissed = n, "dismissed duplicate new-release suggestions");
        }
    }
    if let Ok(n) = dismiss_pending_bundles_and_normalized_matches(state).await {
        if n > 0 {
            tracing::info!(dismissed = n, "dismissed bundle or normalized-title suggestions");
        }
    }
    if let Ok(n) = cleanup_stored_suggestions(state).await {
        if n > 0 {
            tracing::info!(changed = n, "collapsed duplicate new-release suggestions");
        }
    }

    let _ = repositories::set_app_meta(&state.pool, "last_refresh_note", &note).await;
    let _ = repositories::set_app_meta(
        &state.pool,
        "last_refresh_at",
        &Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
    )
    .await;

    Ok(NewReleaseRefreshResult {
        scanned_items,
        matched_series,
        refreshed,
        failed,
        suggested,
    })
}

struct MatchedSeries {
    title: String,
    series_key: String,
    items: Vec<CatalogVolume>,
}

fn remember_matched(
    jobs: &mut HashMap<Uuid, MatchedSeries>,
    series_id: Uuid,
    title: String,
    series_key: String,
    item: CatalogVolume,
) {
    let job = jobs.entry(series_id).or_insert_with(|| MatchedSeries {
        title,
        series_key,
        items: Vec::new(),
    });
    let external = group::volume_external_id(&item);
    if let Some(existing) = job
        .items
        .iter_mut()
        .find(|existing| group::volume_external_id(existing) == external)
    {
        if group::prefer_same_isbn_title(&item.title, &existing.title) {
            *existing = item;
        }
    } else {
        job.items.push(item);
    }
}

/// One suggestion row per normalized series, not per goods id.
fn suggestion_key_for_item(item: &CatalogVolume) -> String {
    let title = group::normalize_series_title(&item.title);
    if !title.is_empty() {
        return format!("title:{title}");
    }
    if let Some(stored) = item
        .stored_item_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return stored.to_string();
    }
    if !item.isbn13.trim().is_empty() {
        return format!("isbn:{}", item.isbn13.trim());
    }
    format!("id:{}", item.item_id)
}

fn optional_trim(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

async fn resolve_catalog_match(
    state: &AppState,
    item: &CatalogVolume,
) -> AppResult<Option<(Uuid, String, String)>> {
    let external = group::volume_external_id(item);
    if let Some(series_id) =
        repositories::series_id_for_aladin_item_id(&state.pool, &external).await?
    {
        if let Some(series) = repositories::find_series_by_id(&state.pool, series_id).await? {
            return Ok(Some((
                series.id,
                series.title.clone(),
                series.aladin_series_id,
            )));
        }
    }

    if !item.isbn13.trim().is_empty() {
        let isbn_key = format!("isbn:{}", item.isbn13.trim());
        if isbn_key != external {
            if let Some(series_id) =
                repositories::series_id_for_aladin_item_id(&state.pool, &isbn_key).await?
            {
                if let Some(series) = repositories::find_series_by_id(&state.pool, series_id).await?
                {
                    return Ok(Some((
                        series.id,
                        series.title.clone(),
                        series.aladin_series_id,
                    )));
                }
            }
        }
    }

    let normalized = group::normalize_series_title(&item.title);
    if !normalized.is_empty() {
        if let Some(series) =
            repositories::find_series_by_normalized_title(&state.pool, &normalized).await?
        {
            return Ok(Some((
                series.id,
                series.title.clone(),
                series.aladin_series_id,
            )));
        }
    }

    Ok(None)
}

async fn upsert_suggestions(
    state: &AppState,
    suggestion_items: &HashMap<String, CatalogVolume>,
) -> AppResult<i64> {
    let mut suggested = 0i64;
    for (key, item) in suggestion_items {
        if state.title_rules.is_bundle_or_set(&item.title) {
            continue;
        }
        let external = group::volume_external_id(item);
        if repositories::series_id_for_aladin_item_id(&state.pool, &external)
            .await?
            .is_some()
        {
            continue;
        }
        let normalized = group::normalize_series_title(&item.title);
        if !normalized.is_empty()
            && repositories::find_series_by_normalized_title(&state.pool, &normalized)
                .await?
                .is_some()
        {
            continue;
        }

        let mut title = normalized.clone();
        if title.is_empty() {
            title = item.title.clone();
        }
        let series_key = (!normalized.is_empty()).then_some(format!("title:{normalized}"));

        repositories::upsert_new_release_suggestion(
            &state.pool,
            key,
            series_key.as_deref(),
            &external,
            &title,
            optional_trim(&item.author),
            optional_trim(&item.publisher),
            optional_trim(&item.cover),
            optional_trim(&item.pub_date),
        )
        .await?;
        suggested += 1;
    }
    Ok(suggested)
}

/// Hide or import every pending row of the same normalized series.
pub async fn set_suggestion_family_status(
    state: &AppState,
    id: Uuid,
    status: &str,
) -> AppResult<()> {
    let suggestion = repositories::find_new_release_suggestion(&state.pool, id)
        .await?
        .ok_or_else(|| AppError::NotFound("suggestion not found".into()))?;
    let norm = state.title_rules.normalize_series_title(&suggestion.title);
    let rows = repositories::list_suggestion_identities(&state.pool).await?;
    let mut touched = false;
    for row in rows {
        let same = row.id == id
            || (!norm.is_empty() && state.title_rules.normalize_series_title(&row.title) == norm);
        if !same || row.status == status {
            continue;
        }
        if status == "imported" && row.status == "dismissed" && row.id != id {
            continue;
        }
        if status == "dismissed" && row.status != "pending" && row.id != id {
            continue;
        }
        repositories::set_new_release_suggestion_status(&state.pool, row.id, status).await?;
        touched = true;
    }
    if !touched && suggestion.status != status {
        repositories::set_new_release_suggestion_status(&state.pool, id, status).await?;
    }
    Ok(())
}

/// One pending row per series. A hidden sibling hides the rest. Catalog matches are hidden.
pub async fn cleanup_stored_suggestions(state: &AppState) -> AppResult<u64> {
    let rows = repositories::list_suggestion_identities(&state.pool).await?;
    let mut groups: HashMap<String, Vec<repositories::SuggestionIdentity>> = HashMap::new();
    for row in rows {
        let norm = state.title_rules.normalize_series_title(&row.title);
        let key = if norm.is_empty() {
            format!("id:{}", row.id)
        } else {
            norm
        };
        groups.entry(key).or_default().push(row);
    }

    let mut changed = 0;
    for (norm, group) in groups {
        if norm.starts_with("id:") {
            continue;
        }
        let known = repositories::find_series_by_normalized_title(&state.pool, &norm)
            .await?
            .is_some();
        let bundle = group
            .iter()
            .any(|row| state.title_rules.is_bundle_or_set(&row.title));
        let settled = group
            .iter()
            .any(|row| row.status == "dismissed" || row.status == "imported");
        if known || bundle || settled {
            for row in group.iter().filter(|row| row.status == "pending") {
                repositories::set_new_release_suggestion_status(&state.pool, row.id, "dismissed")
                    .await?;
                changed += 1;
            }
            continue;
        }

        let desired_key = format!("title:{norm}");
        let mut pending: Vec<_> = group
            .into_iter()
            .filter(|row| row.status == "pending")
            .collect();
        if pending.is_empty() {
            continue;
        }
        pending.sort_by(|a, b| {
            let a_canon = a.suggestion_key == desired_key;
            let b_canon = b.suggestion_key == desired_key;
            b_canon
                .cmp(&a_canon)
                .then_with(|| b.last_seen_at.cmp(&a.last_seen_at))
        });
        let keeper = pending.remove(0);
        for row in pending {
            repositories::delete_new_release_suggestion(&state.pool, row.id).await?;
            changed += 1;
        }
        if keeper.title != norm || keeper.suggestion_key != desired_key {
            let owner =
                repositories::find_suggestion_id_by_key(&state.pool, &desired_key).await?;
            let key = if owner.is_none() || owner == Some(keeper.id) {
                desired_key.as_str()
            } else {
                keeper.suggestion_key.as_str()
            };
            repositories::update_suggestion_identity(
                &state.pool,
                keeper.id,
                key,
                &norm,
                Some(desired_key.as_str()),
            )
            .await?;
            changed += 1;
        }
    }
    Ok(changed)
}

/// Pending rows already stored under a slightly different title, and bundle products.
async fn dismiss_pending_bundles_and_normalized_matches(state: &AppState) -> AppResult<u64> {
    let pending = repositories::list_new_release_suggestions(&state.pool, Some("pending")).await?;
    let mut dismissed = 0u64;
    for item in pending {
        let normalized = state.title_rules.normalize_series_title(&item.title);
        let known = !normalized.is_empty()
            && repositories::find_series_by_normalized_title(&state.pool, &normalized)
                .await?
                .is_some();
        if !known && !state.title_rules.is_bundle_or_set(&item.title) {
            continue;
        }
        repositories::set_new_release_suggestion_status(&state.pool, item.id, "dismissed").await?;
        dismissed += 1;
    }
    Ok(dismissed)
}

async fn refresh_matched(
    state: &AppState,
    matched_jobs: HashMap<Uuid, MatchedSeries>,
    scanned_items: i64,
    suggested: i64,
) -> AppResult<(i64, i64, String)> {
    let matched_series = matched_jobs.len() as i64;
    let mut refreshed = 0i64;
    let mut failed = 0i64;

    for (idx, (series_id, job)) in matched_jobs.into_iter().enumerate() {
        if idx > 0 {
            sleep(Duration::from_millis(250)).await;
        }

        let title = job.title;
        let import_key = if job.series_key.starts_with("title:") {
            job.series_key
        } else {
            format!("title:{}", group::normalize_series_title(&title))
        };

        match yes24::import_series_with_volumes(
            state,
            Some(import_key),
            Some(title.clone()),
            job.items,
        )
        .await
        {
            Ok(_) => refreshed += 1,
            Err(err) => {
                failed += 1;
                tracing::warn!(%series_id, %title, error = %err, "new-release refresh failed");
            }
        }
    }

    let note = format!(
        "refresh complete: scanned={scanned_items} matched={matched_series} refreshed={refreshed} failed={failed} suggested={suggested}"
    );

    Ok((refreshed, failed, note))
}
