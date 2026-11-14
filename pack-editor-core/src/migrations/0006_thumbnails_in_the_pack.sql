-- Thumbnails move out of the index into the pack (`design/pack-storage.md`, plan step 8): each one
-- is stored straight after its media's bytes, so a file is one range of `length +
-- thumbnail_length` bytes from `offset`, and the working copy reads thumbnails from the pack.
--
-- Drafts from before this lose their thumbnails (they were only in the database). They're of
-- format 2 packs, which this build doesn't open anyway.
ALTER TABLE media DROP COLUMN thumbnail;
ALTER TABLE pack_media ADD COLUMN thumbnail_length INTEGER;
