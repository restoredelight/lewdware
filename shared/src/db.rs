use anyhow::{Result, bail};
use rusqlite::{OptionalExtension, params, vtab::array};

pub fn migrate(db: &mut rusqlite::Connection) -> Result<()> {
    // Connection-local modules belong beside the schema initialization every writable pack
    // connection already performs. `rarray` is used by behaviour-table reconciliation.
    array::load_module(db)?;

    // Disable foreign key checking while doing migrations
    let foreign_keys: bool = db.pragma_query_value(None, "foreign_keys", |row| row.get(0))?;
    db.pragma_update(None, "foreign_keys", false)?;

    let result = migrate_inner(db);

    let restore_result = db.pragma_update(None, "foreign_keys", foreign_keys);
    result?;
    restore_result?;
    Ok(())
}

fn migrate_inner(db: &mut rusqlite::Connection) -> Result<()> {
    let tx = db.transaction()?;
    tx.execute(
        "CREATE TABLE IF NOT EXISTS migrations (
            migration_index INTEGER NOT NULL
        )",
        [],
    )?;

    let value = tx
        .query_row("SELECT migration_index FROM migrations", [], |row| {
            row.get("migration_index")
        })
        .optional()?;

    let migration_index = value.unwrap_or(0);
    if migration_index > MIGRATIONS.len() {
        bail!(
            "pack database schema {migration_index} is newer than supported schema {}",
            MIGRATIONS.len()
        );
    }

    tracing::info!("Migrating from {} to {}", migration_index, MIGRATIONS.len());

    for migration in &MIGRATIONS[migration_index..] {
        tx.execute_batch(migration)?;
    }

    tracing::info!("Executed migrations");

    if value.is_none() {
        tx.execute(
            "INSERT INTO migrations (migration_index) VALUES (?)",
            params![MIGRATIONS.len()],
        )?;
    } else {
        tx.execute(
            "UPDATE migrations SET migration_index = ?",
            params![MIGRATIONS.len()],
        )?;
    }

    let violation = tx
        .query_row("PRAGMA foreign_key_check", [], |_| Ok(()))
        .optional()?;

    if violation.is_some() {
        bail!("pack database migration produced a foreign-key violation");
    }

    tx.commit()?;

    Ok(())
}

const MIGRATIONS: [&str; 5] = [
    concat!(
        include_str!("migrations/0001_init_schema.sql"),
        include_str!("migrations/behaviour_schema.sql"),
    ),
    include_str!("migrations/0002_pack_name.sql"),
    include_str!("migrations/0003_media_origin.sql"),
    include_str!("migrations/0004_pack_icon.sql"),
    include_str!("migrations/0005_recommended_timeline.sql"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrating_experience_preserves_metadata_and_updates_constraints() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(&MIGRATIONS[0].replace("'timeline'", "'experience'"))
            .unwrap();
        db.execute_batch(
            "CREATE TABLE migrations (migration_index INTEGER NOT NULL);
             INSERT INTO migrations VALUES (1);
             INSERT INTO pack_metadata
                 (singleton, name, creator, description, version, recommended_mode_kind)
             VALUES (1, 'Old pack', 'Author', 'Description', '1.2', 'experience');",
        )
        .unwrap();

        migrate(&mut db).unwrap();
        migrate(&mut db).unwrap();
        let metadata = crate::pack::Metadata::read(&db).unwrap();
        assert_eq!(metadata.title, "Old pack");
        assert_eq!(metadata.creator.as_deref(), Some("Author"));
        assert_eq!(metadata.description.as_deref(), Some("Description"));
        assert_eq!(metadata.version.as_deref(), Some("1.2"));
        assert_eq!(metadata.name, None);
        assert_eq!(
            metadata.recommended_mode,
            Some(crate::pack::RecommendedMode::Timeline)
        );
        for kind in ["sandbox", "timeline"] {
            db.execute("UPDATE pack_metadata SET recommended_mode_kind = ?", [kind])
                .unwrap();
        }
        for kind in ["experience", "invalid", "pack"] {
            assert!(
                db.execute("UPDATE pack_metadata SET recommended_mode_kind = ?", [kind])
                    .is_err()
            );
        }
    }

    #[test]
    fn migrating_current_recommendations_preserves_names_and_icons() {
        use crate::pack::{Metadata, RecommendedMode};

        for recommended_mode in [
            None,
            Some(RecommendedMode::Sandbox),
            Some(RecommendedMode::Timeline),
            Some(RecommendedMode::Pack { id: 7 }),
        ] {
            let mut db = rusqlite::Connection::open_in_memory().unwrap();
            for migration in &MIGRATIONS[..4] {
                db.execute_batch(migration).unwrap();
            }
            db.execute_batch(
                "CREATE TABLE migrations (migration_index INTEGER NOT NULL);
                 INSERT INTO migrations VALUES (4);",
            )
            .unwrap();
            let metadata = Metadata {
                name: Some(crate::slug::Slug::parse("author.pack").unwrap()),
                title: "Pack".into(),
                recommended_mode,
                ..Default::default()
            };
            metadata.insert(&db).unwrap();
            db.execute("UPDATE pack_metadata SET icon = x'010203'", [])
                .unwrap();

            migrate(&mut db).unwrap();
            assert_eq!(Metadata::read(&db).unwrap(), metadata);
            assert_eq!(crate::pack::index_icon(&db).unwrap(), Some(vec![1, 2, 3]));
        }
    }

    #[test]
    fn migrate_creates_the_expected_schema() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();

        migrate(&mut db).unwrap();

        let mut columns = db.prepare("PRAGMA table_info(media)").unwrap();
        let columns = columns
            .query_map([], |row| {
                Ok((row.get::<_, String>(1)?, row.get::<_, bool>(3)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(!columns.iter().any(|(name, _)| name == "path"));
        assert!(
            columns
                .iter()
                .any(|(name, not_null)| name == "offset" && *not_null)
        );
        assert!(
            columns
                .iter()
                .any(|(name, not_null)| name == "length" && *not_null)
        );
        // Against the ledger's own length rather than a literal, so adding a migration doesn't
        // need this test edited to keep passing.
        assert_eq!(
            db.query_row("SELECT migration_index FROM migrations", [], |row| row
                .get::<_, usize>(0))
                .unwrap(),
            MIGRATIONS.len()
        );
        assert!(
            db.pragma_query_value(None, "foreign_keys", |row| row.get::<_, bool>(0))
                .unwrap()
        );
    }

    #[test]
    fn migrating_an_already_current_database_leaves_its_rows_alone() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        migrate(&mut db).unwrap();

        db.execute(
            "INSERT INTO media (file_name, file_type, offset, length, hash)
             VALUES ('file.mp3', 'audio', 12, 34, x'01')",
            [],
        )
        .unwrap();
        db.execute("INSERT INTO tags(name) VALUES ('tag')", [])
            .unwrap();
        db.execute("INSERT INTO media_tags VALUES (1, 1)", [])
            .unwrap();

        migrate(&mut db).unwrap();

        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM media_tags", [], |row| row
                .get::<_, u64>(0))
                .unwrap(),
            1
        );
    }
}
