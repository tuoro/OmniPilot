-- 媒体协议性能优化：library_items 复合索引。
-- 覆盖 Emby/Subsonic/Audiobookshelf 热路径的 (root_id, item_type) 排序分页、
-- 父子层级排序与艺术家聚合，避免全表扫描与 ORDER BY 临时 B-tree。

CREATE INDEX IF NOT EXISTS ix_library_items_root_type_updated
    ON library_items (root_id, item_type, updated_at DESC, id ASC);

CREATE INDEX IF NOT EXISTS ix_library_items_root_type_sort
    ON library_items (root_id, item_type, sort_title ASC, id ASC);

CREATE INDEX IF NOT EXISTS ix_library_items_parent_type_order
    ON library_items (parent_id, item_type, season_number ASC, episode_number ASC, id ASC);

CREATE INDEX IF NOT EXISTS ix_library_items_root_type_artist
    ON library_items (root_id, item_type, album_artist, artist);
