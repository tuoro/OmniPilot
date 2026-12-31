-- OmniPilot 虚拟媒体库生命周期（PR A）：零硬链 / 零改名 / 源目录只读。
--
-- 1. 重建 library_roots：kind CHECK 扩展 `mixed` 混合影视根，新增 root_dev（Unix
--    挂载设备号，PR B 掉盘熔断预留）；保留 sqlite_sequence 高水位（被删除的最大 ID
--    不得在重建后复用）。迁移在 `PRAGMA foreign_keys = OFF` 的连接上执行（见
--    database.rs），因此 DROP 不会级联删除 library_items。
-- 2. library_items 增量列：手动识别锁定、同盘挪动身份 (dev, ino)、下载器/种子绑定与
--    失联时间（后三列 PR B 预留，本次仅建列与索引）。
-- 3. 托管外挂字幕表 library_subtitles：物理文件位于
--    `OMNIPILOT_DATA_DIR/media/subtitles/{item_id}/{stored_name}`，stored_name 仅
--    允许 `{uuid}.{ext}` 文件名。时间戳统一为 Unix 秒。

CREATE TABLE library_roots_new (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('movies', 'tvshows', 'mixed', 'music', 'audiobooks')),
    path TEXT NOT NULL UNIQUE,
    strm_enabled INTEGER NOT NULL DEFAULT 0 CHECK (strm_enabled IN (0, 1)),
    strm_allowed_hosts_json TEXT NOT NULL DEFAULT '[]',
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    root_dev INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    CHECK (kind != 'audiobooks' OR strm_enabled = 0)
);

INSERT INTO library_roots_new (
    id, name, kind, path, strm_enabled, strm_allowed_hosts_json, enabled, root_dev,
    created_at, updated_at
)
SELECT id, name, kind, path, strm_enabled, strm_allowed_hosts_json, enabled, NULL,
       created_at, updated_at
FROM library_roots;

-- 保留 AUTOINCREMENT 高水位：新表插入显式 ID 后可能已有 `library_roots_new` 的
-- sequence 行（seq = 现存最大 ID），也可能因表为空而没有该行，分别 UPDATE 取 MAX
-- 与 INSERT 补行（sqlite_sequence 无唯一约束）。
UPDATE sqlite_sequence
SET seq = MAX(seq, COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'library_roots'), 0))
WHERE name = 'library_roots_new';
INSERT INTO sqlite_sequence (name, seq)
SELECT 'library_roots_new', seq FROM sqlite_sequence
WHERE name = 'library_roots'
  AND NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'library_roots_new');

DROP TABLE library_roots;
ALTER TABLE library_roots_new RENAME TO library_roots;

-- 手动识别纠偏锁定：1 = 扫描/自动刮削不得覆盖其元数据。
ALTER TABLE library_items ADD COLUMN metadata_locked INTEGER NOT NULL DEFAULT 0 CHECK (metadata_locked IN (0, 1));
-- 同盘挪动无损继承的身份键（Unix st_dev / st_ino；非 Unix 为 NULL）。
ALTER TABLE library_items ADD COLUMN source_dev INTEGER;
ALTER TABLE library_items ADD COLUMN source_ino INTEGER;
-- PR B 预留：下载任务/种子归属与失联时间（本次只建列，不写入任何生命周期逻辑）。
ALTER TABLE library_items ADD COLUMN downloader_id INTEGER REFERENCES downloaders(id) ON DELETE SET NULL;
ALTER TABLE library_items ADD COLUMN torrent_hash TEXT;
-- PR B 预留：失联标记/恢复生命周期（标记与清除）不在 PR A 范围内，本次仅建列。
ALTER TABLE library_items ADD COLUMN missing_since INTEGER;

CREATE INDEX IF NOT EXISTS ix_library_items_root_inode
    ON library_items (root_id, source_dev, source_ino);
CREATE INDEX IF NOT EXISTS ix_library_items_torrent
    ON library_items (downloader_id, torrent_hash);
CREATE INDEX IF NOT EXISTS ix_library_items_root_tmdb
    ON library_items (root_id, item_type, tmdb_id);
CREATE INDEX IF NOT EXISTS ix_library_items_missing
    ON library_items (root_id, missing_since);

CREATE TABLE library_subtitles (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    item_id INTEGER NOT NULL REFERENCES library_items(id) ON DELETE CASCADE,
    stored_name TEXT NOT NULL UNIQUE,
    format TEXT NOT NULL CHECK (format IN ('ass', 'ssa', 'srt', 'vtt', 'sup')),
    language TEXT,
    title TEXT,
    is_default INTEGER NOT NULL DEFAULT 0 CHECK (is_default IN (0, 1)),
    is_forced INTEGER NOT NULL DEFAULT 0 CHECK (is_forced IN (0, 1)),
    file_size INTEGER NOT NULL DEFAULT 0 CHECK (file_size >= 0),
    created_at INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS ix_library_subtitles_item
    ON library_subtitles (item_id, id ASC);
-- 数据库级不变量：同一媒体条目最多只能有一条默认字幕。
CREATE UNIQUE INDEX IF NOT EXISTS ux_library_subtitles_one_default
    ON library_subtitles (item_id) WHERE is_default = 1;
