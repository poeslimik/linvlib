-- Track last authenticated access for the admin user list.
ALTER TABLE users ADD COLUMN last_seen_at TEXT;

-- Approximate historical access from existing activity until users return.
UPDATE users
SET last_seen_at = (
    SELECT MAX(v) FROM (
        SELECT users.created_at AS v
        UNION ALL
        SELECT MAX(r.updated_at) FROM user_volume_reads r WHERE r.user_id = users.id
        UNION ALL
        SELECT MAX(rt.updated_at) FROM user_series_ratings rt WHERE rt.user_id = users.id
        UNION ALL
        SELECT MAX(t.updated_at) FROM user_tierlist_entries t WHERE t.user_id = users.id
        UNION ALL
        SELECT MAX(c.created_at) FROM catalog_requests c WHERE c.user_id = users.id
    )
);
