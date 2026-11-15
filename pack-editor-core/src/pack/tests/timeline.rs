//! The timeline track's edits, through `Session` exactly as the gpui editor calls them: what each
//! writes, that each is one undo entry, and that undo puts it all back.

use shared::behaviour::editor as behaviour_editor;
use shared::behaviour::{
    Easing, EndStrategy, EventKind, EventSchedule, Interval, MediaSlot, Stage, Transition,
    TransitionCategory,
};

use super::*;
use crate::changes::Scope;
use crate::pack::ops::timeline::{StageAudioMode, DEFAULT_END_EVENT_COUNT};
use crate::session::Session;

async fn session_with_files(count: usize) -> (tempfile::TempDir, Session, Vec<u64>) {
    let dir = tempfile::tempdir().unwrap();
    let pack = new_test_pack(&dir.path().join("test.lwpack"), dir.path(), "Test").await;
    let mut ids = Vec::new();
    for n in 0..count {
        ids.push(insert_staged_audio(&pack, format!("file {n}").as_bytes()).await);
    }
    let session = blocking::unblock(move || Session::open(pack))
        .await
        .unwrap();
    (dir, session, ids)
}

fn stages(session: &Session) -> Vec<Stage> {
    session.read(behaviour_editor::stages).unwrap()
}

fn transitions(session: &Session) -> Vec<Transition> {
    session.read(behaviour_editor::transitions).unwrap()
}

fn labels(session: &Session) -> Vec<String> {
    stages(session)
        .into_iter()
        .map(|stage| stage.label)
        .collect()
}

fn stage(session: &Session, id: &str) -> Stage {
    stages(session)
        .into_iter()
        .find(|stage| stage.id == id)
        .unwrap()
}

fn undo_label(session: &Session) -> Option<String> {
    session.history().undo_label.clone()
}

fn tags_of(session: &Session, id: u64) -> Vec<String> {
    let mut tags = session.media().get(id).unwrap().tags.clone();
    tags.sort();
    tags
}

/// A timeline with stages "Stage 1" .. "Stage n", returning their ids in order.
fn timeline_with(session: &mut Session, n: usize) -> Vec<String> {
    session.set_timeline_enabled(true).unwrap();
    for _ in 1..n {
        session.add_stage(None, None, None).unwrap();
    }
    stages(session).into_iter().map(|stage| stage.id).collect()
}

#[test]
fn enabling_an_empty_timeline_gives_it_a_first_stage_in_one_entry() {
    smol::block_on(async {
        let (_dir, mut session, _) = session_with_files(0).await;

        let applied = session.set_timeline_enabled(true).unwrap();

        assert!(applied.changes.scopes.contains(Scope::Timeline));
        assert_eq!(labels(&session), ["Stage 1"]);
        assert_eq!(undo_label(&session).as_deref(), Some("Enable timeline"));

        session.undo().unwrap();
        assert!(session.read(behaviour_editor::timeline).unwrap().is_none());
        assert!(stages(&session).is_empty());

        session.redo().unwrap();
        session.set_timeline_enabled(false).unwrap();
        // Switching off keeps the stages.
        let view = session.read(behaviour_editor::timeline).unwrap().unwrap();
        assert!(!view.enabled);
        assert_eq!(labels(&session), ["Stage 1"]);

        // And switching back on doesn't add another.
        session.set_timeline_enabled(true).unwrap();
        assert_eq!(labels(&session), ["Stage 1"]);
    })
}

#[test]
fn the_mode_name_trims_and_blank_clears_it() {
    smol::block_on(async {
        let (_dir, mut session, _) = session_with_files(0).await;
        session.set_timeline_enabled(true).unwrap();
        let label = |session: &Session| {
            session
                .read(behaviour_editor::timeline)
                .unwrap()
                .unwrap()
                .timeline
                .label
        };

        session.set_timeline_label(Some("  Corruption ")).unwrap();
        assert_eq!(label(&session).as_deref(), Some("Corruption"));

        session.set_timeline_label(Some("   ")).unwrap();
        assert_eq!(label(&session), None);

        session.undo().unwrap();
        assert_eq!(label(&session).as_deref(), Some("Corruption"));
    })
}

#[test]
fn adding_duplicating_moving_and_removing_stages() {
    smol::block_on(async {
        let (_dir, mut session, _) = session_with_files(0).await;
        let ids = timeline_with(&mut session, 2);

        // After the first stage, copying its settings.
        session.set_stage_end_duration(&ids[0], Some(42.0)).unwrap();
        let added = session
            .add_stage(Some(&ids[0]), Some(&ids[0]), None)
            .unwrap()
            .value;
        assert_eq!(labels(&session), ["Stage 1", "Stage 3", "Stage 2"]);
        assert_eq!(
            stage(&session, &added).end.unwrap().duration_seconds,
            Some(42.0)
        );
        assert_eq!(undo_label(&session).as_deref(), Some("Add stage"));
        // One transition per adjacent pair.
        assert_eq!(transitions(&session).len(), 2);

        let copy = session.duplicate_stage(&ids[1]).unwrap().value;
        assert_eq!(
            labels(&session),
            ["Stage 1", "Stage 3", "Stage 2", "Stage 2 copy"]
        );
        assert_eq!(undo_label(&session).as_deref(), Some("Duplicate stage"));

        session.move_stage(&copy, 0).unwrap();
        assert_eq!(
            labels(&session),
            ["Stage 2 copy", "Stage 1", "Stage 3", "Stage 2"]
        );
        // The last stage has no end; every other has one.
        let all = stages(&session);
        assert!(all.last().unwrap().end.is_none());
        assert!(all[..3].iter().all(|stage| stage.end.is_some()));

        session.remove_stage(&added).unwrap();
        assert_eq!(labels(&session), ["Stage 2 copy", "Stage 1", "Stage 2"]);
        assert_eq!(transitions(&session).len(), 2);

        session.undo().unwrap();
        assert_eq!(
            labels(&session),
            ["Stage 2 copy", "Stage 1", "Stage 3", "Stage 2"]
        );
        session.undo().unwrap();
        assert_eq!(
            labels(&session),
            ["Stage 1", "Stage 3", "Stage 2", "Stage 2 copy"]
        );
    })
}

#[test]
fn the_last_stage_cannot_be_removed() {
    smol::block_on(async {
        let (_dir, mut session, _) = session_with_files(0).await;
        let ids = timeline_with(&mut session, 1);

        let error = session.remove_stage(&ids[0]).unwrap_err();

        assert!(error.to_string().contains("at least one stage"), "{error}");
        assert_eq!(labels(&session), ["Stage 1"]);
    })
}

#[test]
fn renaming_a_stage_touches_no_tags() {
    smol::block_on(async {
        let (_dir, mut session, files) = session_with_files(2).await;
        let ids = timeline_with(&mut session, 1);
        session.set_stage_restricts_content(&ids[0], true).unwrap();

        let applied = session.set_stage_label(&ids[0], " Peak ").unwrap();

        assert!(!applied.changes.scopes.contains(Scope::Tags));
        assert_eq!(stage(&session, &ids[0]).label, "Peak");
        assert!(tags_of(&session, files[0]).is_empty());

        session.undo().unwrap();
        assert_eq!(stage(&session, &ids[0]).label, "Stage 1");

        assert!(session.set_stage_label(&ids[0], "  ").is_err());
    })
}

#[test]
fn restricting_a_stage_starts_from_the_previous_stages_tags_and_tags_no_files() {
    smol::block_on(async {
        let (_dir, mut session, files) = session_with_files(3).await;
        let ids = timeline_with(&mut session, 2);

        // The first stage has no previous stage: it starts selecting nothing.
        session.set_stage_restricts_content(&ids[0], true).unwrap();
        assert_eq!(stage(&session, &ids[0]).content.tags, Some(vec![]));
        assert_eq!(
            undo_label(&session).as_deref(),
            Some("Select stage content by tags")
        );
        session.set_stage_tag(&ids[0], "soft", false, true).unwrap();

        session.set_stage_restricts_content(&ids[1], true).unwrap();
        assert_eq!(
            stage(&session, &ids[1]).content.tags,
            Some(vec!["soft".to_string()])
        );
        for file in &files {
            assert!(tags_of(&session, *file).is_empty());
        }

        // A second click changes nothing and spends no entry.
        let again = session.set_stage_restricts_content(&ids[1], true).unwrap();
        assert!(again.changes.is_empty());

        session.set_stage_restricts_content(&ids[1], false).unwrap();
        assert_eq!(stage(&session, &ids[1]).content.tags, None);
    })
}

#[test]
fn included_and_excluded_tags() {
    smol::block_on(async {
        let (_dir, mut session, _) = session_with_files(1).await;
        let ids = timeline_with(&mut session, 1);
        let id = &ids[0];

        // A stage showing everything has no selection to add to.
        assert!(session.set_stage_tag(id, "red", false, true).is_err());

        session.set_stage_tag(id, "red", true, true).unwrap();
        assert_eq!(stage(&session, id).content.exclude, ["red"]);
        assert_eq!(undo_label(&session).as_deref(), Some("Add tag"));

        session.set_stage_restricts_content(id, true).unwrap();
        session.set_stage_tag(id, "blue", false, true).unwrap();
        assert!(stage(&session, id)
            .content
            .tags
            .unwrap()
            .contains(&"blue".to_string()));

        // Excluding a tag the stage includes by moves it.
        session.set_stage_tag(id, "blue", true, true).unwrap();
        let moved = stage(&session, id);
        assert!(!moved.content.tags.unwrap().contains(&"blue".to_string()));
        assert!(moved.content.exclude.contains(&"blue".to_string()));

        session.set_stage_tag(id, "red", true, false).unwrap();
        assert_eq!(stage(&session, id).content.exclude, ["blue"]);
        assert_eq!(undo_label(&session).as_deref(), Some("Remove tag"));

        // Lewdware's own tags can't be chosen.
        assert!(session
            .set_stage_tag(id, shared::tags::NON_POPUP_TAG, true, true)
            .is_err());
    })
}

#[test]
fn event_schedules() {
    smol::block_on(async {
        let (_dir, mut session, _) = session_with_files(0).await;
        let ids = timeline_with(&mut session, 1);
        let id = &ids[0];
        let schedule = EventSchedule {
            interval: Interval::Random {
                minimum_seconds: 20.0,
                maximum_seconds: 40.0,
            },
            initial_delay_seconds: Some(5.0),
            max_concurrent: Some(3),
        };

        session
            .set_stage_event(id, EventKind::Popup, Some(schedule.clone()))
            .unwrap();
        assert_eq!(stage(&session, id).events.popup, Some(schedule));
        assert_eq!(undo_label(&session).as_deref(), Some("Change stage events"));

        let zero = EventSchedule {
            interval: Interval::Fixed { seconds: 0.0 },
            initial_delay_seconds: None,
            max_concurrent: None,
        };
        assert!(session
            .set_stage_event(id, EventKind::Web, Some(zero))
            .is_err());

        session.set_stage_event(id, EventKind::Popup, None).unwrap();
        assert_eq!(stage(&session, id).events.popup, None);
    })
}

#[test]
fn entry_and_prompt_settings() {
    smol::block_on(async {
        let (_dir, mut session, _) = session_with_files(0).await;
        let ids = timeline_with(&mut session, 1);
        let id = &ids[0];

        session
            .set_stage_entry_notification(id, Some("Welcome"))
            .unwrap();
        session.set_stage_entry_popup_burst(id, Some(0)).unwrap();
        let entered = stage(&session, id).on_enter;
        assert_eq!(entered.notification.as_deref(), Some("Welcome"));
        assert_eq!(entered.popup_burst, Some(1));

        session.set_stage_entry_notification(id, Some("")).unwrap();
        assert_eq!(stage(&session, id).on_enter.notification, None);

        session
            .set_stage_prompt_timeouts_enabled(id, false)
            .unwrap();
        session
            .set_stage_prompt_timeout_multiplier(id, 2.5)
            .unwrap();
        session.set_stage_prompt_popup_burst(id, Some(4)).unwrap();
        let prompt = stage(&session, id).prompt;
        assert!(!prompt.timeouts_enabled);
        assert_eq!(prompt.timeout_multiplier, 2.5);
        assert_eq!(prompt.popup_burst, Some(4));
        assert!(session
            .set_stage_prompt_timeout_multiplier(id, 0.0)
            .is_err());
    })
}

#[test]
fn movement_and_mitosis() {
    smol::block_on(async {
        let (_dir, mut session, _) = session_with_files(0).await;
        let ids = timeline_with(&mut session, 1);
        let id = &ids[0];

        session.set_stage_movement(id, true).unwrap();
        session
            .set_stage_movement_speed(id, None, Some(300.0))
            .unwrap();
        let movement = stage(&session, id).movement.unwrap();
        assert_eq!(movement.minimum_speed, Some(50.0));
        assert_eq!(movement.maximum_speed, Some(300.0));

        session.set_stage_mitosis(id, true).unwrap();
        session
            .set_stage_mitosis_values(id, Some(0.25), None)
            .unwrap();
        let mitosis = stage(&session, id).mitosis.unwrap();
        assert_eq!(mitosis.chance, Some(0.25));
        assert_eq!(mitosis.count, Some(2));
        assert!(session
            .set_stage_mitosis_values(id, Some(1.5), None)
            .is_err());

        session.set_stage_movement(id, false).unwrap();
        assert!(stage(&session, id).movement.is_none());
        // Values can't be set on movement that's off.
        assert!(session
            .set_stage_movement_speed(id, Some(1.0), None)
            .is_err());
    })
}

#[test]
fn end_conditions() {
    smol::block_on(async {
        let (_dir, mut session, _) = session_with_files(0).await;
        let ids = timeline_with(&mut session, 2);
        let (first, last) = (&ids[0], &ids[1]);

        session.set_stage_end_duration(first, Some(90.0)).unwrap();
        session
            .set_stage_end_event(first, Some(EventKind::Prompt))
            .unwrap();
        let end = stage(&session, first).end.unwrap();
        assert_eq!(end.duration_seconds, Some(90.0));
        let condition = end.event_count.unwrap();
        assert_eq!(condition.event, EventKind::Prompt);
        assert_eq!(condition.count, DEFAULT_END_EVENT_COUNT);

        session.set_stage_end_event_count(first, 3).unwrap();
        // Changing the kind keeps the count.
        session
            .set_stage_end_event(first, Some(EventKind::Popup))
            .unwrap();
        let condition = stage(&session, first).end.unwrap().event_count.unwrap();
        assert_eq!((condition.event, condition.count), (EventKind::Popup, 3));

        session
            .set_stage_end_strategy(first, EndStrategy::All)
            .unwrap();
        assert_eq!(
            stage(&session, first).end.unwrap().strategy,
            EndStrategy::All
        );

        session.set_stage_end_event(first, None).unwrap();
        assert!(stage(&session, first).end.unwrap().event_count.is_none());
        assert!(session.set_stage_end_event_count(first, 5).is_err());

        // The last stage runs until the session ends.
        assert!(session.set_stage_end_duration(last, Some(10.0)).is_err());
    })
}

#[test]
fn stage_slots_and_audio_mode() {
    smol::block_on(async {
        let (_dir, mut session, files) = session_with_files(2).await;
        let ids = timeline_with(&mut session, 1);
        let id = ids[0].clone();
        let audio = MediaSlot::StageAudio { stage: id.clone() };
        let splash = MediaSlot::StageEntrySplash { stage: id.clone() };

        session.set_stage_slot(&audio, files[0]).unwrap();
        assert_eq!(stage(&session, &id).content.audio, Some(files[0]));
        assert_eq!(undo_label(&session).as_deref(), Some("Set stage audio"));
        // Chosen from the pack, the file stays ordinary content.
        assert!(tags_of(&session, files[0]).is_empty());

        session.set_stage_slot(&splash, files[1]).unwrap();
        assert_eq!(stage(&session, &id).on_enter.splash, Some(files[1]));

        // Picking at random lets the named track go.
        session
            .set_stage_audio_mode(&id, StageAudioMode::Random)
            .unwrap();
        let random = stage(&session, &id);
        assert!(random.content.audio_random);
        assert_eq!(random.content.audio, None);
        // It was the author's content, so it stays in the pack.
        assert!(session.media().get(files[0]).is_some());

        session
            .set_stage_audio_mode(&id, StageAudioMode::Keep)
            .unwrap();
        assert!(!stage(&session, &id).content.audio_random);

        session.clear_stage_slot(&splash).unwrap();
        assert_eq!(stage(&session, &id).on_enter.splash, None);

        // Only a stage's own slots.
        assert!(session
            .set_stage_slot(&MediaSlot::Wallpaper, files[0])
            .is_err());
    })
}

#[test]
fn membership_joins_leaves_and_resets_without_touching_tags() {
    smol::block_on(async {
        let (_dir, mut session, files) = session_with_files(2).await;
        let ids = timeline_with(&mut session, 2);
        let (first, second) = (&ids[0], &ids[1]);
        let file = files[0];
        let row = |session: &Session, stage: &str| {
            session
                .read(|c| behaviour_editor::stage_membership(c, file))
                .unwrap()
                .into_iter()
                .find(|row| row.id == stage)
                .unwrap()
        };
        assert!(row(&session, first).member && row(&session, second).member);

        // Leaving a stage that shows everything is an override, not a tag.
        let left = session.set_stage_membership(&[file], first, false).unwrap();
        assert!(!row(&session, first).member && row(&session, first).overridden);
        assert!(row(&session, second).member);
        assert!(left.changes.scopes.contains(Scope::Timeline));
        assert!(!left.changes.scopes.contains(Scope::Tags));
        assert!(tags_of(&session, file).is_empty());
        let label = undo_label(&session).unwrap();
        assert!(
            label.starts_with("Remove \u{201c}") && label.ends_with("\u{201d} from Stage 1"),
            "{label}"
        );

        // Rejoining drops the override rather than layering another on top.
        session.set_stage_membership(&[file], first, true).unwrap();
        assert!(row(&session, first).member && !row(&session, first).overridden);
        assert!(stage(&session, first).content.removed.is_empty());

        // Many files at once, one entry; reset hands them back to the tags.
        session.set_stage_restricts_content(second, true).unwrap();
        session.set_stage_membership(&files, second, true).unwrap();
        assert_eq!(stage(&session, second).content.added, files);
        assert_eq!(
            undo_label(&session).as_deref(),
            Some("Add 2 files to Stage 2")
        );
        session.reset_stage_membership(&files, second).unwrap();
        assert!(stage(&session, second).content.added.is_empty());
        session.undo().unwrap();
        assert_eq!(stage(&session, second).content.added, files);
    })
}

#[test]
fn removing_a_file_takes_its_overrides_and_undo_brings_them_back() {
    smol::block_on(async {
        let (_dir, mut session, files) = session_with_files(1).await;
        let ids = timeline_with(&mut session, 1);
        session
            .set_stage_membership(&files, &ids[0], false)
            .unwrap();

        session.remove_files(&files).unwrap();
        assert!(stage(&session, &ids[0]).content.removed.is_empty());

        session.undo().unwrap();
        assert_eq!(stage(&session, &ids[0]).content.removed, files);
    })
}

#[test]
fn removing_a_stage_leaves_tags_alone() {
    smol::block_on(async {
        let (_dir, mut session, files) = session_with_files(2).await;
        let ids = timeline_with(&mut session, 2);
        session.add_tag_to_files(&files, "soft").unwrap();
        session.set_stage_restricts_content(&ids[1], true).unwrap();
        session.set_stage_tag(&ids[1], "soft", false, true).unwrap();

        session.remove_stage(&ids[1]).unwrap();
        assert_eq!(labels(&session), ["Stage 1"]);
        assert_eq!(tags_of(&session, files[0]), ["soft"]);
        session.undo().unwrap();
        assert_eq!(labels(&session), ["Stage 1", "Stage 2"]);
    })
}

#[test]
fn transitions_are_edited_in_place() {
    smol::block_on(async {
        let (_dir, mut session, _) = session_with_files(0).await;
        timeline_with(&mut session, 2);
        let id = transitions(&session)[0].id.clone();

        session.set_transition_duration(&id, 30.0).unwrap();
        session
            .set_transition_easing(&id, Easing::EaseInOut)
            .unwrap();
        session
            .set_transition_category(&id, TransitionCategory::PopupInterval, true)
            .unwrap();
        session
            .set_transition_category(&id, TransitionCategory::Crossfade, true)
            .unwrap();
        let edited = transitions(&session).remove(0);
        assert_eq!(edited.duration_seconds, 30.0);
        assert_eq!(edited.easing, Easing::EaseInOut);
        assert_eq!(
            edited.affected,
            // Stored as a set, read back in name order.
            [
                TransitionCategory::Crossfade,
                TransitionCategory::PopupInterval
            ]
        );
        assert_eq!(
            undo_label(&session).as_deref(),
            Some("Edit gradual changes")
        );

        session
            .set_transition_category(&id, TransitionCategory::PopupInterval, false)
            .unwrap();
        assert_eq!(
            transitions(&session)[0].affected,
            [TransitionCategory::Crossfade]
        );
        assert!(session.set_transition_duration(&id, -1.0).is_err());
    })
}
