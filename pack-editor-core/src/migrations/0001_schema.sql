-- The editor working copy's base schema: what it's a draft of, the media it knows about (each a
-- range of the pack file, soft-deleted so undo can bring it back), and the undo history.
-- `shared/src/migrations/behaviour_schema.sql` is concatenated onto this to form the whole of
-- migration 1; the behaviour tables reference `media` and `tags` from here.
--
-- Squashed from the development migrations on 2026-11-14 (`design/pack-storage.md`, step 10b).
-- Working copies from before that are recognised by their `editor_migrations` table and dropped.

-- `current_state_id` names the state the working copy is in, and `saved_state_id` the state the
-- pack file was last committed from: the working copy has work to commit exactly when they differ.
--
-- The rest is what the working copy is a draft of (`design/pack-storage.md`, "Working copy: keyed
-- by path, pinned to a `seq`"). `base_*` is the commit it was opened at or last committed: the
-- pack's `seq`, and the archive generation its index carries (NULL for a pack never saved).
-- `pending_*` is a commit it has started but may not have finished: a crash after its header
-- landed leaves the pack there, and that's still this draft's own pack. On open, a draft whose
-- pack is at neither was made against a version that no longer exists, and is discarded.
-- `pack_id` and `pack_path` find the draft again when the pack has moved.
CREATE TABLE editor_state (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    current_state_id TEXT NOT NULL,
    saved_state_id TEXT,
    pack_id TEXT,
    pack_path TEXT,
    base_seq INTEGER,
    base_generation TEXT,
    pending_seq INTEGER,
    pending_generation TEXT
) STRICT;

CREATE TABLE pack_metadata (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    name TEXT NOT NULL,
    creator TEXT,
    description TEXT,
    version TEXT,
    recommended_mode_kind TEXT
        CHECK (recommended_mode_kind IS NULL OR recommended_mode_kind IN ('sandbox', 'experience', 'pack')),
    recommended_mode_id INTEGER,
    CHECK (
        CASE recommended_mode_kind
            WHEN 'sandbox' THEN recommended_mode_id IS NULL
            WHEN 'experience' THEN recommended_mode_id IS NULL
            WHEN 'pack' THEN recommended_mode_id IS NOT NULL
            ELSE recommended_mode_kind IS NULL AND recommended_mode_id IS NULL
        END
    )
) STRICT;

-- Every media file is a range of the pack file (`design/pack-storage.md`, "Media and
-- thumbnails"): `length` bytes of media from `offset`, then `thumbnail_length` bytes of thumbnail
-- (NULL without one). Imports append a file and insert its row in one step, so there's no row
-- without a place in the pack, committed or not.
--
-- `deleted` rows are files undo can bring back; their bytes stay in the pack until history drops
-- them (`editor_db::drop_history`), which makes those bytes garbage.
CREATE TABLE media (
    id INTEGER PRIMARY KEY,
    file_name TEXT NOT NULL UNIQUE,
    file_type TEXT CHECK (file_type IN ('image', 'video', 'audio')) NOT NULL,
    width INTEGER,
    height INTEGER,
    transparent INTEGER,
    duration REAL,
    audio INTEGER,
    hash BLOB NOT NULL UNIQUE,
    source_url TEXT,
    deleted INTEGER NOT NULL DEFAULT FALSE CHECK (deleted IN (FALSE, TRUE)),
    "offset" INTEGER NOT NULL,
    length INTEGER NOT NULL,
    thumbnail_length INTEGER
) STRICT;
-- `history::collect_garbage` looks for soft-deleted media twice per recorded edit. Without this,
-- that's a scan of the whole table each time: ~4 ms per edit on 10,000 files, against 0.5 ms.
CREATE INDEX media_deleted_index ON media(id) WHERE deleted = TRUE;

-- Where a compaction will have put each media file, stashed before its rename. If the editor
-- stops between the rename and taking them in, reopening finds the pack at the compaction's
-- commit and applies them.
CREATE TABLE compaction_offsets (
    media_id INTEGER PRIMARY KEY,
    "offset" INTEGER NOT NULL
) STRICT;

CREATE TABLE tags (
    id INTEGER PRIMARY KEY,
    name TEXT UNIQUE NOT NULL
) STRICT;
CREATE TABLE media_tags (
    media_id INTEGER NOT NULL REFERENCES media(id) ON DELETE CASCADE,
    tag_id INTEGER NOT NULL REFERENCES tags(id) ON DELETE CASCADE,
    PRIMARY KEY (media_id, tag_id)
) STRICT;

CREATE TABLE artists (
    id INTEGER PRIMARY KEY,
    name TEXT UNIQUE NOT NULL
) STRICT;
CREATE TABLE media_artists (
    media_id INTEGER NOT NULL REFERENCES media(id) ON DELETE CASCADE,
    artist_id INTEGER NOT NULL REFERENCES artists(id) ON DELETE CASCADE,
    PRIMARY KEY (media_id, artist_id)
) STRICT;
-- The join tables' primary keys lead with media_id, so "which files have this tag" (renaming,
-- merging and deleting tags, stage content) would otherwise scan every link.
CREATE INDEX media_tags_tag_index ON media_tags(tag_id);
CREATE INDEX media_artists_artist_index ON media_artists(artist_id);

CREATE TABLE modes (
    id INTEGER PRIMARY KEY,
    file BLOB NOT NULL
) STRICT;
CREATE TABLE pack_data (
    name TEXT PRIMARY KEY,
    blob BLOB NOT NULL
) STRICT;

-- `id` orders history as well as identifying it, which is why it is `AUTOINCREMENT`: entries are
-- appended, and the id SQLite mints is therefore always past every id already there. There is no
-- separate `sequence` column, and nothing renumbers.
--
-- `history_state.cursor` is what made a dense sequence look necessary. It is an *id boundary*, not
-- a count: entries below it are done and undoable, entries at or above it are undone and redoable,
-- and past the newest entry it holds a sentinel one greater than the last id minted. Trimming the
-- oldest entry, or dropping a pending one from the middle, then removes a row and moves nothing --
-- where a dense sequence had to shift every surviving row (through negative intermediates, to dodge
-- its own UNIQUE constraint) and drag the cursor along behind them.
CREATE TABLE history_entries (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    label TEXT NOT NULL,
    kind TEXT NOT NULL,
    forward_changeset BLOB,
    inverse_changeset BLOB,
    payload TEXT,
    storage_bytes INTEGER NOT NULL DEFAULT 0,
    before_state_id TEXT NOT NULL,
    after_state_id TEXT,
    status TEXT NOT NULL DEFAULT 'ready' CHECK (status IN ('pending', 'ready'))
) STRICT;
CREATE TABLE history_media_refs (
    history_id INTEGER NOT NULL REFERENCES history_entries(id) ON DELETE CASCADE,
    media_id INTEGER NOT NULL REFERENCES media(id) ON DELETE CASCADE,
    PRIMARY KEY (history_id, media_id)
) STRICT;
CREATE INDEX history_media_refs_media_index ON history_media_refs(media_id);
CREATE TABLE history_state (
    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
    cursor INTEGER NOT NULL DEFAULT 0
) STRICT;
INSERT INTO history_state(singleton, cursor) VALUES (1, 0);
