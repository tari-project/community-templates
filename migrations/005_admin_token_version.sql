-- Track a monotonic token_version per admin so password resets immediately
-- invalidate previously issued JWTs, while admin deletion removes the row so
-- jwt_middleware's live-admin lookup rejects tokens for deleted admins.
ALTER TABLE admins ADD COLUMN token_version INTEGER NOT NULL DEFAULT 0;
