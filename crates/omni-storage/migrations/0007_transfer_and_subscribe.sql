-- OmniPilot Phase 5：媒体服务器、监控目录、转移记录与订阅调度。
-- 全部表名为 snake_case 复数、时间戳为 Unix 秒、外键启用 ON DELETE 规则。
-- 订阅以部分唯一索引阻止同一用户对同一媒体（含季号）的并发重复活跃订阅。

CREATE TABLE media_servers (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL COLLATE NOCASE UNIQUE,
    kind TEXT NOT NULL CHECK (kind IN ('emby', 'jellyfin', 'plex')),
    base_url TEXT NOT NULL,
    api_key TEXT,
    is_active INTEGER NOT NULL DEFAULT 1 CHECK (is_active IN (0, 1)),
    timeout_secs INTEGER NOT NULL DEFAULT 15 CHECK (timeout_secs BETWEEN 1 AND 120),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE watch_directories (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL COLLATE NOCASE UNIQUE,
    source_dir TEXT NOT NULL,
    target_dir TEXT NOT NULL,
    transfer_mode TEXT NOT NULL DEFAULT 'hardlink'
        CHECK (transfer_mode IN ('hardlink', 'symlink', 'copy', 'move')),
    media_type TEXT CHECK (media_type IS NULL OR media_type IN ('movie', 'tv')),
    rename_template TEXT,
    overwrite_mode TEXT NOT NULL DEFAULT 'skip'
        CHECK (overwrite_mode IN ('skip', 'overwrite_larger', 'overwrite')),
    scrape_nfo INTEGER NOT NULL DEFAULT 1 CHECK (scrape_nfo IN (0, 1)),
    download_artwork INTEGER NOT NULL DEFAULT 0 CHECK (download_artwork IN (0, 1)),
    auto_refresh_media_servers INTEGER NOT NULL DEFAULT 1
        CHECK (auto_refresh_media_servers IN (0, 1)),
    is_active INTEGER NOT NULL DEFAULT 1 CHECK (is_active IN (0, 1)),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE transfer_records (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER REFERENCES users(id) ON DELETE SET NULL,
    watch_directory_id INTEGER REFERENCES watch_directories(id) ON DELETE SET NULL,
    source_path TEXT NOT NULL,
    target_path TEXT NOT NULL,
    transfer_mode TEXT NOT NULL
        CHECK (transfer_mode IN ('hardlink', 'symlink', 'copy', 'move')),
    status TEXT NOT NULL
        CHECK (status IN ('pending', 'completed', 'skipped', 'failed', 'rolled_back')),
    media_type TEXT,
    media_source TEXT,
    media_id TEXT,
    title TEXT,
    year INTEGER,
    season INTEGER,
    episode INTEGER,
    file_size INTEGER NOT NULL DEFAULT 0,
    nfo_written INTEGER NOT NULL DEFAULT 0 CHECK (nfo_written IN (0, 1)),
    artwork_written INTEGER NOT NULL DEFAULT 0 CHECK (artwork_written IN (0, 1)),
    error_message TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX ix_transfer_records_created_at ON transfer_records (created_at DESC);
CREATE INDEX ix_transfer_records_status ON transfer_records (status);
CREATE INDEX ix_transfer_records_source_path ON transfer_records (source_path);
CREATE INDEX ix_transfer_records_user_created ON transfer_records (user_id, created_at DESC);

CREATE TABLE subscriptions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    media_type TEXT NOT NULL CHECK (media_type IN ('movie', 'tv')),
    media_source TEXT NOT NULL CHECK (media_source IN ('tmdb', 'douban')),
    media_id TEXT NOT NULL,
    year INTEGER,
    season INTEGER,
    total_episodes INTEGER,
    downloaded_episodes_json TEXT NOT NULL DEFAULT '[]',
    quality_filter TEXT,
    resolution_filter TEXT,
    site_ids_json TEXT NOT NULL DEFAULT '[]',
    downloader_id INTEGER REFERENCES downloaders(id) ON DELETE SET NULL,
    save_path TEXT,
    status TEXT NOT NULL DEFAULT 'active'
        CHECK (status IN ('active', 'paused', 'completed')),
    check_interval_secs INTEGER NOT NULL DEFAULT 3600
        CHECK (check_interval_secs BETWEEN 300 AND 604800),
    last_checked_at INTEGER,
    next_check_at INTEGER NOT NULL,
    last_error TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE UNIQUE INDEX ux_subscriptions_active
    ON subscriptions (user_id, media_source, media_id, COALESCE(season, -1))
    WHERE status <> 'completed';
CREATE INDEX ix_subscriptions_due ON subscriptions (status, next_check_at);
CREATE INDEX ix_subscriptions_user ON subscriptions (user_id, id);
