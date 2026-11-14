-- Saves no longer copy the working database (`design/pack-storage.md`, plan step 6): the index
-- is exported inside a read transaction on the live database instead. The tables that kept a
-- save's snapshot of loose files from being collected go with the copy.
DROP TABLE IF EXISTS snapshot_media;
DROP TABLE IF EXISTS save_sessions;
