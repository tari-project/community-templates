-- Persist the highest accepted signed-metadata sequence per template_address.
--
-- Stored in its own table (mirroring `template_curation` in 003_split_curation)
-- with no FK into `templates` so an admin reindex wipe of `template_metadata`
-- and `templates` preserves the sequence watermark and prevents previously
-- captured signed payloads from becoming replayable again.
CREATE TABLE IF NOT EXISTS template_metadata_sequences (
    template_address TEXT PRIMARY KEY,
    last_sequence INTEGER NOT NULL CHECK (last_sequence >= 0),
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);
