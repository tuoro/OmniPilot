-- PR C：订阅番剧集数偏移、订阅巡检失败退避与可选四闭环播放智能限速。
-- 所有新增列均带兼容存量数据的默认值；播放限速默认关闭（enabled = 0）。

ALTER TABLE subscriptions ADD COLUMN episode_offset INTEGER NOT NULL DEFAULT 0;
ALTER TABLE subscriptions ADD COLUMN consecutive_failures INTEGER NOT NULL DEFAULT 0;
ALTER TABLE subscriptions ADD COLUMN next_retry_at INTEGER;

CREATE TABLE playback_throttle_config (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
    total_upload_kib INTEGER NOT NULL DEFAULT 0 CHECK (total_upload_kib >= 0),
    wan_safety_factor REAL NOT NULL DEFAULT 1.5 CHECK (wan_safety_factor BETWEEN 1.0 AND 3.0),
    min_upload_floor_kib INTEGER NOT NULL DEFAULT 256 CHECK (min_upload_floor_kib >= 1),
    lan_download_limit_kib INTEGER NOT NULL DEFAULT 0 CHECK (lan_download_limit_kib >= 0),
    cooldown_secs INTEGER NOT NULL DEFAULT 45 CHECK (cooldown_secs BETWEEN 5 AND 600),
    downloader_ids_json TEXT NOT NULL DEFAULT '[]',
    updated_at INTEGER NOT NULL
);

INSERT INTO playback_throttle_config (id, updated_at)
VALUES (1, CAST(strftime('%s', 'now') AS INTEGER));

CREATE TABLE playback_throttle_state (
    downloader_id INTEGER PRIMARY KEY REFERENCES downloaders(id) ON DELETE CASCADE,
    baseline_up_limit_bytes INTEGER,
    baseline_up_limit_enabled INTEGER,
    target_up_limit_bytes INTEGER,
    applied_up_limit_bytes INTEGER,
    baseline_dl_limit_bytes INTEGER,
    baseline_dl_limit_enabled INTEGER,
    target_dl_limit_bytes INTEGER,
    applied_dl_limit_bytes INTEGER
);
