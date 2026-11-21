-- Packs get a name (their identity, a slug set at the first save) beside the title they show,
-- and the header UUID that identified them goes. See `design/identity.md`. Mirrors
-- `shared/src/migrations/0002_pack_name.sql`, so `pack_metadata` keeps the same columns in the
-- same order as the pack's own.
ALTER TABLE pack_metadata RENAME COLUMN name TO title;
ALTER TABLE pack_metadata ADD COLUMN name TEXT;
ALTER TABLE editor_state DROP COLUMN pack_id;
