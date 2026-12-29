-- OmniPilot Phase 3 站点配置与站点统计表。
-- 字段对齐 MoviePilot v3 的 site / sitestatistic ORM 模型。

CREATE TABLE IF NOT EXISTS site (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    domain TEXT NOT NULL DEFAULT '',
    url TEXT NOT NULL,
    pri INTEGER NOT NULL DEFAULT 1,
    rss TEXT,
    cookie TEXT,
    ua TEXT,
    apikey TEXT,
    token TEXT,
    proxy INTEGER NOT NULL DEFAULT 0 CHECK (proxy IN (0, 1)),
    "filter" TEXT,
    render INTEGER NOT NULL DEFAULT 0 CHECK (render IN (0, 1)),
    "public" INTEGER NOT NULL DEFAULT 0 CHECK ("public" IN (0, 1)),
    note TEXT,
    limit_interval INTEGER,
    limit_count INTEGER,
    limit_seconds INTEGER,
    timeout INTEGER NOT NULL DEFAULT 15,
    is_active INTEGER NOT NULL DEFAULT 1 CHECK (is_active IN (0, 1)),
    lst_mod_date TEXT,
    downloader TEXT
);

DROP INDEX IF EXISTS ix_site_domain;
CREATE UNIQUE INDEX IF NOT EXISTS ux_site_domain ON site (domain);
CREATE INDEX IF NOT EXISTS ix_site_active_pri ON site (is_active, pri, id);

CREATE TABLE IF NOT EXISTS sitestatistic (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    domain TEXT NOT NULL,
    success INTEGER NOT NULL DEFAULT 0,
    fail INTEGER NOT NULL DEFAULT 0,
    seconds INTEGER NOT NULL DEFAULT 0,
    lst_state INTEGER NOT NULL DEFAULT 0,
    lst_mod_date TEXT,
    note TEXT
);

CREATE UNIQUE INDEX IF NOT EXISTS ux_sitestatistic_domain ON sitestatistic (domain);
