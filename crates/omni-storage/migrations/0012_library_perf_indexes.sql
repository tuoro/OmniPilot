-- 媒体协议性能优化：library_items 归一化列与复合索引。
-- 覆盖 Emby/Subsonic/Audiobookshelf 热路径的 (root_id, item_type) 排序分页、
-- 父子层级排序与艺术家聚合，避免全表扫描与 ORDER BY 临时 B-tree。
--
-- 归一化列由 Rust 写入（完整 Unicode trim + to_lowercase），SQLite 内置
-- LOWER() 只处理 ASCII，无法正确匹配 É/é 等字符。artist_display / artist_id
-- 与 Subsonic 的 artist_name / artist_id 语义完全一致。

ALTER TABLE library_items ADD COLUMN artist_display TEXT NOT NULL DEFAULT '';
ALTER TABLE library_items ADD COLUMN artist_id TEXT NOT NULL DEFAULT '';
ALTER TABLE library_items ADD COLUMN title_lower TEXT NOT NULL DEFAULT '';
ALTER TABLE library_items ADD COLUMN artist_lower TEXT NOT NULL DEFAULT '';
ALTER TABLE library_items ADD COLUMN genres_lower TEXT NOT NULL DEFAULT '';

CREATE INDEX IF NOT EXISTS ix_library_items_root_type_updated
    ON library_items (root_id, item_type, updated_at DESC, id ASC);

CREATE INDEX IF NOT EXISTS ix_library_items_root_type_sort
    ON library_items (root_id, item_type, sort_title COLLATE NOCASE ASC, id ASC);

CREATE INDEX IF NOT EXISTS ix_library_items_parent_type_order
    ON library_items (parent_id, item_type, season_number ASC, episode_number ASC, id ASC);

CREATE INDEX IF NOT EXISTS ix_library_items_root_type_artist
    ON library_items (root_id, item_type, album_artist, artist);

CREATE INDEX IF NOT EXISTS ix_library_items_root_type_artist_id
    ON library_items (root_id, item_type, artist_id, sort_title COLLATE NOCASE ASC, id ASC);

CREATE INDEX IF NOT EXISTS ix_library_items_root_type_artist_display
    ON library_items (root_id, item_type, artist_display);

-- 升级回填的 O(1) 无操作探测（WHERE artist_id = '' LIMIT 1）与按 artist_id 的
-- 全局计数/诊断使用；复合索引以 root_id 开头，无法服务不带 root 的等值探测。
CREATE INDEX IF NOT EXISTS ix_library_items_artist_id
    ON library_items (artist_id);
