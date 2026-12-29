-- P0 hardening: per-user token version for atomic server-side revocation of
-- previously issued JWT access tokens and resource cookies.
ALTER TABLE users ADD COLUMN token_version INTEGER NOT NULL DEFAULT 1;
