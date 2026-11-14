-- Imported media goes straight into the pack (`design/pack-storage.md`, plan step 7): every media
-- file in the working database is a range of the pack file, so there are no loose files to track
-- or delete.
--
-- `compaction_offsets` is where a compaction stashes the offsets the working copy's media will
-- have in the compacted file, before its rename. If the editor stops between the rename and
-- taking them in, reopening finds the pack at the compaction's commit and applies them.
DROP TABLE IF EXISTS loose_media;
DROP TABLE IF EXISTS pending_file_deletions;
CREATE TABLE IF NOT EXISTS compaction_offsets (
    media_id INTEGER PRIMARY KEY,
    "offset" INTEGER NOT NULL
) STRICT;
