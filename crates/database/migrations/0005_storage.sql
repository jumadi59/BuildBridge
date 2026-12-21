-- Storage management (M6): when an artifact was copied to the durable backup and when its local
-- copy was pruned (the row is kept so history and checksums survive).
ALTER TABLE artifacts ADD COLUMN backed_up_at TEXT;
ALTER TABLE artifacts ADD COLUMN pruned_at TEXT;
