use std::collections::HashMap;

use chrono::{Duration, NaiveDate};
use sqlx::SqlitePool;

use crate::{
    error::AppResult,
    models::{
        AdminStatsCatalog, AdminStatsCountItem, AdminStatsDayCount, AdminStatsEngagement,
        AdminStatsNamedCount, AdminStatsOperations, AdminStatsOverview, AdminStatsResponse,
        AdminStatsSeriesRank, AdminStatsTrends, PUBLISH_STATUSES, SeriesCommunityStats, parse_uuid,
        publish_status_label,
    },
    services::quota,
};

use super::SERIES_DISPLAY_COVER_SQL;

const RATING_ORDER: &[(&str, &str)] = &[
    ("S", "S"),
    ("A", "A"),
    ("B", "B"),
    ("C", "C"),
    ("D", "D"),
    ("F", "F"),
];

const REQUEST_STATUSES: &[(&str, &str)] = &[
    ("pending", "대기"),
    ("approved", "승인"),
    ("rejected", "거절"),
];

const REQUEST_TYPES: &[(&str, &str)] = &[
    ("add", "추가"),
    ("edit", "수정"),
    ("other", "기타"),
    ("search_improve", "검색 개선"),
    ("delete", "삭제"),
];

const SUGGESTION_STATUSES: &[(&str, &str)] = &[
    ("pending", "대기"),
    ("imported", "가져옴"),
    ("dismissed", "숨김"),
];

const ALIAS_SOURCES: &[(&str, &str)] = &[("auto", "자동"), ("user", "사용자"), ("admin", "관리자")];

fn kst_date_sql(column: &str) -> String {
    format!("date(replace(substr({column}, 1, 19), 'T', ' '), '+9 hours')")
}

async fn count_sql(pool: &SqlitePool, sql: &str) -> AppResult<i64> {
    let row: (i64,) = sqlx::query_as(sql).fetch_one(pool).await?;
    Ok(row.0)
}

async fn grouped_counts(pool: &SqlitePool, sql: &str) -> AppResult<HashMap<String, i64>> {
    let rows = sqlx::query_as::<_, (String, i64)>(sql)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().collect())
}

fn fill_labeled_counts(
    order: &[(&str, &str)],
    counts: &HashMap<String, i64>,
    keep_unknown: bool,
) -> Vec<AdminStatsCountItem> {
    let mut items: Vec<AdminStatsCountItem> = order
        .iter()
        .map(|(key, label)| AdminStatsCountItem {
            key: (*key).to_string(),
            label: (*label).to_string(),
            count: counts.get(*key).copied().unwrap_or(0),
        })
        .collect();
    if keep_unknown {
        for (key, count) in counts {
            if !order.iter().any(|(known, _)| known == key) {
                items.push(AdminStatsCountItem {
                    key: key.clone(),
                    label: key.clone(),
                    count: *count,
                });
            }
        }
    }
    items
}

fn fill_days(start: NaiveDate, days: i64, rows: Vec<(String, i64)>) -> Vec<AdminStatsDayCount> {
    let map: HashMap<String, i64> = rows.into_iter().collect();
    (0..days)
        .map(|offset| {
            let date = start + Duration::days(offset);
            let key = date.format("%Y-%m-%d").to_string();
            AdminStatsDayCount {
                count: map.get(&key).copied().unwrap_or(0),
                date: key,
            }
        })
        .collect()
}

async fn daily_counts(
    pool: &SqlitePool,
    inner_sql: &str,
    start: &str,
    end: &str,
) -> AppResult<Vec<(String, i64)>> {
    let sql = format!(
        "SELECT day, COUNT(*) FROM ({inner_sql}) WHERE day >= ? AND day <= ? GROUP BY day ORDER BY day ASC"
    );
    let rows = sqlx::query_as::<_, (String, i64)>(&sql)
        .bind(start)
        .bind(end)
        .fetch_all(pool)
        .await?;
    Ok(rows)
}

async fn series_ranks(pool: &SqlitePool, sql: &str) -> AppResult<Vec<AdminStatsSeriesRank>> {
    let rows = sqlx::query_as::<_, (String, String, i64)>(sql)
        .fetch_all(pool)
        .await?;
    rows.into_iter()
        .map(|(id, title, count)| {
            Ok(AdminStatsSeriesRank {
                id: parse_uuid(&id)?,
                title,
                count,
            })
        })
        .collect()
}

async fn load_overview(pool: &SqlitePool) -> AppResult<AdminStatsOverview> {
    Ok(AdminStatsOverview {
        user_count: count_sql(pool, "SELECT COUNT(*) FROM users").await?,
        verified_user_count: count_sql(pool, "SELECT COUNT(*) FROM users WHERE email_verified = 1")
            .await?,
        unverified_user_count: count_sql(
            pool,
            "SELECT COUNT(*) FROM users WHERE email_verified = 0",
        )
        .await?,
        series_count: count_sql(pool, "SELECT COUNT(*) FROM series").await?,
        volume_count: count_sql(pool, "SELECT COUNT(*) FROM volumes").await?,
        read_count: count_sql(
            pool,
            "SELECT COUNT(*) FROM user_volume_reads WHERE is_read = 1",
        )
        .await?,
        rating_count: count_sql(
            pool,
            "SELECT COUNT(*) FROM user_series_ratings WHERE rating != 'None'",
        )
        .await?,
        tierlist_user_count: count_sql(
            pool,
            "SELECT COUNT(DISTINCT user_id) FROM user_tierlist_entries",
        )
        .await?,
        pending_requests: count_sql(
            pool,
            "SELECT COUNT(*) FROM catalog_requests WHERE status = 'pending'",
        )
        .await?,
        pending_suggestions: count_sql(
            pool,
            "SELECT COUNT(*) FROM new_release_suggestions WHERE status = 'pending'",
        )
        .await?,
    })
}

async fn load_catalog(pool: &SqlitePool) -> AppResult<AdminStatsCatalog> {
    let source_counts: (i64, i64) = sqlx::query_as(
        r#"
        SELECT
            COALESCE(SUM(CASE WHEN aladin_series_id NOT LIKE 'manual:%' THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN aladin_series_id LIKE 'manual:%' THEN 1 ELSE 0 END), 0)
        FROM series
        "#,
    )
    .fetch_one(pool)
    .await?;

    let status_rows = grouped_counts(
        pool,
        r#"
        SELECT COALESCE(NULLIF(TRIM(publish_status), ''), 'ongoing') AS status, COUNT(*)
        FROM series
        GROUP BY status
        "#,
    )
    .await?;
    let publish_status = PUBLISH_STATUSES
        .iter()
        .map(|status| AdminStatsCountItem {
            key: (*status).to_string(),
            label: publish_status_label(status).to_string(),
            count: status_rows.get(*status).copied().unwrap_or(0),
        })
        .collect();

    let publishers = sqlx::query_as::<_, (String, i64)>(
        r#"
        SELECT COALESCE(NULLIF(TRIM(publisher), ''), '출판사 미상') AS name, COUNT(*)
        FROM series
        GROUP BY name
        ORDER BY COUNT(*) DESC, name ASC
        LIMIT 8
        "#,
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .map(|(name, count)| AdminStatsNamedCount { name, count })
    .collect();

    let series_without_cover = count_sql(
        pool,
        &format!("SELECT COUNT(*) FROM series s WHERE {SERIES_DISPLAY_COVER_SQL} IS NULL"),
    )
    .await?;

    Ok(AdminStatsCatalog {
        yes24_series_count: source_counts.0,
        manual_series_count: source_counts.1,
        publish_status,
        publishers,
        series_without_cover,
        unreleased_volume_count: count_sql(
            pool,
            "SELECT COUNT(*) FROM volumes WHERE is_unreleased = 1",
        )
        .await?,
    })
}

async fn load_engagement(pool: &SqlitePool) -> AppResult<AdminStatsEngagement> {
    let rating_rows = grouped_counts(
        pool,
        r#"
        SELECT rating, COUNT(*)
        FROM user_series_ratings
        WHERE rating != 'None'
        GROUP BY rating
        "#,
    )
    .await?;

    Ok(AdminStatsEngagement {
        users_with_reads: count_sql(
            pool,
            "SELECT COUNT(DISTINCT user_id) FROM user_volume_reads WHERE is_read = 1",
        )
        .await?,
        users_with_ratings: count_sql(
            pool,
            "SELECT COUNT(DISTINCT user_id) FROM user_series_ratings WHERE rating != 'None'",
        )
        .await?,
        users_with_tierlist: count_sql(
            pool,
            "SELECT COUNT(DISTINCT user_id) FROM user_tierlist_entries",
        )
        .await?,
        top_read_series: series_ranks(
            pool,
            r#"
            SELECT s.id, s.title, COUNT(DISTINCT uvr.user_id) AS cnt
            FROM user_volume_reads uvr
            JOIN volumes v ON v.id = uvr.volume_id
            JOIN series s ON s.id = v.series_id
            WHERE uvr.is_read = 1
            GROUP BY s.id
            ORDER BY cnt DESC, s.title ASC
            LIMIT 10
            "#,
        )
        .await?,
        top_rated_series: series_ranks(
            pool,
            r#"
            SELECT s.id, s.title, COUNT(*) AS cnt
            FROM user_series_ratings r
            JOIN series s ON s.id = r.series_id
            WHERE r.rating != 'None'
            GROUP BY s.id
            ORDER BY cnt DESC, s.title ASC
            LIMIT 10
            "#,
        )
        .await?,
        rating_distribution: fill_labeled_counts(RATING_ORDER, &rating_rows, false),
    })
}

async fn load_operations(pool: &SqlitePool) -> AppResult<AdminStatsOperations> {
    let request_status = grouped_counts(
        pool,
        "SELECT status, COUNT(*) FROM catalog_requests GROUP BY status",
    )
    .await?;
    let request_type = grouped_counts(
        pool,
        "SELECT request_type, COUNT(*) FROM catalog_requests GROUP BY request_type",
    )
    .await?;
    let suggestion_status = grouped_counts(
        pool,
        "SELECT status, COUNT(*) FROM new_release_suggestions GROUP BY status",
    )
    .await?;
    let alias_source = grouped_counts(
        pool,
        "SELECT source, COUNT(*) FROM series_search_aliases GROUP BY source",
    )
    .await?;

    let quota_rows = super::list_recent_yes24_quota(pool, 7).await?;
    let mut yes24_quota_recent: Vec<AdminStatsDayCount> = quota_rows
        .into_iter()
        .map(|(date, count)| AdminStatsDayCount { date, count })
        .collect();
    yes24_quota_recent.reverse();

    Ok(AdminStatsOperations {
        requests_by_status: fill_labeled_counts(REQUEST_STATUSES, &request_status, true),
        requests_by_type: fill_labeled_counts(REQUEST_TYPES, &request_type, true)
            .into_iter()
            .filter(|item| item.key != "delete" || item.count > 0)
            .collect(),
        suggestions_by_status: fill_labeled_counts(SUGGESTION_STATUSES, &suggestion_status, true),
        aliases_by_source: fill_labeled_counts(ALIAS_SOURCES, &alias_source, true),
        search_bundle_count: count_sql(pool, "SELECT COUNT(*) FROM series_search_bundles").await?,
        yes24_quota_recent,
    })
}

async fn load_trends(pool: &SqlitePool, days: i64) -> AppResult<AdminStatsTrends> {
    let end = quota::seoul_today_date();
    let start = end - Duration::days(days - 1);
    let start_s = start.format("%Y-%m-%d").to_string();
    let end_s = end.format("%Y-%m-%d").to_string();

    let signups_sql = format!("SELECT {} AS day FROM users", kst_date_sql("created_at"));
    let series_sql = format!("SELECT {} AS day FROM series", kst_date_sql("created_at"));
    let reads_sql = format!(
        "SELECT {} AS day FROM user_volume_reads WHERE is_read = 1",
        kst_date_sql("updated_at")
    );
    let ratings_sql = format!(
        "SELECT {} AS day FROM user_series_ratings WHERE rating != 'None'",
        kst_date_sql("updated_at")
    );
    let requests_sql = format!(
        "SELECT {} AS day FROM catalog_requests",
        kst_date_sql("created_at")
    );

    Ok(AdminStatsTrends {
        days,
        start_date: start_s.clone(),
        end_date: end_s.clone(),
        signups: fill_days(
            start,
            days,
            daily_counts(pool, &signups_sql, &start_s, &end_s).await?,
        ),
        series_added: fill_days(
            start,
            days,
            daily_counts(pool, &series_sql, &start_s, &end_s).await?,
        ),
        reads_updated: fill_days(
            start,
            days,
            daily_counts(pool, &reads_sql, &start_s, &end_s).await?,
        ),
        ratings_updated: fill_days(
            start,
            days,
            daily_counts(pool, &ratings_sql, &start_s, &end_s).await?,
        ),
        requests_created: fill_days(
            start,
            days,
            daily_counts(pool, &requests_sql, &start_s, &end_s).await?,
        ),
    })
}

pub async fn load_series_community_stats(
    pool: &SqlitePool,
    series_id: uuid::Uuid,
) -> AppResult<SeriesCommunityStats> {
    let series_key = series_id.to_string();
    let reader_count: (i64,) = sqlx::query_as(
        r#"
        SELECT COUNT(DISTINCT uvr.user_id)
        FROM user_volume_reads uvr
        JOIN volumes v ON v.id = uvr.volume_id
        WHERE v.series_id = ? AND uvr.is_read = 1
        "#,
    )
    .bind(&series_key)
    .fetch_one(pool)
    .await?;

    let volume_count: (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM volumes WHERE series_id = ?")
            .bind(&series_key)
            .fetch_one(pool)
            .await?;

    let completed_reader_count = if volume_count.0 == 0 {
        0
    } else {
        let row: (i64,) = sqlx::query_as(
            r#"
            SELECT COUNT(*) FROM (
                SELECT uvr.user_id
                FROM user_volume_reads uvr
                JOIN volumes v ON v.id = uvr.volume_id
                WHERE v.series_id = ? AND uvr.is_read = 1
                GROUP BY uvr.user_id
                HAVING COUNT(*) = ?
            )
            "#,
        )
        .bind(&series_key)
        .bind(volume_count.0)
        .fetch_one(pool)
        .await?;
        row.0
    };

    let last_read_at: (Option<String>,) = sqlx::query_as(
        r#"
        SELECT MAX(uvr.updated_at)
        FROM user_volume_reads uvr
        JOIN volumes v ON v.id = uvr.volume_id
        WHERE v.series_id = ? AND uvr.is_read = 1
        "#,
    )
    .bind(&series_key)
    .fetch_one(pool)
    .await?;

    let rating_rows = sqlx::query_as::<_, (String, i64)>(
        r#"
        SELECT rating, COUNT(*)
        FROM user_series_ratings
        WHERE series_id = ? AND rating != 'None'
        GROUP BY rating
        "#,
    )
    .bind(&series_key)
    .fetch_all(pool)
    .await?;
    let rating_map: HashMap<String, i64> = rating_rows.into_iter().collect();
    let rating_distribution = fill_labeled_counts(RATING_ORDER, &rating_map, false);
    let rating_count = rating_distribution.iter().map(|item| item.count).sum();

    Ok(SeriesCommunityStats {
        reader_count: reader_count.0,
        completed_reader_count,
        last_read_at: last_read_at.0.filter(|s| !s.trim().is_empty()),
        rating_count,
        rating_distribution,
    })
}

pub async fn load_admin_stats(pool: &SqlitePool) -> AppResult<AdminStatsResponse> {
    Ok(AdminStatsResponse {
        generated_at_kst: quota::seoul_now_display(),
        overview: load_overview(pool).await?,
        catalog: load_catalog(pool).await?,
        engagement: load_engagement(pool).await?,
        operations: load_operations(pool).await?,
        trends_7d: load_trends(pool, 7).await?,
        trends_30d: load_trends(pool, 30).await?,
    })
}
