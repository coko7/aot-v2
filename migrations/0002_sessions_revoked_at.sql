-- Sessions created before this instant (Unix milliseconds) are logged out. Set when the password changes.
ALTER TABLE users ADD COLUMN sessions_revoked_at INTEGER;
