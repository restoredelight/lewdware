//! Behaviour-document edits: media slots, stages, captions, and what they retire.

use shared::behaviour::{
    Behaviour, Caption, ContentGroup, ContentSelection, EndStrategy, EventSchedule, Events,
    Interval, Stage, StageEnd, Timeline, Transition, WebLink,
};
use tempfile::tempdir;

use super::*;
use rusqlite::Transaction;
use shared::behaviour::editor as behaviour_editor;
use shared::behaviour::MediaSlot;
use shared::encode::EncodedFile;

/// Importing a file into a slot is one action to the author, so it has to be one undo step --
/// not "import a file" followed by "set the wallpaper". The import half can't be a changeset
/// (undo soft-deletes the media so its bytes survive for redo), so the slot write rides on
/// the same entry instead; this checks both halves really do move together, in both
/// directions.
/// A caption with nothing else said about it, which is all these tests need one to be.
fn caption(text: &str) -> Caption {
    Caption {
        id: 0,
        text: text.to_string(),
        tags: vec![],
    }
}

/// Conversion creates a new draft rather than editing an existing one. Its initial document,
/// metadata, media, and delayed scenery references therefore establish the baseline from which
/// later author edits are undoable; none of the converted pieces should themselves appear in
/// history.
#[test]
fn conversion_initialization_does_not_occupy_undo_history() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(
            &tmp.path().join("converted.lwpack"),
            data_dir.path(),
            "Initial",
        )
        .await;

        let mut converted = Behaviour::default();
        converted
            .content
            .captions
            .push(caption("converted caption"));
        converted.content.captions[0].id = 1;
        let metadata = Metadata {
            title: "Converted pack".to_string(),
            description: Some("Converted description".to_string()),
            ..Metadata::default()
        };
        pack.initialize_from_conversion(converted.clone(), metadata.clone())
            .await
            .unwrap();

        let bytes = b"converted scenery";
        let staged = pack.dir.join("converted.opus");
        async_fs::write(&staged, bytes).await.unwrap();
        let media = pack
            .add_file_to_import(
                EncodedFile {
                    info: FileInfo::Audio { duration: 1.0 },
                    thumbnail: None,
                    path: staged,
                    artists: vec![],
                    source_url: None,
                },
                Path::new("converted.png"),
                blake3::hash(bytes),
                None,
            )
            .await
            .unwrap()
            .unwrap();
        pack.fill_empty_slots_from_conversion(vec![MediaSlot::Wallpaper], media.file().id)
            .await
            .unwrap();

        let status = pack.history_status().await.unwrap();
        assert!(!status.can_undo);
        assert!(!status.can_redo);
        assert_eq!(pack.metadata(), metadata);
        let initialized = read_pack_behaviour(&pack).await;
        assert_eq!(initialized.content.captions, converted.content.captions);
        assert_eq!(initialized.content.wallpaper, Some(media.file().id));

        let mut edited = initialized.clone();
        edited.content.captions.push(caption("author edit"));
        pack.replace_behaviour(edited, "Edit captions".to_string())
            .unwrap();
        assert!(pack.history_status().await.unwrap().can_undo);

        pack.session().undo().unwrap();
        let restored = read_pack_behaviour(&pack).await;
        assert_eq!(restored.content.captions, converted.content.captions);
        assert_eq!(restored.content.wallpaper, Some(media.file().id));
        assert_eq!(pack.get_files().await.unwrap()[0].id, media.file().id);
    })
}

#[test]
fn importing_into_a_slot_undoes_and_redoes_as_one_step() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(&tmp.path().join("fold.lwpack"), data_dir.path(), "Fold").await;

        let bytes = b"scenery bytes";
        let staged = pack.dir.join("wallpaper.opus");
        async_fs::write(&staged, bytes).await.unwrap();
        let history_id = pack.begin_media_import().await.unwrap();
        let media = pack
            .add_file_to_import(
                EncodedFile {
                    info: FileInfo::Audio { duration: 1.0 },
                    thumbnail: None,
                    path: staged.clone(),
                    artists: vec![],
                    source_url: None,
                },
                Path::new("wallpaper.png"),
                blake3::hash(bytes),
                Some(history_id),
            )
            .await
            .unwrap()
            .unwrap();
        let id = media.file().id;
        pack.fill_media_slot_during_import(MediaSlot::Wallpaper, id, history_id, true)
            .await
            .unwrap();
        let status = pack
            .finish_media_import(history_id, Some("Set wallpaper".to_string()))
            .await
            .unwrap();

        assert_eq!(status.undo_label.as_deref(), Some("Set wallpaper"));
        assert!(status.can_undo);
        let stored = || async { pack.get_behaviour().await.unwrap() };
        assert_eq!(stored().await.content.wallpaper, Some(id));

        // One undo takes the slot *and* the file -- and leaves the bytes in the pack, so redo can
        // bring them back (the reason the import half stays a visibility entry).
        pack.session().undo().unwrap();
        assert!(pack.get_files().await.unwrap().is_empty());
        assert_eq!(stored().await.content.wallpaper, None);
        assert!(!staged.exists());
        assert!(!pack.history_status().await.unwrap().can_undo);

        pack.session().redo().unwrap();
        assert_eq!(pack.get_files().await.unwrap()[0].id, id);
        assert_eq!(stored().await.content.wallpaper, Some(id));
        assert_eq!(
            pack.get_tags(id).await.unwrap(),
            vec![tags::EXPLICIT_ONLY_TAG]
        );
    })
}

/// The same fold when the file was already in the pack: nothing new to make visible, but the
/// slot write is still a real edit and must not be discarded as an empty import.
#[test]
fn filling_a_slot_from_an_existing_file_is_still_one_undoable_step() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(&tmp.path().join("dup.lwpack"), data_dir.path(), "Dup").await;
        let existing = insert_staged_audio(&pack, b"already here").await;

        let history_id = pack.begin_media_import().await.unwrap();
        pack.fill_media_slot_during_import(MediaSlot::Splash, existing, history_id, false)
            .await
            .unwrap();
        let status = pack
            .finish_media_import(history_id, Some("Set splash".to_string()))
            .await
            .unwrap();

        assert_eq!(status.undo_label.as_deref(), Some("Set splash"));
        let stored = || async { pack.get_behaviour().await.unwrap() };
        assert!(stored().await.content.splash.is_some());

        pack.session().undo().unwrap();
        assert_eq!(stored().await.content.splash, None);
        // The file was never this import's to remove -- it was already in the pack.
        assert!(pack
            .get_files()
            .await
            .unwrap()
            .iter()
            .any(|f| f.id == existing));

        pack.session().redo().unwrap();
        assert!(stored().await.content.splash.is_some());
    })
}

/// The lifecycle rule: a file that exists only to be scenery leaves when its slot does, and a
/// file that is also real content doesn't.
#[test]
fn clearing_a_slot_deletes_scenery_but_keeps_real_content() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(&tmp.path().join("slots.lwpack"), data_dir.path(), "Slots").await;

        // Filled from the slot, so it carries the marker: only ever scenery.
        let scenery = insert_staged_audio(&pack, b"scenery").await;
        pack.fill_media_slot(MediaSlot::Wallpaper, scenery, true)
            .unwrap();
        let behaviour = pack.get_behaviour().await.unwrap();
        let slot_media = behaviour.content.wallpaper.unwrap();
        assert!(pack.get_tags(scenery).await.unwrap() == vec![tags::EXPLICIT_ONLY_TAG]);

        let deleted = pack
            .session()
            .clear_media_slot(&MediaSlot::Wallpaper)
            .unwrap()
            .value;
        let behaviour = pack.get_behaviour().await.unwrap();
        assert_eq!(behaviour.content.wallpaper, None);
        assert_eq!(deleted, Some(scenery));
        assert!(!pack
            .get_files()
            .await
            .unwrap()
            .iter()
            .any(|f| f.id == scenery));

        // Same again with media that already belonged to the pack: selecting it explicitly does
        // not change its pool membership, so it remains real content when the slot is cleared.
        let content = insert_staged_audio(&pack, b"content").await;
        pack.fill_media_slot(MediaSlot::Splash, content, false)
            .unwrap();
        assert!(pack.get_tags(content).await.unwrap().is_empty());

        let deleted = pack
            .session()
            .clear_media_slot(&MediaSlot::Splash)
            .unwrap()
            .value;
        let behaviour = pack.get_behaviour().await.unwrap();
        assert_eq!(behaviour.content.splash, None);
        assert_eq!(deleted, None);
        assert!(pack
            .get_files()
            .await
            .unwrap()
            .iter()
            .any(|f| f.id == content));
        assert_eq!(slot_media, scenery);
    })
}

/// The same rule for the other way a slot lets go of a file. Replacing a wallpaper is far more
/// common than clearing one, and leaving the old file behind would put it in the pack marked
/// out of popups and referenced by nothing -- invisible in Popups, absent from every slot and
/// pool, and explicable only in All media.
#[test]
fn replacing_a_slot_deletes_the_scenery_it_displaced() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(
            &tmp.path().join("replace.lwpack"),
            data_dir.path(),
            "Replace",
        )
        .await;

        let first = insert_staged_audio(&pack, b"first wallpaper").await;
        pack.fill_media_slot(MediaSlot::Wallpaper, first, true)
            .unwrap();

        let second = insert_staged_audio(&pack, b"second wallpaper").await;
        let deleted = pack
            .fill_media_slot(MediaSlot::Wallpaper, second, true)
            .unwrap();
        let behaviour = pack.get_behaviour().await.unwrap();

        assert_eq!(
            deleted,
            Some(first),
            "the displaced scenery left with the slot"
        );
        assert!(behaviour.content.wallpaper.is_some());
        let files = pack.get_files().await.unwrap();
        assert!(!files.iter().any(|f| f.id == first));
        assert!(files.iter().any(|f| f.id == second));

        // Undo puts both halves back: the slot points at the first file again, and the file is
        // there to point at.
        pack.session().undo().unwrap();
        let restored = pack.get_files().await.unwrap();
        assert!(restored.iter().any(|f| f.id == first));
    })
}

/// ...but only when the displaced file was this slot's alone. A file another slot still names,
/// or one the author has un-marked as real content, is theirs and stays.
#[test]
fn replacing_a_slot_keeps_a_file_something_else_still_wants() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(&tmp.path().join("keep.lwpack"), data_dir.path(), "Keep").await;

        // Wallpaper and splash both point at it; replacing one leaves the other's.
        let shared_file = insert_staged_audio(&pack, b"used twice").await;
        pack.fill_media_slot(MediaSlot::Wallpaper, shared_file, true)
            .unwrap();
        pack.fill_media_slot(MediaSlot::Splash, shared_file, false)
            .unwrap();

        let replacement = insert_staged_audio(&pack, b"new wallpaper").await;
        let deleted = pack
            .fill_media_slot(MediaSlot::Wallpaper, replacement, true)
            .unwrap();
        assert_eq!(deleted, None, "the splash still names it");
        assert!(pack
            .get_files()
            .await
            .unwrap()
            .iter()
            .any(|f| f.id == shared_file));

        // Un-marked media is real content, whatever displaced it.
        let ordinary = insert_staged_audio(&pack, b"real content").await;
        pack.fill_media_slot(MediaSlot::Splash, ordinary, false)
            .unwrap();
        let last = insert_staged_audio(&pack, b"final splash").await;
        let deleted = pack.fill_media_slot(MediaSlot::Splash, last, true).unwrap();
        assert_eq!(
            deleted, None,
            "un-marked media is the author's, not the slot's"
        );
        assert!(pack
            .get_files()
            .await
            .unwrap()
            .iter()
            .any(|f| f.id == ordinary));
    })
}

/// The other half of the lifecycle rule: only the operation that *brought a file in* may call
/// it scenery.
///
/// Picking a wallpaper whose bytes the pack already holds resolves to the existing file (see
/// `AddOutcome::Duplicate`). Marking that file would take ordinary media out of the media grid
/// and, when the slot was later emptied, delete it outright -- losing a file the author
/// imported on purpose, for the crime of also being the wallpaper.
#[test]
fn filling_a_slot_from_media_already_in_the_pack_leaves_it_ordinary_content() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(&tmp.path().join("dedup.lwpack"), data_dir.path(), "Dedup").await;
        let existing = insert_staged_audio(&pack, b"already the author's").await;

        pack.fill_media_slot(MediaSlot::Wallpaper, existing, false)
            .unwrap();
        assert!(
            pack.get_tags(existing).await.unwrap().is_empty(),
            "a file the pack already had is not scenery"
        );

        let deleted = pack
            .session()
            .clear_media_slot(&MediaSlot::Wallpaper)
            .unwrap()
            .value;
        let behaviour = pack.get_behaviour().await.unwrap();
        assert_eq!(behaviour.content.wallpaper, None);
        assert_eq!(deleted, None, "emptying the slot must not delete the file");
        assert!(pack
            .get_files()
            .await
            .unwrap()
            .iter()
            .any(|f| f.id == existing));
    })
}

#[test]
fn audio_role_is_an_undoable_popup_marker() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(
            &tmp.path().join("audio-role.lwpack"),
            data_dir.path(),
            "Audio",
        )
        .await;
        let first = insert_staged_audio(&pack, b"first audio").await;
        let second = insert_staged_audio(&pack, b"second audio").await;

        pack.session()
            .set_popup_audio(&[first, second], true)
            .unwrap();
        assert_eq!(
            pack.get_tags(first).await.unwrap(),
            vec![tags::POPUP_AUDIO_TAG]
        );
        assert_eq!(
            pack.get_tags(second).await.unwrap(),
            vec![tags::POPUP_AUDIO_TAG]
        );
        assert_eq!(
            pack.history_status().await.unwrap().undo_label.as_deref(),
            Some("Move audio to Popup")
        );

        pack.session().undo().unwrap();
        assert!(pack.get_tags(first).await.unwrap().is_empty());
        assert!(pack.get_tags(second).await.unwrap().is_empty());

        pack.session().redo().unwrap();
        pack.session().set_popup_audio(&[first], false).unwrap();
        assert!(pack.get_tags(first).await.unwrap().is_empty());
        assert_eq!(
            pack.get_tags(second).await.unwrap(),
            vec![tags::POPUP_AUDIO_TAG]
        );
    })
}

/// A base wallpaper reused by a timeline stage is Edgeware's ordinary case, so clearing one
/// slot must not delete a file the other still points at.
#[test]
fn clearing_a_slot_keeps_a_file_another_slot_still_references() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack =
            new_test_pack(&tmp.path().join("shared.lwpack"), data_dir.path(), "Shared").await;
        let shared = insert_staged_audio(&pack, b"shared").await;

        let behaviour = Behaviour {
            timeline: Some(Timeline {
                stages: vec![Stage {
                    id: "stage-1".to_string(),
                    label: "Stage 1".to_string(),
                    end: None,
                    content: ContentSelection::default(),
                    events: Events::default(),
                    movement: None,
                    mitosis: None,
                    on_enter: Default::default(),
                    prompt: Default::default(),
                }],
                transitions: vec![],
                label: None,
            }),
            ..Behaviour::default()
        };
        pack.replace_behaviour(behaviour.clone(), "Seed behaviour".to_string())
            .unwrap();

        pack.fill_media_slot(MediaSlot::Wallpaper, shared, true)
            .unwrap();
        pack.fill_media_slot(
            MediaSlot::StageWallpaper {
                stage: "stage-1".to_string(),
            },
            shared,
            false,
        )
        .unwrap();

        let deleted = pack
            .session()
            .clear_media_slot(&MediaSlot::StageWallpaper {
                stage: "stage-1".to_string(),
            })
            .unwrap()
            .value;
        assert_eq!(deleted, None, "the base wallpaper still points at it");
        assert!(read_pack_behaviour(&pack).await.content.wallpaper.is_some());
        assert!(pack
            .get_files()
            .await
            .unwrap()
            .iter()
            .any(|f| f.id == shared));

        // With the last reference gone it is scenery again, and goes.
        let deleted = pack
            .session()
            .clear_media_slot(&MediaSlot::Wallpaper)
            .unwrap()
            .value;
        assert_eq!(deleted, Some(shared));
    })
}

/// The reason behaviour is edited by typed command and not by replacement document.
///
/// The front end holds a copy and edits it as the author types. If it saved by sending that
/// copy, a slot the backend filled in between -- an import finishing, a wallpaper chosen on
/// another tab -- would be gone the moment the debounce fired, because the copy predates it.
/// A patch names only what the author touched, so the two edits compose.
#[test]
fn an_edit_cannot_undo_a_backend_change_it_never_saw() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(&tmp.path().join("race.lwpack"), data_dir.path(), "Race").await;
        let file = insert_staged_audio(&pack, b"wallpaper").await;

        // What the front end is holding: a document with no wallpaper.
        let held = read_pack_behaviour(&pack).await;
        assert_eq!(held.content.wallpaper, None);

        pack.fill_media_slot(MediaSlot::Wallpaper, file, true)
            .unwrap();

        // The author was typing a caption throughout, and the debounce fires now.
        pack.session()
            .edit(BehaviourAction::new(
                "Edit caption",
                |tx: &Transaction<'_>| {
                    behaviour_editor::add_caption(tx, caption("typed"))?;
                    Ok(())
                },
            ))
            .unwrap()
            .value;

        let stored = read_pack_behaviour(&pack).await;
        assert_eq!(stored.content.captions[0].text, "typed");
        assert!(
            stored.content.wallpaper.is_some(),
            "the slot filled while the author was typing has to survive the caption edit"
        );
    })
}

/// An `oninput` that fires without changing anything is not an edit. Recording it would spend
/// one of the hundred entries history keeps and push a real one off the bottom of the list.
#[test]
fn an_edit_that_changes_nothing_records_no_history_entry() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(&tmp.path().join("noop.lwpack"), data_dir.path(), "Noop").await;

        let id = std::sync::Arc::new(std::sync::Mutex::new(0i64));
        let created = id.clone();
        pack.session()
            .edit(BehaviourAction::new(
                "Add caption",
                move |tx: &Transaction<'_>| {
                    *created.lock().unwrap() = behaviour_editor::add_caption(tx, caption("typed"))?;
                    Ok(())
                },
            ))
            .unwrap()
            .value;
        let id = *id.lock().unwrap();

        pack.session()
            .edit(BehaviourAction::new(
                "Edit caption",
                move |tx: &Transaction<'_>| behaviour_editor::set_caption_text(tx, id, "edited"),
            ))
            .unwrap()
            .value;
        let after_real_edit = pack.history_status().await.unwrap();
        assert_eq!(after_real_edit.undo_label.as_deref(), Some("Edit caption"));

        // The same value again: an `oninput` that changed nothing.
        pack.session()
            .edit(BehaviourAction::new(
                "Edit caption",
                move |tx: &Transaction<'_>| behaviour_editor::set_caption_text(tx, id, "edited"),
            ))
            .unwrap()
            .value;
        let after_noop = pack.history_status().await.unwrap();
        assert_eq!(
            after_noop.undo_label, after_real_edit.undo_label,
            "the second write set the same value, so there is nothing to undo past the first"
        );

        // One entry, not two: undoing once takes back the edit, not half of it.
        pack.session().undo().unwrap();
        let behaviour = read_pack_behaviour(&pack).await;
        assert_eq!(behaviour.content.captions[0].text, "typed");

        // And the add is still its own entry underneath.
        pack.session().undo().unwrap();
        assert!(read_pack_behaviour(&pack).await.content.captions.is_empty());
    })
}

/// Popup field edits go through a view, but history records the sparse table changed by its
/// trigger. Undo and redo therefore still restore the logical entry, including its absence.
#[test]
fn a_popup_view_edit_is_undoable() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(
            &tmp.path().join("popup-view.lwpack"),
            data_dir.path(),
            "Popup view",
        )
        .await;
        let media = insert_staged_audio(&pack, b"popup").await;

        pack.session()
            .edit(BehaviourAction::new(
                "Set popup scale",
                move |tx: &Transaction<'_>| {
                    behaviour_editor::set_popup_scale(tx, &[media], Some(2.0))
                },
            ))
            .unwrap()
            .value;
        assert_eq!(
            read_pack_behaviour(&pack).await.content.popups[&media].scale,
            Some(2.0),
        );

        pack.session().undo().unwrap();
        assert!(!read_pack_behaviour(&pack)
            .await
            .content
            .popups
            .contains_key(&media));

        pack.session().redo().unwrap();
        assert_eq!(
            read_pack_behaviour(&pack).await.content.popups[&media].scale,
            Some(2.0),
        );
    })
}

/// Taking a file out of one of two stages that select it by the same tag. The file's tags are the
/// author's and stay exactly as they were; the stage records the exception, and one undo takes it
/// back.
#[test]
fn a_stage_membership_change_is_one_undoable_edit_that_leaves_tags_alone() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(
            &tmp.path().join("membership.lwpack"),
            data_dir.path(),
            "Membership",
        )
        .await;
        let media = insert_staged_audio(&pack, b"member").await;
        pack.add_tags(media, vec!["shared".to_string()])
            .await
            .unwrap();

        let make_stage = |id: &str| Stage {
            id: id.to_string(),
            label: id.to_string(),
            end: None,
            content: ContentSelection {
                tags: Some(vec!["shared".to_string()]),
                ..ContentSelection::default()
            },
            events: Events::default(),
            movement: None,
            mitosis: None,
            on_enter: Default::default(),
            prompt: Default::default(),
        };
        pack.replace_behaviour(
            Behaviour {
                timeline: Some(Timeline {
                    stages: vec![make_stage("leave"), make_stage("keep")],
                    transitions: vec![],
                    label: None,
                }),
                ..Behaviour::default()
            },
            "Seed behaviour".to_string(),
        )
        .unwrap();

        pack.session()
            .set_stage_membership(&[media], "leave", false)
            .unwrap();

        assert_eq!(pack.get_tags(media).await.unwrap(), vec!["shared"]);
        let stages = read_pack_behaviour(&pack).await.timeline.unwrap().stages;
        assert_eq!(stages[0].content.removed, [media]);
        assert!(stages[0].content.exclude.is_empty());
        assert!(
            stages[1].content.removed.is_empty(),
            "the other stage is untouched"
        );

        pack.session().undo().unwrap();
        let stages = read_pack_behaviour(&pack).await.timeline.unwrap().stages;
        assert!(stages[0].content.removed.is_empty());
    })
}

/// The toggle computes its next value from what it last rendered, so a double click can send "on"
/// twice. The second must change nothing and spend no undo entry. And neither creates a tag: the
/// old design minted `stage-peak`, `stage-peak-2`, ... on every round trip.
#[test]
fn restricting_a_stage_twice_is_the_same_as_restricting_it_once() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(
            &tmp.path().join("restrict.lwpack"),
            data_dir.path(),
            "Restrict",
        )
        .await;
        let media = insert_staged_audio(&pack, b"seeded").await;
        let stage = Stage {
            id: "peak".to_string(),
            label: "Peak".to_string(),
            end: None,
            content: ContentSelection::default(),
            events: Events::default(),
            movement: None,
            mitosis: None,
            on_enter: Default::default(),
            prompt: Default::default(),
        };
        pack.replace_behaviour(
            Behaviour {
                timeline: Some(Timeline {
                    stages: vec![stage],
                    transitions: vec![],
                    label: None,
                }),
                ..Behaviour::default()
            },
            "Seed behaviour".to_string(),
        )
        .unwrap();

        pack.session()
            .set_stage_restricts_content("peak", true)
            .unwrap();
        pack.session()
            .set_stage_restricts_content("peak", true)
            .unwrap();

        assert!(pack.get_tags(media).await.unwrap().is_empty());
        let stages = read_pack_behaviour(&pack).await.timeline.unwrap().stages;
        assert_eq!(stages[0].content.tags.as_deref(), Some(&[][..]));

        pack.session().undo().unwrap();
        let stages = read_pack_behaviour(&pack).await.timeline.unwrap().stages;
        assert_eq!(
            stages[0].content.tags, None,
            "one undo should have taken the restriction back off"
        );
    })
}

/// An edit the tables can't take leaves them exactly as they were -- the editor keeps showing
/// what is really stored rather than a half-applied edit.
#[test]
fn a_rejected_edit_leaves_the_document_untouched() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(&tmp.path().join("bad.lwpack"), data_dir.path(), "Bad").await;

        let id = std::sync::Arc::new(std::sync::Mutex::new(0i64));
        let created = id.clone();
        pack.session()
            .edit(BehaviourAction::new(
                "Add caption",
                move |tx: &Transaction<'_>| {
                    *created.lock().unwrap() = behaviour_editor::add_caption(tx, caption("kept"))?;
                    Ok(())
                },
            ))
            .unwrap()
            .value;
        let good = *id.lock().unwrap();

        let error = pack
            .session()
            .edit(BehaviourAction::new(
                "Edit caption",
                move |tx: &Transaction<'_>| {
                    // Both edits are one author action, so the good one must not land on its own.
                    behaviour_editor::set_caption_text(tx, good, "changed")?;
                    behaviour_editor::set_caption_text(tx, good + 999, "no such entry")
                },
            ))
            .unwrap_err();
        assert!(
            error.to_string().contains("no longer in the pack"),
            "unexpected error: {error}"
        );

        let behaviour = read_pack_behaviour(&pack).await;
        assert_eq!(behaviour.content.captions[0].text, "kept");
    })
}

/// Two stages, one wallpaper each. Removing a stage is one author action, so it has to be one
/// undo entry -- the stage *and* the wallpaper that existed only for it going together, and
/// coming back together.
///
/// It used to be two: the front end cleared the slot through `clear_media_slot` and then wrote
/// the shortened timeline, so a single undo gave back a stage with its wallpaper missing --
/// a state the author never created. See `design/behaviour-storage.md`.
#[test]
fn removing_a_stage_retires_its_wallpaper_in_one_undo_entry() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(&tmp.path().join("stage.lwpack"), data_dir.path(), "Stage").await;
        let scenery = insert_staged_audio(&pack, b"stage wallpaper").await;

        let stage = |id: &str| Stage {
            id: id.to_string(),
            label: id.to_string(),
            end: None,
            content: ContentSelection::default(),
            events: Events::default(),
            movement: None,
            mitosis: None,
            on_enter: Default::default(),
            prompt: Default::default(),
        };
        let behaviour = Behaviour {
            timeline: Some(Timeline {
                stages: vec![stage("stage-1"), stage("stage-2")],
                transitions: vec![],
                label: None,
            }),
            ..Behaviour::default()
        };
        pack.replace_behaviour(behaviour.clone(), "Seed behaviour".to_string())
            .unwrap();
        pack.fill_media_slot(
            MediaSlot::StageWallpaper {
                stage: "stage-2".to_string(),
            },
            scenery,
            true,
        )
        .unwrap();

        // What the editor sends: the stage id, and nothing else. Which files leave with it is derived
        // here -- and derived *before* the edit, which is the whole point: `remove_stage` deletes the
        // rows the answer is read from, so a list computed after it would always be empty.
        let edit = pack
            .session()
            .edit(BehaviourAction::planned(
                "Remove stage",
                |tx: &Transaction<'_>| {
                    Ok(Prepared {
                        retiring: behaviour_editor::stage_scenery(tx, "stage-2")?,
                        ..Prepared::default()
                    })
                },
                |tx: &Transaction<'_>, ()| behaviour_editor::remove_stage(tx, "stage-2"),
            ))
            .unwrap()
            .value;

        assert_eq!(edit.deleted_ids, vec![scenery]);
        assert_eq!(
            read_pack_behaviour(&pack)
                .await
                .timeline
                .unwrap()
                .stages
                .len(),
            1
        );
        assert!(!pack
            .get_files()
            .await
            .unwrap()
            .iter()
            .any(|f| f.id == scenery));

        // One entry, not two: undoing once puts the stage *and* its wallpaper back.
        let status = pack.history_status().await.unwrap();
        assert_eq!(status.undo_label.as_deref(), Some("Remove stage"));
        pack.session().undo().unwrap();

        let behaviour = read_pack_behaviour(&pack).await;
        let stages = behaviour.timeline.unwrap().stages;
        assert_eq!(stages.len(), 2);
        assert_eq!(
            stages[1].content.wallpaper,
            Some(scenery),
            "the stage came back with the wallpaper it had"
        );
        assert!(pack
            .get_files()
            .await
            .unwrap()
            .iter()
            .any(|f| f.id == scenery));
    })
}

/// Retiring is a request, not an instruction: the file stays if the patched document still
/// points at it from somewhere else. A base wallpaper reused by a stage is Edgeware's ordinary
/// case, so removing that stage must not take the pack's own wallpaper with it.
#[test]
fn retiring_media_another_slot_still_uses_keeps_it() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(
            &tmp.path().join("shared2.lwpack"),
            data_dir.path(),
            "Shared",
        )
        .await;
        let shared = insert_staged_audio(&pack, b"shared").await;

        pack.fill_media_slot(MediaSlot::Wallpaper, shared, true)
            .unwrap();

        let edit = pack
            .session()
            .edit(BehaviourAction::planned(
                "Remove stage",
                move |_tx: &Transaction<'_>| {
                    Ok(Prepared {
                        retiring: vec![shared],
                        ..Prepared::default()
                    })
                },
                |_tx: &Transaction<'_>, ()| Ok(()),
            ))
            .unwrap()
            .value;

        assert!(edit.deleted_ids.is_empty());
        assert_eq!(
            read_pack_behaviour(&pack).await.content.wallpaper,
            Some(shared)
        );
        assert!(pack
            .get_files()
            .await
            .unwrap()
            .iter()
            .any(|f| f.id == shared));
    })
}

/// The invariant that makes retirement explicit rather than inferred: suspending the Experience
/// section drops every stage on purpose, and a cleanup driven by "which references went away?"
/// would delete every stage wallpaper the moment the author toggled the timeline off.
#[test]
fn suspending_the_timeline_retires_nothing() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(&tmp.path().join("suspend.lwpack"), data_dir.path(), "Sus").await;
        let scenery = insert_staged_audio(&pack, b"stage wallpaper").await;

        let behaviour = Behaviour {
            timeline: Some(Timeline {
                stages: vec![Stage {
                    id: "stage-1".to_string(),
                    label: "Stage 1".to_string(),
                    end: None,
                    content: ContentSelection::default(),
                    events: Events::default(),
                    movement: None,
                    mitosis: None,
                    on_enter: Default::default(),
                    prompt: Default::default(),
                }],
                transitions: vec![],
                label: None,
            }),
            ..Behaviour::default()
        };
        pack.replace_behaviour(behaviour.clone(), "Seed behaviour".to_string())
            .unwrap();
        pack.fill_media_slot(
            MediaSlot::StageWallpaper {
                stage: "stage-1".to_string(),
            },
            scenery,
            true,
        )
        .unwrap();

        // Toggling the timeline off: it stops playing, but nothing is retired.
        let edit = pack
            .session()
            .edit(BehaviourAction::new(
                "Disable timeline",
                |tx: &Transaction<'_>| behaviour_editor::set_timeline_enabled(tx, false),
            ))
            .unwrap()
            .value;

        assert!(read_pack_behaviour(&pack).await.timeline.is_none());
        assert!(edit.deleted_ids.is_empty());
        assert!(
            pack.get_files()
                .await
                .unwrap()
                .iter()
                .any(|f| f.id == scenery),
            "the stage wallpaper has to survive so re-enabling the timeline restores a working one"
        );
    })
}

/// The point of moving the timeline out of the blob: an undo entry is a changeset, so editing
/// one stage's label should record that stage and nothing else.
///
/// While the whole document was one `pack_data` row, every entry carried the entire document
/// twice (forward and inverse) whatever the author had touched -- so a minute of typing pushed
/// real work off the bottom of the hundred entries history keeps.
#[test]
fn editing_one_stage_records_a_changeset_the_size_of_that_stage() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(&tmp.path().join("size.lwpack"), data_dir.path(), "Size").await;

        let stage = |id: &str| Stage {
            id: id.to_string(),
            label: id.to_string(),
            end: None,
            content: ContentSelection::default(),
            events: Events::default(),
            movement: None,
            mitosis: None,
            on_enter: Default::default(),
            prompt: Default::default(),
        };
        // Enough captions that the blob is comfortably larger than one stage row, so a
        // whole-document write would be unmistakable in the numbers below.
        let behaviour = Behaviour {
            content: shared::behaviour::Content {
                captions: (0..200)
                    .map(|index| Caption {
                        id: 0,
                        text: format!("Caption number {index}, padded out to have some length."),
                        tags: vec![],
                    })
                    .collect(),
                ..Default::default()
            },
            timeline: Some(Timeline {
                stages: (0..20)
                    .map(|index| stage(&format!("stage-{index}")))
                    .collect(),
                transitions: vec![],
                label: None,
            }),
        };
        pack.replace_behaviour(behaviour, "Seed behaviour".to_string())
            .unwrap();

        pack.session()
            .edit(BehaviourAction::new(
                "Rename stage",
                |tx: &Transaction<'_>| behaviour_editor::set_stage_label(tx, "stage-7", "Renamed"),
            ))
            .unwrap()
            .value;

        let bytes: i64 = pack
            .db_execute(|conn| {
                conn.query_row(
                    "SELECT LENGTH(forward_changeset) + LENGTH(inverse_changeset)
                 FROM history_entries ORDER BY id DESC LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .map_err(Into::into)
            })
            .await
            .unwrap();

        // Around 120 bytes in practice, against a document of roughly eleven kilobytes -- which
        // is what every entry used to cost, twice over, whatever the author had touched.
        assert!(
            bytes < 1024,
            "renaming one stage recorded {bytes} bytes of changeset, which is the whole document"
        );
        assert_eq!(
            read_pack_behaviour(&pack).await.timeline.unwrap().stages[7].label,
            "Renamed"
        );
    })
}

/// A stage slot is addressed by stage id, not position, so it keeps pointing at the right
/// stage across the reordering the timeline editor does freely.
#[test]
fn stage_wallpaper_slots_are_addressed_by_stage_id() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack =
            new_test_pack(&tmp.path().join("stages.lwpack"), data_dir.path(), "Stages").await;
        let first = insert_staged_audio(&pack, b"first").await;
        let second = insert_staged_audio(&pack, b"second").await;

        let stage = |id: &str| Stage {
            id: id.to_string(),
            label: id.to_string(),
            end: None,
            content: ContentSelection::default(),
            events: Events::default(),
            movement: None,
            mitosis: None,
            on_enter: Default::default(),
            prompt: Default::default(),
        };
        let behaviour = Behaviour {
            timeline: Some(Timeline {
                stages: vec![stage("stage-1"), stage("stage-2")],
                transitions: vec![],
                label: None,
            }),
            ..Behaviour::default()
        };
        pack.replace_behaviour(behaviour.clone(), "Seed behaviour".to_string())
            .unwrap();

        let slot = |id: &str| MediaSlot::StageWallpaper {
            stage: id.to_string(),
        };
        pack.fill_media_slot(slot("stage-2"), first, true).unwrap();
        let _ = pack.fill_media_slot(slot("stage-1"), second, true).unwrap();
        let behaviour = pack.get_behaviour().await.unwrap();

        let stages = &behaviour.timeline.as_ref().unwrap().stages;
        assert!(stages[0].content.wallpaper.is_some());
        assert_ne!(stages[0].content.wallpaper, stages[1].content.wallpaper);
        assert_eq!(
            behaviour.content.wallpaper, None,
            "the pack slot is untouched"
        );

        // Naming a stage that isn't there is an error, not a silent no-op: the editor can delete a
        // stage while a slot dialog is open.
        assert!(pack.fill_media_slot(slot("gone"), first, true).is_err());
    })
}

/// The other half of the changeset win, and the one the design doc promised loudest: typing in
/// a message entry is the commonest debounced edit there is, and it used to store the whole
/// document twice per pause.
#[test]
fn editing_one_caption_records_a_changeset_the_size_of_that_caption() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack = new_test_pack(&tmp.path().join("caption.lwpack"), data_dir.path(), "Cap").await;

        let behaviour = Behaviour {
            content: shared::behaviour::Content {
                captions: (0..200)
                    .map(|index| Caption {
                        id: 0,
                        text: format!("Caption number {index}, padded out to have some length."),
                        tags: vec![],
                    })
                    .collect(),
                ..Default::default()
            },
            ..Behaviour::new()
        };
        pack.replace_behaviour(behaviour, "Seed behaviour".to_string())
            .unwrap();

        pack.session()
            .edit(BehaviourAction::new(
                "Edit caption",
                |tx: &Transaction<'_>| {
                    let target = behaviour_editor::captions(tx)?[99].id;
                    behaviour_editor::set_caption_text(tx, target, "Edited.")
                },
            ))
            .unwrap()
            .value;

        let bytes: i64 = pack
            .db_execute(|conn| {
                conn.query_row(
                    "SELECT LENGTH(forward_changeset) + LENGTH(inverse_changeset)
                 FROM history_entries ORDER BY id DESC LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .map_err(Into::into)
            })
            .await
            .unwrap();

        assert!(
            bytes < 1024,
            "editing one caption recorded {bytes} bytes of changeset, which is the whole document"
        );
        assert_eq!(
            read_pack_behaviour(&pack).await.content.captions[99].text,
            "Edited."
        );
    })
}

#[test]
fn set_pack_data_round_trips_a_named_blob() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("test.lwpack");

        let pack = new_test_pack(&pack_path, data_dir.path(), "Test").await;
        pack.set_pack_data("custom", b"first".to_vec()).unwrap();
        // A repeat write for the same name replaces it, rather than erroring or duplicating.
        pack.set_pack_data("custom", b"second".to_vec()).unwrap();

        let blob: Vec<u8> = pack
            .db_execute(|conn| {
                conn.query_row(
                    "SELECT blob FROM pack_data WHERE name = 'custom'",
                    [],
                    |row| row.get(0),
                )
                .map_err(Into::into)
            })
            .await
            .unwrap();
        assert_eq!(blob, b"second");
        assert!(!pack.is_saved());
    })
}

/// Exercises the exact path the pack editor's `get_behaviour`/`set_behaviour` Tauri commands
/// use (`Behaviour::to_json_bytes`/`from_json_bytes` over `set_pack_data`/`get_pack_data`),
/// with a document touching every new Content/Experience tab section -- content groups,
/// captions, web links, and an Experience section with a timeline level -- through a real
/// save + reopen, not just an in-memory round-trip.
#[test]
fn content_and_experience_behaviour_survives_save_and_reopen() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("test.lwpack");

        let mut behaviour = Behaviour::new();
        behaviour.content.content_groups.push(ContentGroup {
            id: "kinky".to_string(),
            label: "Kinky".to_string(),
            description: Some("Kinky-tagged content".to_string()),
            tags: vec!["kinky".to_string()],
            enabled_by_default: true,
        });
        behaviour.content.captions.push(Caption {
            id: 1,
            text: "Obey.".to_string(),
            tags: vec!["kinky".to_string()],
        });
        behaviour.content.web_links.push(WebLink {
            id: 2,
            url: "https://duckduckgo.com/?q=edgeware packs".to_string(),
            tags: vec![],
        });
        behaviour.content.wallpaper = Some(1);
        behaviour.timeline = Some(Timeline {
            stages: vec![
                Stage {
                    id: "stage-1".to_string(),
                    label: "Stage 1".to_string(),
                    end: Some(StageEnd {
                        duration_seconds: Some(300.0),
                        event_count: None,
                        strategy: EndStrategy::Any,
                    }),
                    content: ContentSelection::default(),
                    events: Events {
                        popup: Some(EventSchedule {
                            interval: Interval::Fixed { seconds: 30.0 },
                            initial_delay_seconds: None,
                            max_concurrent: None,
                        }),
                        ..Events::default()
                    },
                    movement: None,
                    mitosis: None,
                    on_enter: Default::default(),
                    prompt: Default::default(),
                },
                Stage {
                    id: "stage-2".to_string(),
                    label: "Stage 2".to_string(),
                    end: None,
                    content: ContentSelection {
                        tags: Some(vec!["kinky".to_string()]),
                        wallpaper: None,
                        audio: None,
                        audio_random: false,
                        ..ContentSelection::default()
                    },
                    events: Events {
                        popup: Some(EventSchedule {
                            interval: Interval::Fixed { seconds: 45.0 },
                            initial_delay_seconds: None,
                            max_concurrent: None,
                        }),
                        ..Events::default()
                    },
                    movement: None,
                    mitosis: None,
                    on_enter: Default::default(),
                    prompt: Default::default(),
                },
            ],
            transitions: vec![Transition {
                id: "transition-1".to_string(),
                from_stage: "stage-1".to_string(),
                to_stage: "stage-2".to_string(),
                duration_seconds: 0.0,
                easing: Default::default(),
                affected: vec![],
            }],
            label: None,
        });

        let pack = new_test_pack(&pack_path, data_dir.path(), "Test").await;
        assert_eq!(pack.get_behaviour().await.unwrap(), Behaviour::new());
        // The wallpaper slot is a foreign key now, so the file it names has to be real.
        behaviour.content.wallpaper = Some(insert_staged_audio(&pack, b"wallpaper").await);
        // Per-file overrides are keyed by media too, so they need real files to survive the copy.
        let (added, removed) = (
            insert_staged_audio(&pack, b"added").await,
            insert_staged_audio(&pack, b"removed").await,
        );
        let content = &mut behaviour.timeline.as_mut().unwrap().stages[1].content;
        content.added = vec![added];
        content.removed = vec![removed];

        pack.replace_behaviour(behaviour.clone(), "Seed behaviour".to_string())
            .unwrap();
        assert!(!pack.is_saved());
        pack.save().await.unwrap();
        pack.close().await;
        drop(pack);

        // The whole round trip: the editor's tables out through `export_runtime` into the
        // `.lwpack`, and back in through `import_runtime` on reopen. A behaviour table missing
        // from either copy list shows up here as a timeline that did not survive the save.
        let pack2 = Arc::new(MediaPack::open(pack_path, data_dir.path()).await.unwrap());
        assert_eq!(pack2.get_behaviour().await.unwrap(), behaviour);
    })
}

#[test]
fn get_pack_data_returns_none_when_absent_and_the_written_blob_otherwise() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack_path = tmp.path().join("test.lwpack");

        let pack = new_test_pack(&pack_path, data_dir.path(), "Test").await;
        assert_eq!(pack.get_pack_data("custom").await.unwrap(), None);

        pack.set_pack_data("custom", b"the-blob".to_vec()).unwrap();
        assert_eq!(
            pack.get_pack_data("custom").await.unwrap(),
            Some(b"the-blob".to_vec())
        );
    })
}
