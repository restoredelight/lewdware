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
            name: "Converted pack".to_string(),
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

/// Leaving one stage that shares its only tag with another stage. The stage gains an exclusion tag
/// and the file gains it too, and that pair is one author action: the row that makes the tag mean
/// something and the tag itself must undo together, or undo restores a file carrying a tag no stage
/// excludes by (or a stage excluding by a tag the file no longer has).
#[test]
fn a_stage_membership_rewrite_is_one_undoable_edit() {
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
                owned_tag: None,
                wallpaper: None,
                audio: None,
                audio_random: false,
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

        // Through the real planner, not a hand-written pair of tag actions: what this exercises is the
        // phase ordering. The plan is derived from the pre-edit pack, the tag work runs before the
        // document write, and the rows the plan names are written after -- and a mistake in any of the
        // three shows up here rather than in a planner test, which never runs the phases at all.
        let edit = pack
            .session()
            .edit(membership_action(
                "Remove from leave",
                media,
                "leave",
                false,
            ))
            .unwrap()
            .value;

        // The delta the media grid follows. Reported by the edit, since the exclusion tag is something
        // the caller asked for only indirectly.
        assert_eq!(
            edit.media_tags,
            vec![(media, "not-stage-leave".to_string(), true)]
        );

        // `shared` is the author's own word, and it stays on the file: taking it off to drop the file
        // from one stage would drop it from everything else that word drives.
        let tags = pack.get_tags(media).await.unwrap();
        assert!(tags.contains(&"shared".to_string()));
        assert!(tags.contains(&"not-stage-leave".to_string()));

        let stages = read_pack_behaviour(&pack).await.timeline.unwrap().stages;
        assert_eq!(stages[0].content.exclude, ["not-stage-leave"]);
        assert_eq!(
            stages[0].content.owned_exclude_tag.as_deref(),
            Some("not-stage-leave")
        );
        // The other stage is untouched -- there was nothing to rescue it from.
        assert_eq!(
            stages[1].content.tags.as_deref(),
            Some(&["shared".to_string()][..])
        );
        assert!(stages[1].content.exclude.is_empty());

        // One undo takes back the tag *and* the row that gives it meaning.
        pack.session().undo().unwrap();
        assert_eq!(pack.get_tags(media).await.unwrap(), vec!["shared"]);
        let stages = read_pack_behaviour(&pack).await.timeline.unwrap().stages;
        assert!(stages[0].content.exclude.is_empty());
        assert_eq!(stages[0].content.owned_exclude_tag, None);
    })
}

/// The action the `set_stage_membership` command builds, so the tests exercise the real thing.
fn membership_action(
    label: &str,
    media: u64,
    stage: &str,
    member: bool,
) -> BehaviourAction<behaviour_editor::MembershipPlan> {
    let (stage, label) = (stage.to_string(), label.to_string());
    BehaviourAction::planned(
        label,
        move |tx: &Transaction<'_>| {
            let plan = behaviour_editor::plan_stage_membership(tx, media, &stage, member)?;
            Ok(Prepared {
                tag_actions: crate::pack::membership_tag_actions(media, &plan),
                value: plan,
                retiring: Vec::new(),
            })
        },
        |tx: &Transaction<'_>, plan: behaviour_editor::MembershipPlan| {
            behaviour_editor::apply_membership_creation(tx, &plan)
        },
    )
}

/// The action `restrict_stage_content` builds. Its whole subtlety is the first line of the
/// derivation, so a test that rebuilt it by hand would test nothing.
fn restrict_action(stage: &str) -> BehaviourAction<Option<String>> {
    let (naming, writing) = (stage.to_string(), stage.to_string());
    BehaviourAction::planned(
        "Restrict stage content",
        move |tx: &Transaction<'_>| {
            let label = behaviour_editor::read_one_stage_label(tx, &naming)?.unwrap();
            if behaviour_editor::stage_restricts_content(tx, &naming)? {
                return Ok(Prepared::default());
            }
            let tag = behaviour_editor::stage_tag_name(tx, &label, None)?;
            Ok(Prepared {
                tag_actions: vec![TagAction::Apply {
                    tag: tag.clone(),
                    media: None,
                }],
                value: Some(tag),
                retiring: Vec::new(),
            })
        },
        move |tx: &Transaction<'_>, tag: Option<String>| match tag {
            Some(tag) => behaviour_editor::set_stage_content_tags(
                tx,
                &writing,
                Some(std::slice::from_ref(&tag)),
                Some(&tag),
            ),
            None => Ok(()),
        },
    )
}

/// The checkbox computes its next value from what it last rendered, so a double click sends this
/// twice before the query refreshes. Without the guard the second call mints a second tag, puts it
/// on every file, replaces the selection with it -- orphaning the first tag on the whole pack --
/// and spends a second undo entry.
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

        let first = pack.session().edit(restrict_action("peak")).unwrap().value;
        assert_eq!(
            first.media_tags,
            vec![(media, "stage-peak".to_string(), true)]
        );
        let second = pack.session().edit(restrict_action("peak")).unwrap().value;

        assert!(
            second.media_tags.is_empty(),
            "a repeat put a second tag on the pack: {second:?}"
        );
        assert_eq!(
            pack.get_tags(media).await.unwrap(),
            vec!["stage-peak"],
            "the first tag would be orphaned by a second"
        );
        let stages = read_pack_behaviour(&pack).await.timeline.unwrap().stages;
        assert_eq!(
            stages[0].content.tags.as_deref(),
            Some(&["stage-peak".to_string()][..])
        );
        // One undo, not two: an edit that changed nothing must not spend an entry, or the author has to
        // press undo twice to get back past a checkbox they ticked once.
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
                        owned_tag: None,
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

/// A stage owns up to two tags -- `stage-peak` to put files in and `not-stage-peak` to keep them
/// out -- and renaming the stage has to move both, in the one transaction that renames the stage.
/// Moving one leaves the pair naming different stages, and the orphan sits on media with nothing in
/// the editor able to reach it.
#[test]
fn renaming_a_stage_renames_both_of_the_tags_it_owns() {
    smol::block_on(async {
        let tmp = tempdir().unwrap();
        let data_dir = tempdir().unwrap();
        let pack =
            new_test_pack(&tmp.path().join("rename.lwpack"), data_dir.path(), "Rename").await;
        let media = insert_staged_audio(&pack, b"member").await;
        pack.replace_behaviour(
            Behaviour {
                timeline: Some(Timeline {
                    stages: vec![Stage {
                        id: "peak".to_string(),
                        label: "Peak".to_string(),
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
            },
            "Seed behaviour".to_string(),
        )
        .unwrap();

        // Restricting mints the inclusion tag and seeds it onto the file.
        pack.session().edit(restrict_action("peak")).unwrap().value;
        // An author tag as well, so the file is held by two things: removing the owned tag alone would
        // not take it out, which is what sends the departure down the exclusion path.
        pack.add_tags(media, vec!["intense".to_string()])
            .await
            .unwrap();
        pack.session()
            .edit(BehaviourAction::new(
                "Add stage tag",
                |tx: &Transaction<'_>| behaviour_editor::add_stage_tag(tx, "peak", "intense"),
            ))
            .unwrap()
            .value;
        // Leaving now mints the exclusion tag.
        pack.session()
            .edit(membership_action("Remove", media, "peak", false))
            .unwrap()
            .value;

        let renamed = pack
            .session()
            .edit(rename_action("peak", "Climax"))
            .unwrap()
            .value;

        let mut moved = renamed.renamed_tags.clone();
        moved.sort();
        assert_eq!(
            moved,
            vec![
                ("not-stage-peak".to_string(), "not-stage-climax".to_string()),
                ("stage-peak".to_string(), "stage-climax".to_string()),
            ]
        );

        let stages = read_pack_behaviour(&pack).await.timeline.unwrap().stages;
        assert_eq!(stages[0].content.owned_tag.as_deref(), Some("stage-climax"));
        assert_eq!(
            stages[0].content.owned_exclude_tag.as_deref(),
            Some("not-stage-climax")
        );
        // And the file follows, because the lists hold tag ids and a rename moves the row.
        let tags = pack.get_tags(media).await.unwrap();
        assert!(tags.contains(&"not-stage-climax".to_string()), "{tags:?}");
        assert!(!tags.iter().any(|tag| tag.ends_with("-peak")), "{tags:?}");
    })
}

/// The action `set_stage_label` builds.
fn rename_action(stage: &str, to: &str) -> BehaviourAction<()> {
    let (reading, renaming, writing, value) = (
        stage.to_string(),
        to.to_string(),
        stage.to_string(),
        to.to_string(),
    );
    BehaviourAction::planned(
        "Rename stage",
        move |tx: &Transaction<'_>| {
            let mut renames = Vec::new();
            for owned in behaviour_editor::stage_owned_tags(tx, &reading)? {
                if behaviour_editor::stage_tag_shared(tx, &owned.tag, &reading)? {
                    continue;
                }
                let to = if owned.excluded {
                    behaviour_editor::stage_exclude_tag_name(tx, &renaming, Some(&owned.tag))?
                } else {
                    behaviour_editor::stage_tag_name(tx, &renaming, Some(&owned.tag))?
                };
                if to != owned.tag {
                    renames.push(TagAction::Rename {
                        from: owned.tag,
                        to,
                    });
                }
            }
            Ok(Prepared {
                tag_actions: renames,
                ..Prepared::default()
            })
        },
        move |tx: &Transaction<'_>, ()| behaviour_editor::set_stage_label(tx, &writing, &value),
    )
}
