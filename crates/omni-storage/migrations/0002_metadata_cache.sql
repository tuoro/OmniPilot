-- OmniPilot Phase 2 元数据缓存表。
-- 由 MetadataCacheRepo 以 unix 秒维护过期时间与更新时间，并做有界淘汰。

CREATE TABLE IF NOT EXISTS metadata_cache (
    cache_key TEXT PRIMARY KEY,
    provider TEXT NOT NULL,
    payload TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS ix_metadata_cache_expires_at ON metadata_cache (expires_at);
