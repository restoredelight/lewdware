-- The files an edit sees: those undo hasn't removed. The ops read media through this view, so
-- they run unchanged on a committed index, where `lw pack` defines it over all of `media`. See
-- `pack/store.rs`.
CREATE VIEW live_media AS SELECT * FROM media WHERE deleted = FALSE;
