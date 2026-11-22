use anyhow::{bail, Result};
use std::{path::Path, time::Duration};

use rusqlite::{params, Connection, OptionalExtension};
use shared::pack::Metadata;
use uuid::Uuid;

/// The `pack_data` row a committed index records its archive generation in: what tells two
/// commits with the same `seq` apart (`design/pack-storage.md`, "Working copy").
const ARCHIVE_GENERATION_KEY: &str = "__pack_editor_archive_generation";
/// `pack_data` rows the editor keeps for itself, which never go from one index to the next.
/// `__pack_editor_archive_state` is only in packs from before step 10b.
const INTERNAL_PACK_DATA: [&str; 2] = [ARCHIVE_GENERATION_KEY, "__pack_editor_archive_state"];

/// Two files concatenated: the editor's own base schema, and the behaviour tables. The latter is
/// reached across into `shared` on purpose -- they are identical in the runtime pack and the
/// editor's working copy, and two hand-kept copies of that schema drifting apart would be a silent
/// corruption rather than a compile error.
const MIGRATION_1: &str = concat!(
    include_str!("migrations/0001_schema.sql"),
    include_str!("../../shared/src/migrations/behaviour_schema.sql"),
);

/// The working copy's migrations, in order. `PRAGMA user_version` counts those applied.
const MIGRATIONS: &[&str] = &[
    MIGRATION_1,
    include_str!("migrations/0002_pack_name.sql"),
    include_str!("migrations/0003_live_media.sql"),
    include_str!("migrations/0004_media_origin.sql"),
    include_str!("migrations/0005_pack_icon.sql"),
    include_str!("../../shared/src/migrations/0005_recommended_timeline.sql"),
];

/// `pack_metadata`'s columns, named rather than `*`: a column added by a migration goes at the
/// end, so a fresh database and a migrated one don't agree on the order.
const PACK_METADATA_COLUMNS: &str = "singleton, name, title, creator, description, version, \
     recommended_mode_kind, recommended_mode_id, icon";

/// A working copy made by a development build from before the migrations were squashed (step
/// 10b), recognised by the `editor_migrations` table those builds kept. Nothing migrates it:
/// opening a saved pack drops it and starts afresh from the pack, as for a stale draft.
#[derive(Debug)]
pub struct OutdatedWorkingCopy;

impl std::fmt::Display for OutdatedWorkingCopy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "this draft was made by an older development build and can't be opened"
        )
    }
}

impl std::error::Error for OutdatedWorkingCopy {}

pub fn is_outdated(error: &anyhow::Error) -> bool {
    error.downcast_ref::<OutdatedWorkingCopy>().is_some()
}

/// The behaviour document's structural half (see `shared::behaviour::Behaviour`), in an order that
/// satisfies its foreign keys: parents before children, stages before the transitions between them.
///
/// One list rather than three hand-written copies, because a table present in the export but
/// missing from an import is a pack that loses its timeline on reopen -- and that is exactly the
/// kind of thing three parallel SQL blocks drift into.
pub const BEHAVIOUR_TABLES: &[&str] = &[
    "behaviour_content",
    "behaviour_timeline",
    "behaviour_stage",
    "behaviour_stage_tag",
    "behaviour_stage_media",
    "behaviour_stage_end",
    "behaviour_stage_movement",
    "behaviour_stage_mitosis",
    "behaviour_stage_event",
    "behaviour_transition",
    "behaviour_transition_category",
    "behaviour_content_entry",
    "behaviour_content_entry_tag",
    "behaviour_content_group",
    "behaviour_content_group_tag",
    "behaviour_popup_media_fields",
    "behaviour_popup_audio_pair",
    "behaviour_audio_media",
];

/// The behaviour tables keyed by a media id, and which of their columns hold one.
///
/// They need a filter the rest do not. The editor *soft*-deletes media (`media.deleted`), so undo
/// can bring a file back, which means its `media` table holds rows the exported pack will not --
/// and an attribute row for one of them would land in the pack as a foreign-key violation. The
/// filter is expressed against the *destination* rather than against `deleted`, so the same SQL
/// serves both directions: every call site populates `main.media` before copying these, so "the
/// media actually made it across" is exactly the right question in each. The runtime pack has no
/// `deleted` column to ask about anyway.
const MEDIA_KEYED_BEHAVIOUR_TABLES: &[(&str, &[&str])] = &[
    ("behaviour_popup_media_fields", &["media_id"]),
    (
        "behaviour_popup_audio_pair",
        &["popup_media_id", "audio_media_id"],
    ),
    ("behaviour_audio_media", &["media_id"]),
    ("behaviour_stage_media", &["media_id"]),
];

/// Copies every behaviour table across from the attached database `source`.
///
/// `behaviour_content` is a singleton the migration seeds, so it is replaced rather than inserted.
fn copy_behaviour_tables(tx: &rusqlite::Transaction<'_>, source: &str) -> Result<()> {
    copy_behaviour_tables_into(tx, source, "main")
}

/// Copies the behaviour tables from `source` into `dest`, keeping rows keyed by media only where
/// `dest.media` has that media.
fn copy_behaviour_tables_into(
    tx: &rusqlite::Transaction<'_>,
    source: &str,
    dest: &str,
) -> Result<()> {
    for table in BEHAVIOUR_TABLES {
        let media_keys = MEDIA_KEYED_BEHAVIOUR_TABLES
            .iter()
            .find(|(name, _)| name == table)
            .map(|(_, columns)| *columns);
        let filter = match media_keys {
            None => String::new(),
            Some(columns) => {
                let conditions: Vec<String> = columns
                    .iter()
                    .map(|column| format!("t.{column} IN (SELECT id FROM {dest}.media)"))
                    .collect();
                format!(" WHERE {}", conditions.join(" AND "))
            }
        };
        tx.execute(
            &format!(
                "INSERT OR REPLACE INTO {dest}.{table} SELECT t.* FROM {source}.{table} t{filter}"
            ),
            [],
        )?;
    }
    Ok(())
}

/// Brings an extracted runtime index up to the current schema, before anything reads it.
///
/// `copy_behaviour_tables` copies positionally (`SELECT t.*`), so the pack's tables and the
/// editor's have to agree column for column: a pack written before a behaviour column existed
/// would otherwise arrive one value short of the table it is going into, and the import would
/// fail on a file that is not corrupt at all. The engine already does this to any pack it opens
/// (`MediaPack::open`); this is the editor's half of the same rule.
///
/// Always our own extracted copy -- `import_runtime` is handed the index written out of the
/// `.lwpack` -- so writing to it touches nothing the user owns.
fn migrate_runtime(runtime_path: &Path) -> Result<()> {
    let mut connection = Connection::open(runtime_path)?;
    configure_connection(&connection)?;
    shared::db::migrate(&mut connection)?;
    Ok(())
}

fn configure_connection(connection: &Connection) -> Result<()> {
    connection.pragma_update(None, "foreign_keys", true)?;
    connection.busy_timeout(Duration::from_millis(5000))?;
    Ok(())
}

fn dedicated_editor_connection(pooled: &Connection) -> Result<Connection> {
    let path = pooled
        .path()
        .ok_or_else(|| anyhow::anyhow!("editor database has no filesystem path"))?;
    let connection = Connection::open(path)?;
    configure_connection(&connection)?;
    Ok(connection)
}

fn detach_result<T>(result: Result<T>, detach: rusqlite::Result<usize>) -> Result<T> {
    match result {
        Ok(value) => {
            detach?;
            Ok(value)
        }
        Err(error) => {
            if let Err(detach_error) = detach {
                tracing::error!("could not detach database after operation failed: {detach_error}");
            }
            Err(error)
        }
    }
}

/// Brings the working database up to the current schema. Fails with [`OutdatedWorkingCopy`] for
/// one from before the squash, and for one from a newer editor.
pub fn initialize(connection: &Connection) -> Result<()> {
    configure_connection(connection)?;
    let tx = connection.unchecked_transaction()?;
    let version: usize = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version == 0 {
        let outdated: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'editor_migrations')",
            [],
            |row| row.get(0),
        )?;
        if outdated {
            return Err(OutdatedWorkingCopy.into());
        }
    }
    if version > MIGRATIONS.len() {
        bail!(
            "editor database schema {version} is newer than supported schema {}",
            MIGRATIONS.len()
        );
    }
    for migration in &MIGRATIONS[version..] {
        tx.execute_batch(migration)?;
    }
    tx.pragma_update(None, "user_version", MIGRATIONS.len())?;
    tx.commit()?;
    Ok(())
}

pub fn initialize_empty(connection: &Connection, metadata: &Metadata) -> Result<()> {
    initialize(connection)?;
    let state = Uuid::new_v4().to_string();
    connection.execute(
        "INSERT INTO editor_state (singleton, current_state_id, saved_state_id)
         VALUES (1, ?, NULL)",
        [state],
    )?;
    metadata.insert(connection)?;
    Ok(())
}

/// Fills a fresh working database from a pack's committed index at `runtime_path`: saved, with
/// no history.
pub fn import_runtime(pooled: &mut Connection, runtime_path: &Path) -> Result<()> {
    initialize(pooled)?;
    migrate_runtime(runtime_path)?;
    let mut connection = dedicated_editor_connection(pooled)?;
    let state = Uuid::new_v4().to_string();
    connection.execute(
        "ATTACH DATABASE ? AS runtime",
        [runtime_path.to_string_lossy().as_ref()],
    )?;
    let result = (|| -> Result<()> {
        let tx = connection.transaction()?;
        tx.execute(
            "INSERT INTO editor_state (singleton, current_state_id, saved_state_id)
             VALUES (1, ?, ?)",
            params![state, state],
        )?;
        tx.execute(
            &format!(
                "INSERT INTO pack_metadata ({PACK_METADATA_COLUMNS})
                 SELECT {PACK_METADATA_COLUMNS} FROM runtime.pack_metadata"
            ),
            [],
        )?;
        tx.execute(
            "INSERT INTO media
             (id, file_name, file_type, width, height, transparent, duration, audio,
              hash, source_url, origin, deleted, \"offset\", length, thumbnail_length)
             SELECT id, file_name, file_type, width, height, transparent, duration, audio,
                    hash, source_url, origin, FALSE, \"offset\", length, thumbnail_length
             FROM runtime.media",
            [],
        )?;
        tx.execute("INSERT INTO tags SELECT * FROM runtime.tags", [])?;
        tx.execute(
            "INSERT INTO media_tags SELECT * FROM runtime.media_tags",
            [],
        )?;
        tx.execute("INSERT INTO artists SELECT * FROM runtime.artists", [])?;
        tx.execute(
            "INSERT INTO media_artists SELECT * FROM runtime.media_artists",
            [],
        )?;
        tx.execute("INSERT INTO modes SELECT * FROM runtime.modes", [])?;
        tx.execute("INSERT INTO pack_data SELECT * FROM runtime.pack_data", [])?;
        copy_behaviour_tables(&tx, "runtime")?;
        tx.commit()?;
        Ok(())
    })();
    detach_result(result, connection.execute("DETACH DATABASE runtime", []))
}

/// Writes the editor database's content as a runtime index (the database a pack embeds) at
/// `runtime_path`. Saves export inside a pinned read transaction instead (`pack/save.rs`); this is
/// for tests.
#[cfg(test)]
pub fn export_runtime(editor: &Connection, runtime_path: &Path, generation: &str) -> Result<()> {
    let _ = std::fs::remove_file(runtime_path);
    let mut runtime = Connection::open(runtime_path)?;
    configure_connection(&runtime)?;
    shared::db::migrate(&mut runtime)?;
    runtime.execute("ATTACH DATABASE ? AS editor", [editor.path().unwrap()])?;
    let result = (|| -> Result<()> {
        let tx = runtime.transaction()?;
        copy_to_runtime(&tx, "editor", "main", generation)?;
        tx.commit()?;
        Ok(())
    })();
    detach_result(result, runtime.execute("DETACH DATABASE editor", []))?;
    Ok(())
}

/// Fills the empty runtime index in schema `dst` from the editor database in schema `src`, on
/// one connection with both attached.
///
/// Every live file goes in (deleted ones stay out), and what refers to a file (tags, artists,
/// behaviour) goes in only for files that did. The index records `generation`.
///
/// No `VACUUM` after: on a fresh database it saved nothing (22.4 vs 22.6 MB on 10,000 files)
/// and cost ~250 ms.
pub fn copy_to_runtime(
    tx: &rusqlite::Transaction<'_>,
    src: &str,
    dst: &str,
    generation: &str,
) -> Result<()> {
    tx.execute(
        &format!(
            "INSERT INTO {dst}.pack_metadata ({PACK_METADATA_COLUMNS})
             SELECT {PACK_METADATA_COLUMNS} FROM {src}.pack_metadata"
        ),
        [],
    )?;
    tx.execute(
        &format!(
            "INSERT INTO {dst}.media
             (id, file_name, file_type, \"offset\", length, width, height,
              transparent, duration, audio, hash, thumbnail_length, source_url, origin)
             SELECT id, file_name, file_type, \"offset\", length, width, height,
                    transparent, duration, audio, hash, thumbnail_length, source_url, origin
             FROM {src}.media
             WHERE deleted = FALSE"
        ),
        [],
    )?;
    tx.execute(
        &format!("INSERT INTO {dst}.tags SELECT * FROM {src}.tags"),
        [],
    )?;
    tx.execute(
        &format!(
            "INSERT INTO {dst}.media_tags SELECT mt.* FROM {src}.media_tags mt
             WHERE mt.media_id IN (SELECT id FROM {dst}.media)"
        ),
        [],
    )?;
    tx.execute(
        &format!("INSERT INTO {dst}.artists SELECT * FROM {src}.artists"),
        [],
    )?;
    tx.execute(
        &format!(
            "INSERT INTO {dst}.media_artists SELECT ma.* FROM {src}.media_artists ma
             WHERE ma.media_id IN (SELECT id FROM {dst}.media)"
        ),
        [],
    )?;
    tx.execute(
        &format!("INSERT INTO {dst}.modes SELECT * FROM {src}.modes"),
        [],
    )?;
    tx.execute(
        &format!(
            "INSERT INTO {dst}.pack_data SELECT * FROM {src}.pack_data WHERE name NOT IN (?, ?)"
        ),
        params![INTERNAL_PACK_DATA[0], INTERNAL_PACK_DATA[1]],
    )?;
    copy_behaviour_tables_into(tx, src, dst)?;
    tx.execute(
        &format!("INSERT INTO {dst}.pack_data(name, blob) VALUES (?, ?)"),
        params![ARCHIVE_GENERATION_KEY, generation.as_bytes()],
    )?;
    Ok(())
}

/// Moves the working copy to a new state, for a write that records no history (a file added
/// outside an import, say). Every change has to: the working copy has work to commit exactly
/// when its state isn't the one it was last saved at, and that's what reopening goes by.
pub fn new_state(connection: &rusqlite::Connection) -> Result<()> {
    connection.execute(
        "UPDATE editor_state SET current_state_id = ? WHERE singleton = 1",
        [Uuid::new_v4().to_string()],
    )?;
    Ok(())
}

/// Drops undo history, and the deleted media only history kept. History doesn't outlive the
/// editor session: this runs when the editor closes a pack, and again when it reopens one.
pub fn drop_history(tx: &rusqlite::Transaction<'_>) -> Result<()> {
    tx.execute("DELETE FROM history_entries", [])?;
    tx.execute(
        "UPDATE history_state SET cursor = 0 WHERE singleton = 1",
        [],
    )?;
    // Nothing records their bytes in the pack once their rows go, which makes them garbage.
    tx.execute("DELETE FROM media WHERE deleted = TRUE", [])?;
    Ok(())
}

/// Gives a runtime index (the database embedded in a pack) a new archive generation: for a
/// compaction, whose index is the committed one with its media moved, and for Save As.
pub fn set_runtime_generation(runtime: &Connection, generation: &str) -> Result<()> {
    runtime.execute(
        "INSERT INTO pack_data (name, blob) VALUES (?1, ?2)
         ON CONFLICT (name) DO UPDATE SET blob = ?2",
        params![ARCHIVE_GENERATION_KEY, generation.as_bytes()],
    )?;
    Ok(())
}

/// The archive generation a runtime index (a pack's embedded database) was committed with.
pub fn runtime_generation(path: &Path) -> Result<Option<String>> {
    let connection = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    configure_connection(&connection)?;
    generation_of(&connection)
}

/// [`runtime_generation`], of a runtime index already open.
pub fn generation_of(runtime: &Connection) -> Result<Option<String>> {
    let value: Option<Vec<u8>> = runtime
        .query_row(
            "SELECT blob FROM pack_data WHERE name = ?",
            [ARCHIVE_GENERATION_KEY],
            |row| row.get(0),
        )
        .optional()?;
    value
        .map(|value| String::from_utf8(value).map_err(Into::into))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn importing_a_pack_with_the_old_experience_recommendation() {
        let directory = tempfile::tempdir().unwrap();
        let runtime_path = directory.path().join("old.db");
        let runtime = Connection::open(&runtime_path).unwrap();
        runtime
            .execute_batch(
                &concat!(
                    include_str!("../../shared/src/migrations/0001_init_schema.sql"),
                    include_str!("../../shared/src/migrations/behaviour_schema.sql"),
                )
                .replace("'timeline'", "'experience'"),
            )
            .unwrap();
        runtime
            .execute_batch(
                "CREATE TABLE migrations (migration_index INTEGER NOT NULL);
                 INSERT INTO migrations VALUES (1);
                 INSERT INTO pack_metadata (singleton, name, recommended_mode_kind)
                 VALUES (1, 'Old pack', 'experience');",
            )
            .unwrap();
        drop(runtime);
        let mut editor = Connection::open(directory.path().join("editor.db")).unwrap();
        import_runtime(&mut editor, &runtime_path).unwrap();
        let metadata = Metadata::read(&editor).unwrap();
        assert_eq!(metadata.title, "Old pack");
        assert_eq!(
            metadata.recommended_mode,
            Some(shared::pack::RecommendedMode::Timeline)
        );
        let exported = directory.path().join("exported.db");
        export_runtime(&editor, &exported, "test-generation").unwrap();
        assert_eq!(
            Metadata::read(&Connection::open(exported).unwrap()).unwrap(),
            metadata
        );
    }

    #[test]
    fn initialize_is_idempotent() {
        let connection = Connection::open_in_memory().unwrap();

        initialize(&connection).unwrap();
        initialize(&connection).unwrap();

        assert_eq!(
            connection
                .query_row("PRAGMA user_version", [], |row| row.get::<_, usize>(0))
                .unwrap(),
            MIGRATIONS.len()
        );
    }

    /// The editor soft-deletes media so undo can bring a file back, which means its `media` table
    /// holds rows the exported pack will not. A per-item attribute row for one of those would land
    /// in the pack as a dangling foreign key -- a corrupt pack, produced by a successful save.
    #[test]
    fn exporting_drops_attributes_for_media_the_pack_will_not_contain() {
        // File-backed, not in-memory: `export_runtime` attaches the editor database by path.
        let directory = tempfile::tempdir().unwrap();
        let editor = Connection::open(directory.path().join("editor.db")).unwrap();
        configure_connection(&editor).unwrap();
        initialize_empty(
            &editor,
            &Metadata {
                title: "Test pack".to_string(),
                ..Default::default()
            },
        )
        .unwrap();
        editor
            .execute_batch(
                "INSERT INTO media (id, file_name, file_type, hash, deleted, \"offset\", length)
                 VALUES (1, 'kept.png', 'image', x'00', FALSE, 0, 0),
                        (2, 'removed.png', 'image', x'01', TRUE, 0, 0),
                        (3, 'kept.ogg', 'audio', x'02', FALSE, 0, 0);
                 INSERT INTO behaviour_popup_media_fields (media_id, scale)
                 VALUES (1, 2.0), (2, 3.0);
                 INSERT INTO behaviour_audio_media (media_id, volume) VALUES (3, 0.5);
                 -- A pairing from a surviving popup to a file that is going away, and one that
                 -- stays: the pair table is filtered on both of its media columns.
                 INSERT INTO behaviour_popup_audio_pair (popup_media_id, audio_media_id)
                 VALUES (1, 3);",
            )
            .unwrap();

        let runtime_path = directory.path().join("pack.lwpack");
        export_runtime(&editor, &runtime_path, "g").unwrap();

        let runtime = Connection::open(&runtime_path).unwrap();
        configure_connection(&runtime).unwrap();

        let popup_ids: Vec<u64> = runtime
            .prepare("SELECT media_id FROM behaviour_popup_media_fields ORDER BY media_id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            popup_ids,
            vec![1],
            "the deleted file's attributes stay behind"
        );

        let audio_ids: Vec<u64> = runtime
            .prepare("SELECT media_id FROM behaviour_audio_media")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(audio_ids, vec![3]);

        let pairs: u32 = runtime
            .query_row(
                "SELECT COUNT(*) FROM behaviour_popup_audio_pair",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pairs, 1, "the surviving pairing came across");

        // The check that would have caught this whatever the counts said.
        assert!(
            runtime
                .query_row("PRAGMA foreign_key_check", [], |_| Ok(()))
                .optional()
                .unwrap()
                .is_none(),
            "the exported pack must have no dangling references",
        );
    }

    #[test]
    fn initialize_rejects_a_database_from_a_newer_editor() {
        let connection = Connection::open_in_memory().unwrap();
        connection.pragma_update(None, "user_version", 99).unwrap();

        assert!(initialize(&connection)
            .unwrap_err()
            .to_string()
            .contains("newer"));
    }

    #[test]
    fn initialize_recognises_a_working_copy_from_before_the_squash() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE editor_migrations (
                    singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
                    migration_index INTEGER NOT NULL
                 ) STRICT;
                 INSERT INTO editor_migrations VALUES (1, 6);",
            )
            .unwrap();

        assert!(is_outdated(&initialize(&connection).unwrap_err()));
    }
}
