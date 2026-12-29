-- OmniPilot Phase 4 下载器配置与下载任务表。
-- 下载器名称不区分大小写唯一；全局至多一个默认下载器由部分唯一索引约束。
-- 下载任务按 (downloader_id, info_hash) 唯一；删除下载器/用户时级联清理，
-- 站点删除时仅置空 site_id。

CREATE TABLE downloaders (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL CHECK (kind IN ('qbittorrent', 'transmission')),
    base_url TEXT NOT NULL,
    username TEXT,
    password TEXT,
    default_save_path TEXT,
    default_category TEXT,
    default_tags TEXT NOT NULL DEFAULT '[]',
    is_default INTEGER NOT NULL DEFAULT 0 CHECK (is_default IN (0, 1)),
    is_active INTEGER NOT NULL DEFAULT 1 CHECK (is_active IN (0, 1)),
    timeout_secs INTEGER NOT NULL DEFAULT 15,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE UNIQUE INDEX ux_downloaders_name_nocase ON downloaders(lower(name));
CREATE UNIQUE INDEX ux_downloaders_default ON downloaders(is_default) WHERE is_default = 1;

CREATE TABLE download_tasks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    downloader_id INTEGER NOT NULL REFERENCES downloaders(id) ON DELETE CASCADE,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    info_hash TEXT NOT NULL,
    alternate_hash TEXT,
    title TEXT NOT NULL,
    site_id INTEGER REFERENCES sites(id) ON DELETE SET NULL,
    site_name TEXT,
    media_type TEXT NOT NULL DEFAULT 'unknown' CHECK (media_type IN ('movie', 'tv', 'music', 'collection', 'unknown')),
    media_source TEXT,
    media_id TEXT,
    season INTEGER,
    episodes TEXT,
    save_path TEXT,
    category TEXT,
    tags TEXT NOT NULL DEFAULT '[]',
    size_bytes INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL DEFAULT 'queued' CHECK (status IN ('queued', 'downloading', 'paused', 'seeding', 'completed', 'failed', 'deleted')),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE UNIQUE INDEX ux_download_tasks_downloader_hash ON download_tasks(downloader_id, info_hash);
CREATE UNIQUE INDEX idx_download_tasks_alternate_hash
    ON download_tasks(downloader_id, alternate_hash)
    WHERE alternate_hash IS NOT NULL;
CREATE INDEX ix_download_tasks_user_created ON download_tasks(user_id, created_at DESC);
