-- A pack's icon (`design/pack-icons.md`). Mirrors `shared/src/migrations/0004_pack_icon.sql`.
ALTER TABLE pack_metadata ADD COLUMN icon BLOB;
