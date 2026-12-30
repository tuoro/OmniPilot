-- OmniPilot Phase 6：结构化资源优先级方案（Priority Profiles）。
-- 方案以强类型校验后的 JSON 保存过滤/权重/自定义加减分规则；硬上限 16 KiB。
-- 全局默认方案由部分唯一索引保证至多一个；删除方案时订阅绑定自动置 NULL。

CREATE TABLE priority_profiles (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL COLLATE NOCASE UNIQUE,
    description TEXT NOT NULL DEFAULT '',
    is_default INTEGER NOT NULL DEFAULT 0 CHECK (is_default IN (0, 1)),
    rules_json TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE UNIQUE INDEX ux_priority_profiles_default
    ON priority_profiles (is_default)
    WHERE is_default = 1;

ALTER TABLE subscriptions
    ADD COLUMN priority_profile_id INTEGER REFERENCES priority_profiles(id) ON DELETE SET NULL;

CREATE INDEX ix_subscriptions_priority_profile
    ON subscriptions (priority_profile_id);
