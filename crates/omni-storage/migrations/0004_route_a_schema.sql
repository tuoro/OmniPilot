-- OmniPilot Route A 规范化 schema（不修改 0001–0003 校验和）。
-- 统一 snake_case 复数表名、Unix 秒时间戳、1-based 语义数据模型，并移除旧版死列。

CREATE TABLE schema_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE users (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    email TEXT,
    hashed_password TEXT,
    is_active INTEGER NOT NULL DEFAULT 1 CHECK (is_active IN (0, 1)),
    is_superuser INTEGER NOT NULL DEFAULT 0 CHECK (is_superuser IN (0, 1)),
    avatar TEXT,
    is_otp INTEGER NOT NULL DEFAULT 0 CHECK (is_otp IN (0, 1)),
    otp_secret TEXT
);

INSERT INTO users (id, name, email, hashed_password, is_active, is_superuser, avatar, is_otp, otp_secret)
SELECT id, name, email, hashed_password, is_active, is_superuser, avatar, is_otp, otp_secret
FROM "user";

UPDATE sqlite_sequence
SET seq = MAX(seq, COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'user'), 0))
WHERE name = 'users' AND EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'user');
INSERT INTO sqlite_sequence (name, seq)
SELECT 'users', seq FROM sqlite_sequence
WHERE name = 'user' AND NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'users');

DROP TABLE "user";
CREATE UNIQUE INDEX ux_users_name ON users (name);

CREATE TABLE system_settings (
    key TEXT PRIMARY KEY,
    value TEXT
);

-- 旧键先写入、新键后写入；若新旧键同时存在，新命名空间的值优先。
INSERT OR REPLACE INTO system_settings (key, value)
SELECT CASE key
    WHEN 'API_TOKEN' THEN 'auth.api_token'
    WHEN 'TMDB_API_KEY' THEN 'tmdb.api_key'
    WHEN 'TMDB_API_TOKEN' THEN 'tmdb.bearer_token'
    WHEN 'TMDB_API_DOMAIN' THEN 'tmdb.base_url'
    WHEN 'TMDB_LANGUAGE' THEN 'tmdb.language'
    WHEN 'DOUBAN_API_DOMAIN' THEN 'douban.base_url'
    WHEN 'DOUBAN_ENABLED' THEN 'douban.enabled'
    WHEN 'COOKIECLOUD_HOST' THEN 'cookiecloud.host'
    WHEN 'COOKIECLOUD_KEY' THEN 'cookiecloud.key'
    WHEN 'COOKIECLOUD_PASSWORD' THEN 'cookiecloud.password'
    WHEN 'COOKIECLOUD_BLACKLIST' THEN 'cookiecloud.blacklist'
    ELSE key
END, value
FROM systemconfig
WHERE key IN (
    'API_TOKEN', 'TMDB_API_KEY', 'TMDB_API_TOKEN', 'TMDB_API_DOMAIN',
    'TMDB_LANGUAGE', 'DOUBAN_API_DOMAIN', 'DOUBAN_ENABLED',
    'COOKIECLOUD_HOST', 'COOKIECLOUD_KEY', 'COOKIECLOUD_PASSWORD',
    'COOKIECLOUD_BLACKLIST'
) OR (
    key NOT GLOB '*[A-Z]*'
    AND instr(key, '.') > 0
    AND key NOT LIKE 'bangumi.%'
    AND key NOT LIKE 'wallpaper.%'
)
ORDER BY CASE WHEN key IN (
    'API_TOKEN', 'TMDB_API_KEY', 'TMDB_API_TOKEN', 'TMDB_API_DOMAIN',
    'TMDB_LANGUAGE', 'DOUBAN_API_DOMAIN', 'DOUBAN_ENABLED',
    'COOKIECLOUD_HOST', 'COOKIECLOUD_KEY', 'COOKIECLOUD_PASSWORD',
    'COOKIECLOUD_BLACKLIST'
) THEN 0 ELSE 1 END, id;

DROP TABLE systemconfig;

CREATE TABLE sites (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    domain TEXT NOT NULL DEFAULT '',
    url TEXT NOT NULL,
    priority INTEGER NOT NULL DEFAULT 1,
    rss TEXT,
    cookie TEXT,
    ua TEXT,
    apikey TEXT,
    token TEXT,
    "filter" TEXT,
    note TEXT,
    limit_interval INTEGER,
    limit_count INTEGER,
    limit_seconds INTEGER,
    timeout INTEGER NOT NULL DEFAULT 15,
    is_active INTEGER NOT NULL DEFAULT 1 CHECK (is_active IN (0, 1)),
    updated_at INTEGER NOT NULL
);

INSERT INTO sites (id, name, domain, url, priority, rss, cookie, ua, apikey, token, "filter", note, limit_interval, limit_count, limit_seconds, timeout, is_active, updated_at)
SELECT s.id, s.name, lower(trim(s.domain)), s.url, s.pri, s.rss, s.cookie, s.ua, s.apikey, s.token, s."filter", s.note,
       s.limit_interval, s.limit_count, s.limit_seconds, s.timeout, s.is_active,
       COALESCE(CAST(strftime('%s', s.lst_mod_date) AS INTEGER), CAST(strftime('%s', 'now') AS INTEGER))
FROM site s
WHERE s.id = (
    SELECT MIN(s2.id) FROM site s2
    WHERE lower(trim(s2.domain)) = lower(trim(s.domain))
);

UPDATE sqlite_sequence
SET seq = MAX(seq, COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'site'), 0))
WHERE name = 'sites' AND EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'site');
INSERT INTO sqlite_sequence (name, seq)
SELECT 'sites', seq FROM sqlite_sequence
WHERE name = 'site' AND NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'sites');

DROP TABLE site;
CREATE UNIQUE INDEX ux_sites_domain ON sites (domain);
CREATE INDEX ix_sites_active_priority ON sites (is_active, priority, id);

CREATE TABLE site_statistics (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    domain TEXT NOT NULL REFERENCES sites(domain) ON UPDATE CASCADE ON DELETE CASCADE,
    success INTEGER NOT NULL DEFAULT 0,
    fail INTEGER NOT NULL DEFAULT 0,
    seconds INTEGER NOT NULL DEFAULT 0,
    last_state INTEGER NOT NULL DEFAULT 0,
    updated_at INTEGER NOT NULL,
    note TEXT
);

-- 只保留仍对应现存站点的统计；孤儿统计在迁移时清除。
INSERT INTO site_statistics (id, domain, success, fail, seconds, last_state, updated_at, note)
SELECT s.id, lower(trim(s.domain)), s.success, s.fail, s.seconds, s.lst_state,
       COALESCE(CAST(strftime('%s', s.lst_mod_date) AS INTEGER), CAST(strftime('%s', 'now') AS INTEGER)),
       s.note
FROM sitestatistic s
WHERE s.id = (
    SELECT MAX(s2.id) FROM sitestatistic s2
    WHERE lower(trim(s2.domain)) = lower(trim(s.domain))
) AND EXISTS (SELECT 1 FROM sites WHERE sites.domain = lower(trim(s.domain)));

UPDATE sqlite_sequence
SET seq = MAX(seq, COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'sitestatistic'), 0))
WHERE name = 'site_statistics' AND EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'sitestatistic');
INSERT INTO sqlite_sequence (name, seq)
SELECT 'site_statistics', seq FROM sqlite_sequence
WHERE name = 'sitestatistic' AND NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'site_statistics');

DROP TABLE sitestatistic;
CREATE UNIQUE INDEX ux_site_statistics_domain ON site_statistics (domain);

CREATE TABLE metadata_cache_route_a (
    cache_key TEXT PRIMARY KEY,
    payload TEXT NOT NULL,
    expires_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

-- 旧版 updated_at 为 Unix 毫秒，统一转换为 Unix 秒。
INSERT INTO metadata_cache_route_a (cache_key, payload, expires_at, updated_at)
SELECT cache_key, payload, expires_at,
       CASE WHEN updated_at > 100000000000 THEN updated_at / 1000 ELSE updated_at END
FROM metadata_cache;

DROP TABLE metadata_cache;
ALTER TABLE metadata_cache_route_a RENAME TO metadata_cache;
CREATE INDEX ix_metadata_cache_expires_at ON metadata_cache (expires_at);
