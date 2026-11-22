-- The runtime index's `media.origin` (shared/src/migrations/0003_media_origin.sql), which the
-- editor carries through its edits without showing it. `live_media` is recreated: a view's `*`
-- is expanded when it's created.
ALTER TABLE media ADD COLUMN origin TEXT;
DROP VIEW live_media;
CREATE VIEW live_media AS SELECT * FROM media WHERE deleted = FALSE;
