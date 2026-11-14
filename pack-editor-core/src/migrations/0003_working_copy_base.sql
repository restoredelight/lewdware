-- What a saved pack's working copy is a draft of (`design/pack-storage.md`, "Working copy: keyed
-- by path, pinned to a `seq`").
--
-- `base_*` is the commit the working copy was opened at or last saved: the pack's `seq`, and the
-- archive generation its index carries (NULL for a pack never saved). `pending_*` is a commit
-- this working copy has started but may not have finished: a crash after its header landed
-- leaves the pack there, and that's still this draft's own pack. On open, a draft whose pack is
-- at neither was made against a version that no longer exists, and is discarded.
--
-- `pack_id` and `pack_path` find the draft again when the pack has moved.
ALTER TABLE editor_state ADD COLUMN pack_id TEXT;
ALTER TABLE editor_state ADD COLUMN pack_path TEXT;
ALTER TABLE editor_state ADD COLUMN base_seq INTEGER;
ALTER TABLE editor_state ADD COLUMN base_generation TEXT;
ALTER TABLE editor_state ADD COLUMN pending_seq INTEGER;
ALTER TABLE editor_state ADD COLUMN pending_generation TEXT;
