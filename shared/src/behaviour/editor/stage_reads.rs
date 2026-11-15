//! Small reads about one stage that the editor's actions plan with.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

/// Every file this stage names in a slot of its own: its scenery.
///
/// What a removal deliberately lets go of — a file that was only ever this stage's wallpaper leaves
/// with it, exactly as the slot's own Remove does. Derived here rather than sent by the caller so
/// that the list is the one the pack actually holds at the moment of the write.
pub fn stage_scenery(conn: &Connection, id: &str) -> Result<Vec<u64>> {
    let stage_media: Option<(Option<u64>, Option<u64>)> = conn
        .query_row(
            "SELECT wallpaper, audio FROM behaviour_stage WHERE id = ?1",
            params![id],
            |row| Ok((row.get("wallpaper")?, row.get("audio")?)),
        )
        .optional()?;
    let Some((wallpaper, audio)) = stage_media else {
        return Ok(Vec::new());
    };
    let (entry_splash, entry_sound, prompt_sound): (Option<u64>, Option<u64>, Option<u64>) = conn
        .query_row(
        "SELECT entry_splash_media, entry_sound_media, prompt_sound_media
             FROM behaviour_stage WHERE id = ?1",
        params![id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    Ok([wallpaper, audio, entry_splash, entry_sound, prompt_sound]
        .into_iter()
        .flatten()
        .collect())
}

/// One stage's label, without reading the rest of it.
pub fn read_one_stage_label(conn: &Connection, id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT label FROM behaviour_stage WHERE id = ?1",
            params![id],
            |row| row.get::<_, String>(0),
        )
        .optional()?)
}

/// The background track this stage names, if it names one rather than picking at random.
pub fn stage_audio(conn: &Connection, id: &str) -> Result<Option<u64>> {
    Ok(conn
        .query_row(
            "SELECT audio FROM behaviour_stage WHERE id = ?1",
            params![id],
            |row| row.get::<_, Option<u64>>(0),
        )
        .optional()?
        .flatten())
}
