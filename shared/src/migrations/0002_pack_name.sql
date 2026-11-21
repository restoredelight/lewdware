-- Packs get a name (a slug: their identity, set at the first save) beside the title they show.
-- What was `name` is the title. See `design/identity.md`.
ALTER TABLE pack_metadata RENAME COLUMN name TO title;
ALTER TABLE pack_metadata ADD COLUMN name TEXT;
