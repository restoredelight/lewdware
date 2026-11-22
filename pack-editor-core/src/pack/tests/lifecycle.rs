//! The Shell and lifecycle track's model: metadata and mode edits through `Session`, import
//! pipelines driven through `Imports`, the progress readout, and Edgeware drafts.

use std::io::Write as _;
use std::sync::{Arc, Mutex as StdMutex};

use shared::encode::HardwareEncoder;
use shared::pack::RecommendedMode;

use super::*;
use crate::changes::Scope;
use crate::events::ImportEvent;
use crate::pack::ops::lifecycle::MetadataField;
use crate::session::lifecycle::{create_from_edgeware, media_paths, ImportProgress, Imports};
use crate::session::Session;

const SANDBOX: &[u8] = include_bytes!("../../../../default-modes/sandbox/build/Sandbox.lwmode");

async fn open_session(dir: &tempfile::TempDir) -> Session {
    let pack = new_test_pack(&dir.path().join("test.lwpack"), dir.path(), "Test").await;
    blocking::unblock(move || Session::open(pack))
        .await
        .unwrap()
}

/// Runs `blocking` (a `Session` write) off the async test's worker, as the UI thread would.
async fn on_ui<T: Send + 'static>(
    session: Session,
    write: impl FnOnce(&mut Session) -> T + Send + 'static,
) -> (Session, T) {
    blocking::unblock(move || {
        let mut session = session;
        let value = write(&mut session);
        (session, value)
    })
    .await
}

// ── Metadata ────────────────────────────────────────────────────────────────────────────────

#[test]
fn renaming_the_pack_updates_the_cached_name_and_undoes() {
    smol::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let session = open_session(&dir).await;

        let (session, applied) = on_ui(session, |s| {
            s.set_metadata(MetadataField::Title("  Renamed  ".into()))
        })
        .await;
        let applied = applied.unwrap();
        assert!(applied.value);
        assert!(applied.changes.scopes.contains(Scope::Metadata));
        assert_eq!(applied.history.undo_label.as_deref(), Some("Rename pack"));
        assert_eq!(session.pack().title(), "Renamed");
        assert_eq!(session.metadata().title, "Renamed");
        assert!(!session.pack().is_saved());

        let (session, undone) = on_ui(session, |s| s.undo()).await;
        undone.unwrap();
        assert_eq!(session.pack().title(), "Test");
    })
}

#[test]
fn the_name_is_validated_and_its_change_undoes() {
    smol::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let mut session = open_session(&dir).await;

        for bad in ["Has Capitals", "a..b", "lewdware.mine", ""] {
            let (back, result) = on_ui(session, move |s| {
                s.set_metadata(MetadataField::Name(bad.into()))
            })
            .await;
            assert!(result.is_err(), "{bad:?} was accepted");
            session = back;
        }
        assert_eq!(session.pack().name(), None);

        let (session, applied) = on_ui(session, |s| {
            s.set_metadata(MetadataField::Name(" me.my-pack ".into()))
        })
        .await;
        let applied = applied.unwrap();
        assert!(applied.changes.scopes.contains(Scope::Metadata));
        assert_eq!(
            session.pack().name().as_ref().map(|name| name.as_str()),
            Some("me.my-pack")
        );

        let (session, _) = on_ui(session, |s| s.undo().unwrap()).await;
        assert_eq!(session.pack().name(), None);
    })
}

/// The name is set once, at the first save, and an undo of an edit made before it doesn't take it
/// away: it's derived once and never again.
#[test]
fn the_first_save_names_the_pack_and_undo_keeps_the_name() {
    smol::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let session = open_session(&dir).await;
        let (session, _) = on_ui(session, |s| {
            s.set_metadata(MetadataField::Creator(Some("Some One".into())))
                .unwrap()
        })
        .await;
        session.pack().save().await.unwrap();
        let name = session.pack().name().expect("named at the first save");
        assert_eq!(name.as_str(), "some-one.test");

        let (session, _) = on_ui(session, |s| s.undo().unwrap()).await;
        assert_eq!(session.metadata().creator, None);
        assert_eq!(session.pack().name(), Some(name.clone()));
        session.pack().save().await.unwrap();
        assert_eq!(session.pack().name(), Some(name), "never derived again");
    })
}

#[test]
fn a_blank_name_is_refused_and_changes_nothing() {
    smol::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let session = open_session(&dir).await;
        let (session, result) = on_ui(session, |s| {
            s.set_metadata(MetadataField::Title("   ".into()))
        })
        .await;
        assert!(result.is_err());
        assert_eq!(session.pack().title(), "Test");
        assert!(!session.history().can_undo);
    })
}

#[test]
fn optional_fields_trim_and_blank_clears() {
    smol::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let session = open_session(&dir).await;
        let (session, _) = on_ui(session, |s| {
            s.set_metadata(MetadataField::Creator(Some(" Someone ".into())))
                .unwrap();
            s.set_metadata(MetadataField::Description(Some(
                "Line one\nLine two\n".into(),
            )))
            .unwrap();
            s.set_metadata(MetadataField::Version(Some("1.0".into())))
                .unwrap();
        })
        .await;
        let metadata = session.metadata();
        assert_eq!(metadata.creator.as_deref(), Some("Someone"));
        assert_eq!(metadata.description.as_deref(), Some("Line one\nLine two"));
        assert_eq!(metadata.version.as_deref(), Some("1.0"));

        let (session, applied) = on_ui(session, |s| {
            s.set_metadata(MetadataField::Creator(Some("   ".into())))
        })
        .await;
        assert!(applied.unwrap().value);
        assert_eq!(session.metadata().creator, None);
    })
}

#[test]
fn setting_the_same_value_records_nothing() {
    smol::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let session = open_session(&dir).await;
        let (session, applied) = on_ui(session, |s| {
            s.set_metadata(MetadataField::Title("Test".into()))
        })
        .await;
        let applied = applied.unwrap();
        assert!(!applied.value);
        assert!(applied.changes.is_empty());
        assert!(!session.history().can_undo);
    })
}

// ── Modes ───────────────────────────────────────────────────────────────────────────────────

#[test]
fn adding_a_mode_describes_it_and_refuses_duplicates() {
    smol::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let session = open_session(&dir).await;
        let mode = test_mode("me.mode", "Mode", "1");
        let (session, added) = on_ui(session, {
            let mode = mode.clone();
            move |s| s.add_mode(mode)
        })
        .await;
        let added = added.unwrap();
        assert!(added.changes.scopes.contains(Scope::Modes));
        assert_eq!(added.value.mode.size, mode.len() as u64);
        assert_eq!(added.value.replaced, None);
        assert!(added
            .history
            .undo_label
            .as_deref()
            .is_some_and(|label| label.starts_with("Add mode")));
        assert_eq!(session.modes().unwrap(), vec![added.value.mode.clone()]);

        let (session, again) = on_ui(session, move |s| s.add_mode(mode)).await;
        assert!(again
            .unwrap_err()
            .to_string()
            .contains("already in this pack"));
        let (session, junk) = on_ui(session, |s| s.add_mode(b"not a mode".to_vec())).await;
        assert!(junk.is_err());
        assert_eq!(session.modes().unwrap().len(), 1);
    })
}

/// A mode with the id of one the pack has is a new version of it: it takes that mode's place
/// (and row, so a recommendation of it holds), rather than sitting beside it.
#[test]
fn adding_a_mode_with_an_existing_id_replaces_it() {
    smol::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let session = open_session(&dir).await;
        let (session, first) =
            on_ui(session, |s| s.add_mode(test_mode("me.mode", "Mode", "1"))).await;
        let first = first.unwrap().value.mode;
        let (session, second) =
            on_ui(session, |s| s.add_mode(test_mode("me.mode", "Mode", "2"))).await;
        let second = second.unwrap();
        assert_eq!(second.value.replaced.as_ref(), Some(&first));
        assert_eq!(second.value.mode.id, first.id);
        assert!(second
            .history
            .undo_label
            .as_deref()
            .is_some_and(|label| label.starts_with("Update mode")));
        let modes = session.modes().unwrap();
        assert_eq!(modes.len(), 1);
        assert_eq!(modes[0].version.as_deref(), Some("2"));

        let (session, _) = on_ui(session, |s| s.undo().unwrap()).await;
        assert_eq!(session.modes().unwrap(), vec![first]);
    })
}

#[test]
fn a_mode_with_a_reserved_id_is_refused() {
    smol::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let session = open_session(&dir).await;
        let (session, added) = on_ui(session, |s| s.add_mode(SANDBOX.to_vec())).await;
        assert!(added.unwrap_err().to_string().contains("kept for Lewdware"));
        assert!(session.modes().unwrap().is_empty());
    })
}

#[test]
fn removing_the_recommended_mode_clears_the_recommendation_in_one_step() {
    smol::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let session = open_session(&dir).await;
        let (session, (sandbox, timeline)) = on_ui(session, |s| {
            let sandbox = s
                .add_mode(test_mode("me.one", "One", "1"))
                .unwrap()
                .value
                .mode;
            let timeline = s
                .add_mode(test_mode("me.two", "Two", "1"))
                .unwrap()
                .value
                .mode;
            s.set_metadata(MetadataField::RecommendedMode(Some(
                RecommendedMode::Pack { id: sandbox.id },
            )))
            .unwrap();
            (sandbox, timeline)
        })
        .await;

        // Removing a different mode leaves the recommendation alone.
        let (session, _) = on_ui(session, move |s| s.remove_mode(timeline.id).unwrap()).await;
        assert_eq!(
            session.metadata().recommended_mode,
            Some(RecommendedMode::Pack { id: sandbox.id })
        );

        let (session, removed) = on_ui(session, move |s| s.remove_mode(sandbox.id)).await;
        let removed = removed.unwrap();
        assert!(removed.changes.scopes.contains(Scope::Modes));
        assert!(removed.changes.scopes.contains(Scope::Metadata));
        assert_eq!(session.metadata().recommended_mode, None);
        assert!(session.modes().unwrap().is_empty());

        let (session, _) = on_ui(session, |s| s.undo().unwrap()).await;
        assert_eq!(session.modes().unwrap().len(), 1);
        assert_eq!(
            session.metadata().recommended_mode,
            Some(RecommendedMode::Pack { id: sandbox.id })
        );
    })
}

#[test]
fn removing_a_missing_mode_fails() {
    smol::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let session = open_session(&dir).await;
        let (_, result) = on_ui(session, |s| s.remove_mode(42)).await;
        assert!(result.is_err());
    })
}

// ── Import progress ─────────────────────────────────────────────────────────────────────────

fn error(path: &str) -> ImportEvent {
    ImportEvent::Error(crate::encode::UploadErrorPayload::new(
        Path::new(path),
        "bad",
    ))
}

#[test]
fn a_clean_import_is_finished_cleanly_only_once_every_batch_is_done() {
    let mut progress = ImportProgress::default();
    assert!(!progress.finished_cleanly(), "nothing ever ran");
    progress.apply(&ImportEvent::Start { total: 1 });
    progress.apply(&ImportEvent::FileDone);
    assert!(!progress.finished_cleanly(), "still running");
    progress.apply(&ImportEvent::Done);
    assert!(progress.finished_cleanly());
    // A new batch during the linger takes over.
    progress.apply(&ImportEvent::Start { total: 1 });
    assert!(!progress.finished_cleanly());
    progress.apply(&ImportEvent::Skipped("a".into()));
    progress.apply(&ImportEvent::Done);
    assert!(!progress.finished_cleanly(), "a skip is a report to read");
}

#[test]
fn progress_spans_overlapping_batches_and_resets_after() {
    let mut progress = ImportProgress::default();
    progress.apply(&ImportEvent::Start { total: 2 });
    progress.apply(&ImportEvent::FileDone);
    progress.apply(&ImportEvent::Start { total: 3 });
    assert!(progress.running());
    assert_eq!((progress.done, progress.total), (1, 5));
    progress.apply(&ImportEvent::Skipped("a".into()));
    progress.apply(&error("/b.png"));
    for _ in 0..4 {
        progress.apply(&ImportEvent::FileDone);
    }
    progress.apply(&ImportEvent::Done);
    assert!(progress.running());
    progress.apply(&ImportEvent::Done);
    assert!(!progress.running());
    assert_eq!(progress.fraction(), 1.0);
    assert!(progress.has_report());

    // A new import starts counting afresh, but errors stay until dismissed.
    progress.apply(&ImportEvent::Start { total: 1 });
    assert_eq!((progress.done, progress.total, progress.skipped), (0, 1, 0));
    assert_eq!(progress.errors.len(), 1);
    // A stray Done never goes negative.
    progress.apply(&ImportEvent::Done);
    progress.apply(&ImportEvent::Done);
    assert_eq!(progress.batches, 0);
}

// ── Running imports ─────────────────────────────────────────────────────────────────────────

fn recorder() -> (crate::events::Events, Arc<StdMutex<Vec<ImportEvent>>>) {
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let sink = seen.clone();
    (
        Arc::new(move |event| sink.lock().unwrap().push(event)),
        seen,
    )
}

#[test]
fn a_batch_reports_skips_and_failures_and_always_finishes() {
    smol::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let pack = new_test_pack(&dir.path().join("test.lwpack"), dir.path(), "Test").await;
        insert_staged_audio(&pack, b"already here").await;
        let imports = Imports::new(pack.clone());

        // A copy of a file the pack has (skipped without encoding), and a path that's gone.
        let duplicate = dir.path().join("copy.opus");
        std::fs::write(&duplicate, b"already here").unwrap();
        let missing = dir.path().join("missing.png");

        let (events, seen) = recorder();
        imports
            .files(
                vec![duplicate, missing],
                events,
                HardwareEncoder::SoftwareFallback,
            )
            .await;

        let seen = seen.lock().unwrap().clone();
        assert!(matches!(
            seen.first(),
            Some(ImportEvent::Start { total: 2 })
        ));
        assert!(matches!(seen.last(), Some(ImportEvent::Done)));
        let mut progress = ImportProgress::default();
        for event in &seen {
            progress.apply(event);
        }
        assert!(!progress.running());
        assert_eq!(
            (progress.done, progress.skipped, progress.errors.len()),
            (2, 1, 1)
        );
        assert_eq!(progress.errors[0].file_name, "missing.png");

        // The session folds the same events in without complaint.
        let mut session = blocking::unblock(move || Session::open(pack))
            .await
            .unwrap();
        for event in &seen {
            session.import_event(event).unwrap();
        }
        assert_eq!(session.media().len(), 1);
    })
}

#[test]
fn a_closed_importer_imports_nothing() {
    smol::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let pack = new_test_pack(&dir.path().join("test.lwpack"), dir.path(), "Test").await;
        let imports = Imports::new(pack.clone());
        imports.close().await;

        let file = dir.path().join("new.opus");
        std::fs::write(&file, b"new").unwrap();
        let (events, seen) = recorder();
        imports
            .files(vec![file], events, HardwareEncoder::SoftwareFallback)
            .await;
        let seen = seen.lock().unwrap().clone();
        assert!(matches!(
            seen.as_slice(),
            [ImportEvent::Start { .. }, ImportEvent::Done]
        ));
        let connection = pack.connection().unwrap();
        assert!(crate::pack::read_files(&connection, None)
            .unwrap()
            .is_empty());
    })
}

#[test]
fn stopping_waits_for_a_running_batch() {
    smol::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let pack = new_test_pack(&dir.path().join("test.lwpack"), dir.path(), "Test").await;
        let imports = Imports::new(pack);
        let held = imports.exclusive().await;
        let stop = smol::spawn(imports.stop());
        smol::Timer::after(std::time::Duration::from_millis(50)).await;
        assert!(!stop.is_finished());
        drop(held);
        timeout(std::time::Duration::from_secs(5), stop)
            .await
            .unwrap();
    })
}

/// A draft's first save and Save As reopen the pack at the new file. A running import isn't made
/// to finish first: its files after the save go into the saved copy, as an undo step of their
/// own there, and none are lost or land in the old pack.
#[test]
fn save_as_hands_a_running_import_over() {
    smol::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let pack = new_test_pack(&dir.path().join("old.lwpack"), dir.path(), "Test").await;
        hand_over_while_saving(pack, &dir).await;
    })
}

/// The draft's folder, where the import stages its encodes, goes once the draft is dropped.
#[test]
fn a_drafts_first_save_hands_a_running_import_over() {
    smol::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let pack = Arc::new(
            MediaPack::new_unsaved(dir.path(), "Test", None)
                .await
                .unwrap(),
        );
        hand_over_while_saving(pack, &dir).await;
    })
}

async fn hand_over_while_saving(pack: Arc<MediaPack>, dir: &tempfile::TempDir) {
    {
        let imports = Imports::new(pack.clone());
        let count = 16;
        let files: Vec<_> = (0..count)
            .map(|index| {
                let path = dir.path().join(format!("{index}.webp"));
                let shade = (index * 15) as u8;
                image::RgbImage::from_pixel(64, 48, image::Rgb([shade, 255 - shade, 90]))
                    .save(&path)
                    .unwrap();
                path
            })
            .collect();

        let (events, seen) = recorder();
        let run = smol::spawn(imports.files(files, events, HardwareEncoder::SoftwareFallback));
        // Saved once the first file is in, so the rest land after the save.
        timeout(std::time::Duration::from_secs(60), async {
            while !seen
                .lock()
                .unwrap()
                .iter()
                .any(|event| matches!(event, ImportEvent::Added(_)))
            {
                smol::Timer::after(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the first file never landed");
        let mut held = imports.hold().await;
        let in_before = crate::pack::read_files(&pack.connection().unwrap(), None)
            .unwrap()
            .len();
        let saved = pack
            .save_as(&dir.path().join("new.lwpack"), |_, _| {})
            .await
            .unwrap()
            .expect("a new file");
        let saved = Arc::new(saved);
        held.retarget(saved.clone());
        drop(held);
        // As the editor does: a saved pack is discarded, and either is dropped.
        if !pack.is_untitled() {
            pack.close_and_discard().await;
        }
        drop(pack);
        timeout(std::time::Duration::from_secs(120), run)
            .await
            .expect("the import never finished");

        let seen = seen.lock().unwrap().clone();
        let errors: Vec<_> = seen
            .iter()
            .filter_map(|event| match event {
                ImportEvent::Error(error) => Some(error.error.clone()),
                _ => None,
            })
            .collect();
        assert!(errors.is_empty(), "{errors:?}");
        let added = seen
            .iter()
            .filter(|event| matches!(event, ImportEvent::Added(_)))
            .count();
        assert_eq!(added, count);
        let files = crate::pack::read_files(&saved.connection().unwrap(), None).unwrap();
        assert_eq!(files.len(), count);
        // Each one readable from the saved pack, not just listed.
        for file in &files {
            assert!(!read_back(&saved, file.id).await.is_empty());
        }
        if in_before < count {
            let session = blocking::unblock(move || Session::open(saved))
                .await
                .unwrap();
            assert!(
                session.history().can_undo,
                "the files after the save are an undo step in the saved pack"
            );
        }
    }
}

#[test]
fn media_paths_walks_folders_and_drops_everything_else() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("set/inner");
    std::fs::create_dir_all(&nested).unwrap();
    for name in [
        "set/a.png",
        "set/inner/b.mp4",
        "set/.DS_Store",
        "set/notes.txt",
    ] {
        std::fs::write(dir.path().join(name), b"x").unwrap();
    }
    let loose = dir.path().join("c.mp3");
    std::fs::write(&loose, b"x").unwrap();
    let text = dir.path().join("readme.txt");
    std::fs::write(&text, b"x").unwrap();

    let mut found = media_paths([dir.path().join("set"), loose.clone(), text]);
    found.sort();
    assert_eq!(
        found,
        vec![loose, dir.path().join("set/a.png"), nested.join("b.mp4")]
    );
}

// ── Edgeware ────────────────────────────────────────────────────────────────────────────────

fn edgeware_zip(path: &Path, entries: &[(&str, &[u8])]) {
    let file = std::fs::File::create(path).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    for (name, bytes) in entries {
        zip.start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap();
}

#[test]
fn an_edgeware_zip_becomes_a_named_draft_with_media_waiting() {
    smol::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let source = dir.path().join("pack.zip");
        edgeware_zip(
            &source,
            &[
                (
                    "info.json",
                    br#"{"name": "Converted", "creator": "Someone"}"#,
                ),
                ("img/a.png", b"not really a png"),
                ("img/b.png", b"nor this"),
            ],
        );

        let draft = create_from_edgeware(&source, data.path()).await.unwrap();
        assert!(draft.pack.is_untitled());
        assert_eq!(draft.pack.title(), "Converted");
        assert_eq!(draft.pack.metadata().creator.as_deref(), Some("Someone"));
        assert_eq!(draft.media.len(), 2);
        // Seeding the draft isn't an edit to undo.
        let session = blocking::unblock(move || Session::open(Arc::new(draft.pack)))
            .await
            .unwrap();
        assert!(!session.history().can_undo);
    })
}

/// A one-picture `.ico` of `size`×`size`, as a 32-bit BMP (with the AND mask ICO wants).
fn ico(size: u32) -> Vec<u8> {
    let pixels = size * size * 4;
    let mask = size.div_ceil(32) * 4 * size;
    let dib_len = 40 + pixels + mask;
    let mut out = Vec::new();
    out.extend_from_slice(&[0, 0, 1, 0, 1, 0]);
    let byte = |n: u32| if n >= 256 { 0 } else { n as u8 };
    out.extend_from_slice(&[byte(size), byte(size), 0, 0, 1, 0, 32, 0]);
    out.extend_from_slice(&dib_len.to_le_bytes());
    out.extend_from_slice(&22u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(size as i32).to_le_bytes());
    out.extend_from_slice(&(2 * size as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&[0; 24]);
    for i in 0..size * size {
        out.extend_from_slice(&[(i % 251) as u8, 80, 200, 255]);
    }
    out.extend(std::iter::repeat_n(0, mask as usize));
    out
}

#[test]
fn an_edgeware_icon_becomes_the_pack_icon_unless_it_is_tiny_or_unreadable() {
    smol::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let info: (&str, &[u8]) = ("info.json", br#"{"name": "Iconic"}"#);
        let draft_icon = |ico: Vec<u8>| {
            let (dir, data) = (dir.path().to_path_buf(), data.path().to_path_buf());
            async move {
                let source = dir.join("pack.zip");
                edgeware_zip(&source, &[info, ("icon.ico", &ico), ("img/a.png", b"x")]);
                let draft = create_from_edgeware(&source, &data).await.unwrap();
                let warned = !draft.warnings.is_empty();
                let session = blocking::unblock(move || Session::open(Arc::new(draft.pack)))
                    .await
                    .unwrap();
                assert!(
                    !session.history().can_undo,
                    "the icon isn't an edit to undo"
                );
                (session.icon().unwrap(), warned)
            }
        };

        let (icon, _) = draft_icon(ico(64)).await;
        let icon = icon.expect("a 64px icon is kept");
        assert!(shared::pack::is_webp(&icon));
        let decoded = image::load_from_memory(&icon).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (64, 64));

        assert_eq!(
            draft_icon(ico(16)).await,
            (None, false),
            "too small to keep"
        );
        let (icon, warned) = draft_icon(b"not an icon".to_vec()).await;
        assert_eq!(icon, None);
        assert!(warned, "an unreadable icon is a warning");
    })
}

#[test]
fn a_zip_that_isnt_a_pack_leaves_no_draft() {
    smol::block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let source = dir.path().join("other.zip");
        edgeware_zip(&source, &[("readme.md", b"hello")]);

        assert!(create_from_edgeware(&source, data.path()).await.is_err());
        assert!(
            create_from_edgeware(&dir.path().join("nothing.zip"), data.path())
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_dir(data.path()).unwrap().count(), 0);
    })
}
