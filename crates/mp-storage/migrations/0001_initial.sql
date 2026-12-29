-- OmniPilot Phase 1 核心表结构。
-- 表名与核心字段对齐 MoviePilot v3 的 user / systemconfig ORM 模型。

CREATE TABLE IF NOT EXISTS "user" (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    account_type TEXT NOT NULL DEFAULT 'local',
    email TEXT,
    hashed_password TEXT,
    is_active INTEGER NOT NULL DEFAULT 1 CHECK (is_active IN (0, 1)),
    is_superuser INTEGER NOT NULL DEFAULT 0 CHECK (is_superuser IN (0, 1)),
    avatar TEXT,
    is_otp INTEGER NOT NULL DEFAULT 0 CHECK (is_otp IN (0, 1)),
    otp_secret TEXT,
    permissions TEXT NOT NULL DEFAULT '{}',
    settings TEXT NOT NULL DEFAULT '{}',
    notification_identity TEXT
);

CREATE UNIQUE INDEX IF NOT EXISTS ux_user_name ON "user" (name);

CREATE TABLE IF NOT EXISTS systemconfig (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    key TEXT NOT NULL,
    value TEXT
);

CREATE UNIQUE INDEX IF NOT EXISTS ux_systemconfig_key ON systemconfig (key);
