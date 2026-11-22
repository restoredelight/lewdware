-- Older packs called the built-in timeline mode `experience`. Their migration ledger is the
-- same, but their CHECK constraints still accept that spelling instead of `timeline`. Rebuild
-- the table to update both the value and the constraints, preserving all other metadata.
CREATE TABLE pack_metadata_timeline (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    title TEXT NOT NULL,
    creator TEXT,
    description TEXT,
    version TEXT,
    recommended_mode_kind TEXT
        CHECK (recommended_mode_kind IS NULL OR recommended_mode_kind IN ('sandbox', 'timeline', 'pack')),
    recommended_mode_id INTEGER,
    name TEXT,
    icon BLOB,
    CHECK (
        CASE recommended_mode_kind
            WHEN 'sandbox' THEN recommended_mode_id IS NULL
            WHEN 'timeline' THEN recommended_mode_id IS NULL
            WHEN 'pack' THEN recommended_mode_id IS NOT NULL
            ELSE recommended_mode_kind IS NULL AND recommended_mode_id IS NULL
        END
    )
) STRICT;

INSERT INTO pack_metadata_timeline
    (singleton, title, creator, description, version, recommended_mode_kind,
     recommended_mode_id, name, icon)
SELECT singleton, title, creator, description, version,
       CASE recommended_mode_kind WHEN 'experience' THEN 'timeline' ELSE recommended_mode_kind END,
       recommended_mode_id, name, icon
FROM pack_metadata;

DROP TABLE pack_metadata;
ALTER TABLE pack_metadata_timeline RENAME TO pack_metadata;
