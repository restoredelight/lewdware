-- A pack's icon (`design/pack-icons.md`): a square WebP, at most 512×512. Each commit also writes
-- a copy straight before the index, which the header points at, for readers without SQLite.
ALTER TABLE pack_metadata ADD COLUMN icon BLOB;
