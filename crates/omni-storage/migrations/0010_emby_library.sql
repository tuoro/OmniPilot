-- OmniPilot Phase 8A：内置 Emby Direct Play 媒体库。
-- 媒体库根目录、条目（含 NFO/本地图/外挂字幕/章节/标记）、用户播放状态与
-- Emby 会话（仅存 SHA-256 token 摘要，绝不落明文）。时间戳统一为 Unix 秒。

CREATE TABLE library_roots (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('movies', 'tvshows', 'music')),
    path TEXT NOT NULL UNIQUE,
    strm_enabled INTEGER NOT NULL DEFAULT 0 CHECK (strm_enabled IN (0, 1)),
    strm_allowed_hosts_json TEXT NOT NULL DEFAULT '[]',
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE library_items (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    root_id INTEGER NOT NULL REFERENCES library_roots(id) ON DELETE CASCADE,
    parent_id INTEGER REFERENCES library_items(id) ON DELETE CASCADE,
    item_type TEXT NOT NULL CHECK (item_type IN (
        'Movie', 'Series', 'Season', 'Episode', 'MusicAlbum', 'Audio'
    )),
    title TEXT NOT NULL,
    sort_title TEXT NOT NULL DEFAULT '',
    original_title TEXT,
    overview TEXT,
    year INTEGER,
    premiere_date TEXT,
    season_number INTEGER,
    episode_number INTEGER,
    tmdb_id TEXT,
    douban_id TEXT,
    imdb_id TEXT,
    path TEXT NOT NULL,
    is_strm INTEGER NOT NULL DEFAULT 0 CHECK (is_strm IN (0, 1)),
    container TEXT,
    file_size INTEGER,
    file_mtime INTEGER,
    duration_ticks INTEGER,
    media_streams_json TEXT NOT NULL DEFAULT '[]',
    chapters_json TEXT NOT NULL DEFAULT '[]',
    markers_json TEXT NOT NULL DEFAULT '{}',
    markers_locked INTEGER NOT NULL DEFAULT 0 CHECK (markers_locked IN (0, 1)),
    poster_path TEXT,
    backdrop_path TEXT,
    poster_url TEXT,
    backdrop_url TEXT,
    etag TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX ix_library_items_root ON library_items (root_id);
CREATE INDEX ix_library_items_parent ON library_items (parent_id);
CREATE INDEX ix_library_items_type ON library_items (item_type);
CREATE INDEX ix_library_items_path ON library_items (path);
CREATE INDEX ix_library_items_updated ON library_items (updated_at);
CREATE UNIQUE INDEX ux_library_items_root_path ON library_items (root_id, path);

CREATE TABLE user_play_states (
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    item_id INTEGER NOT NULL REFERENCES library_items(id) ON DELETE CASCADE,
    position_ticks INTEGER NOT NULL DEFAULT 0 CHECK (position_ticks >= 0),
    played INTEGER NOT NULL DEFAULT 0 CHECK (played IN (0, 1)),
    play_count INTEGER NOT NULL DEFAULT 0 CHECK (play_count >= 0),
    last_played_at INTEGER,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (user_id, item_id)
);

CREATE INDEX ix_user_play_states_item ON user_play_states (item_id);

CREATE TABLE emby_sessions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    token_hash TEXT NOT NULL UNIQUE,
    token_version INTEGER NOT NULL,
    client_name TEXT,
    device_id TEXT,
    device_name TEXT,
    created_at INTEGER NOT NULL,
    last_active_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
);

CREATE INDEX ix_emby_sessions_user ON emby_sessions (user_id);
CREATE INDEX IF NOT EXISTS idx_emby_sessions_expires_at ON emby_sessions(expires_at);
