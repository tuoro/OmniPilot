-- PR C：订阅番剧集数偏移、订阅巡检失败退避与可选四闭环播放智能限速。
-- 所有新增列均带兼容存量数据的默认值；播放限速默认关闭（enabled = 0）。

ALTER TABLE subscriptions ADD COLUMN episode_offset INTEGER NOT NULL DEFAULT 0;
ALTER TABLE subscriptions ADD COLUMN consecutive_failures INTEGER NOT NULL DEFAULT 0;
ALTER TABLE subscriptions ADD COLUMN next_retry_at INTEGER;

CREATE TABLE playback_throttle_config (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
    total_upload_kbps INTEGER NOT NULL DEFAULT 0 CHECK (total_upload_kbps >= 0),
    wan_safety_factor REAL NOT NULL DEFAULT 1.5 CHECK (wan_safety_factor BETWEEN 1.0 AND 3.0),
    min_upload_floor_kbps INTEGER NOT NULL DEFAULT 256 CHECK (min_upload_floor_kbps >= 0),
    lan_pause_downloading INTEGER NOT NULL DEFAULT 0 CHECK (lan_pause_downloading IN (0, 1)),
    cooldown_secs INTEGER NOT NULL DEFAULT 45 CHECK (cooldown_secs BETWEEN 5 AND 600),
    downloader_ids_json TEXT NOT NULL DEFAULT '[]',
    updated_at INTEGER NOT NULL
);

INSERT INTO playback_throttle_config (id, updated_at)
VALUES (1, CAST(strftime('%s', 'now') AS INTEGER));

CREATE TABLE playback_throttle_state (
    downloader_id INTEGER PRIMARY KEY REFERENCES downloaders(id) ON DELETE CASCADE,
    active INTEGER NOT NULL DEFAULT 0 CHECK (active IN (0, 1)),
    orig_dl_limit_bytes INTEGER,
    orig_dl_limit_enabled INTEGER,
    orig_up_limit_bytes INTEGER,
    orig_up_limit_enabled INTEGER,
    applied_up_limit_bytes INTEGER,
    paused_hashes_json TEXT NOT NULL DEFAULT '[]',
    last_verified_at INTEGER,
    last_observed_up_bps INTEGER,
    last_verification_ok INTEGER,
    last_diagnostic TEXT,
    updated_at INTEGER NOT NULL
);
