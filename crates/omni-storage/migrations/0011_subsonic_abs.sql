-- OmniPilot Phase 8B：内置 OpenSubsonic（音乐）与 Audiobookshelf（有声书）Direct Play。
--
-- 1. 扩展 library_roots.kind 支持 'audiobooks'，扩展 library_items.item_type 支持
--    'Audiobook'，并为音乐/有声书补充 artist / album_artist / narrator / genre /
--    bitrate_kbps 元数据列。SQLite 无法直接修改 CHECK 约束，故重建两张表并拷贝全部
--    既有行；迁移在 `PRAGMA foreign_keys = OFF` 的连接上执行（见 database.rs），
--    因此 DROP 不会级联删除子表数据，且新表以原表名重建后子表外键自动继续生效。
-- 2. 新增 Subsonic 隔离凭据、收藏、ABS Bearer 会话与有声书进度表。时间戳统一为
--    Unix 秒（有声书进度 last_update_ms 为毫秒）。

CREATE TABLE library_roots_new (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('movies', 'tvshows', 'music', 'audiobooks')),
    path TEXT NOT NULL UNIQUE,
    strm_enabled INTEGER NOT NULL DEFAULT 0 CHECK (strm_enabled IN (0, 1)),
    strm_allowed_hosts_json TEXT NOT NULL DEFAULT '[]',
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    CHECK (kind != 'audiobooks' OR strm_enabled = 0)
);

INSERT INTO library_roots_new (
    id, name, kind, path, strm_enabled, strm_allowed_hosts_json, enabled, created_at, updated_at
)
SELECT id, name, kind, path, strm_enabled, strm_allowed_hosts_json, enabled, created_at, updated_at
FROM library_roots;

-- 保留 AUTOINCREMENT 高水位：被删除的最大 ID 不得在重建表后被复用。新表插入显式 ID 后
-- 可能已存在 `library_roots_new` 的 sequence 行（seq = 现存最大 ID），也可能因表为空而
-- 完全没有该行，因此分别 UPDATE 取 MAX 与 INSERT 补行（sqlite_sequence 无唯一约束）。
UPDATE sqlite_sequence
SET seq = MAX(seq, COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'library_roots'), 0))
WHERE name = 'library_roots_new';
INSERT INTO sqlite_sequence (name, seq)
SELECT 'library_roots_new', seq FROM sqlite_sequence
WHERE name = 'library_roots'
  AND NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'library_roots_new');

DROP TABLE library_roots;
ALTER TABLE library_roots_new RENAME TO library_roots;

CREATE TABLE library_items_new (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    root_id INTEGER NOT NULL REFERENCES library_roots(id) ON DELETE CASCADE,
    parent_id INTEGER REFERENCES library_items(id) ON DELETE CASCADE,
    item_type TEXT NOT NULL CHECK (item_type IN (
        'Movie', 'Series', 'Season', 'Episode', 'MusicAlbum', 'Audio', 'Audiobook'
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
    updated_at INTEGER NOT NULL,
    artist TEXT,
    album_artist TEXT,
    narrator TEXT,
    genre TEXT,
    bitrate_kbps INTEGER
);

INSERT INTO library_items_new (
    id, root_id, parent_id, item_type, title, sort_title, original_title, overview, year,
    premiere_date, season_number, episode_number, tmdb_id, douban_id, imdb_id, path, is_strm,
    container, file_size, file_mtime, duration_ticks, media_streams_json, chapters_json,
    markers_json, markers_locked, poster_path, backdrop_path, poster_url, backdrop_url, etag,
    created_at, updated_at, artist, album_artist, narrator, genre, bitrate_kbps
)
SELECT
    id, root_id, parent_id, item_type, title, sort_title, original_title, overview, year,
    premiere_date, season_number, episode_number, tmdb_id, douban_id, imdb_id, path, is_strm,
    container, file_size, file_mtime, duration_ticks, media_streams_json, chapters_json,
    markers_json, markers_locked, poster_path, backdrop_path, poster_url, backdrop_url, etag,
    created_at, updated_at, NULL, NULL, NULL, NULL, NULL
FROM library_items;

-- 保留 AUTOINCREMENT 高水位（见 library_roots 的同构处理）。
UPDATE sqlite_sequence
SET seq = MAX(seq, COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'library_items'), 0))
WHERE name = 'library_items_new';
INSERT INTO sqlite_sequence (name, seq)
SELECT 'library_items_new', seq FROM sqlite_sequence
WHERE name = 'library_items'
  AND NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'library_items_new');

DROP TABLE library_items;
ALTER TABLE library_items_new RENAME TO library_items;

CREATE INDEX ix_library_items_root ON library_items (root_id);
CREATE INDEX ix_library_items_parent ON library_items (parent_id);
CREATE INDEX ix_library_items_type ON library_items (item_type);
CREATE INDEX ix_library_items_path ON library_items (path);
CREATE INDEX ix_library_items_updated ON library_items (updated_at);
CREATE UNIQUE INDEX ux_library_items_root_path ON library_items (root_id, path);
CREATE INDEX ix_library_items_artist ON library_items (artist);
CREATE INDEX ix_library_items_album_artist ON library_items (album_artist);

-- 每用户隔离的 Subsonic 凭据：API Key 仅存 SHA-256 摘要；app_password 使用
-- CredentialVault 以 AAD `subsonic_credentials:app_password_enc:{user_id}` 加密，
-- 仅用于传统 Subsonic MD5+salt 认证，绝不涉及用户主登录 password。
CREATE TABLE subsonic_credentials (
    user_id INTEGER PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    api_key_hash TEXT NOT NULL UNIQUE,
    app_password_enc TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE subsonic_stars (
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    item_id INTEGER NOT NULL REFERENCES library_items(id) ON DELETE CASCADE,
    starred_at INTEGER NOT NULL,
    PRIMARY KEY (user_id, item_id)
);

CREATE INDEX ix_subsonic_stars_user ON subsonic_stars (user_id, starred_at);
CREATE INDEX IF NOT EXISTS ix_subsonic_stars_item ON subsonic_stars (item_id);

-- Audiobookshelf Bearer 会话：仅存 256-bit 令牌的 SHA-256 摘要，签发时绑定用户
-- token_version；主登录改密/登出递增 token_version 后旧会话立即失效。
CREATE TABLE abs_sessions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    token_hash TEXT NOT NULL UNIQUE,
    token_version INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE INDEX ix_abs_sessions_user ON abs_sessions (user_id);
CREATE INDEX ix_abs_sessions_expires_at ON abs_sessions (expires_at);

-- 有声书精确秒级续播进度（与 Emby 100ns ticks 播放状态彻底分离）。
CREATE TABLE audiobook_progress (
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    item_id INTEGER NOT NULL REFERENCES library_items(id) ON DELETE CASCADE,
    current_time_secs REAL NOT NULL DEFAULT 0 CHECK (current_time_secs >= 0),
    duration_secs REAL NOT NULL DEFAULT 0 CHECK (duration_secs >= 0),
    progress REAL NOT NULL DEFAULT 0 CHECK (progress >= 0 AND progress <= 1),
    is_finished INTEGER NOT NULL DEFAULT 0 CHECK (is_finished IN (0, 1)),
    last_update_ms INTEGER NOT NULL,
    PRIMARY KEY (user_id, item_id)
);

CREATE INDEX ix_audiobook_progress_user ON audiobook_progress (user_id, last_update_ms DESC);
CREATE INDEX IF NOT EXISTS ix_audiobook_progress_item ON audiobook_progress (item_id);
CREATE INDEX IF NOT EXISTS ix_user_play_states_recent ON user_play_states (user_id, last_played_at DESC);
