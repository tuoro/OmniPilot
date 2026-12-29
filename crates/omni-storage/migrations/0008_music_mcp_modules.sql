-- OmniPilot Phase 6：MCP API Key/审计、纯 Rust 内置模块、通知渠道与外部 Webhook。
-- 统一 snake_case 复数表名、Unix 秒时间戳与 ON DELETE 语义；所有凭据列只存
-- CredentialVault 的 enc:v1 密文（AAD 绑定表/列/主键），绝不存明文。

CREATE TABLE mcp_api_keys (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    key_prefix TEXT NOT NULL,
    key_hash TEXT NOT NULL UNIQUE,
    scopes_json TEXT NOT NULL DEFAULT '[]',
    is_active INTEGER NOT NULL DEFAULT 1 CHECK (is_active IN (0, 1)),
    expires_at INTEGER,
    last_used_at INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX ix_mcp_api_keys_user ON mcp_api_keys (user_id, id);

CREATE TABLE mcp_audit_logs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    key_id INTEGER REFERENCES mcp_api_keys(id) ON DELETE SET NULL,
    user_id INTEGER REFERENCES users(id) ON DELETE SET NULL,
    method TEXT NOT NULL,
    tool_name TEXT,
    status TEXT NOT NULL CHECK (status IN ('ok', 'denied', 'error')),
    error_code TEXT,
    duration_ms INTEGER NOT NULL DEFAULT 0 CHECK (duration_ms >= 0),
    authenticated INTEGER NOT NULL DEFAULT 0 CHECK (authenticated IN (0, 1)),
    created_at INTEGER NOT NULL
);

CREATE INDEX ix_mcp_audit_logs_auth_created ON mcp_audit_logs (authenticated, id DESC);
CREATE INDEX ix_mcp_audit_logs_user ON mcp_audit_logs (user_id, id DESC);

CREATE TABLE builtin_modules (
    id TEXT PRIMARY KEY CHECK (id IN (
        'site_checkin', 'site_stats_sync', 'notifications', 'media_refresh', 'subtitle_fetch'
    )),
    enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
    config_json TEXT,
    interval_secs INTEGER NOT NULL DEFAULT 3600
        CHECK (interval_secs BETWEEN 300 AND 604800),
    last_run_at INTEGER,
    last_status TEXT,
    last_summary TEXT,
    updated_at INTEGER NOT NULL
);

CREATE TABLE notification_channels (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL COLLATE NOCASE UNIQUE,
    kind TEXT NOT NULL CHECK (kind IN ('telegram', 'wecom', 'bark', 'webhook')),
    config_json TEXT NOT NULL,
    events_json TEXT NOT NULL DEFAULT '[]',
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE webhooks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL COLLATE NOCASE UNIQUE,
    url TEXT NOT NULL,
    secret TEXT,
    events_json TEXT NOT NULL DEFAULT '[]',
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    timeout_secs INTEGER NOT NULL DEFAULT 10 CHECK (timeout_secs BETWEEN 1 AND 30),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
