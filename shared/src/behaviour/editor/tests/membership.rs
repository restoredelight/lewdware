use rusqlite::{Connection, params};

use super::{timeline_pack, tx_on};
use crate::behaviour::db::{read_one_stage, read_stages};
use crate::behaviour::editor::{
    StageMembership, reset_stage_membership, set_stage_content_tags, set_stage_exclude_tags,
    set_stage_label, set_stage_membership, set_stage_restricts_content, stage_membership,
};
use crate::behaviour::schema::ContentSelection;

// ── Fixtures ─────────────────────────────────────────────────────────────────

/// A timeline whose stages carry the given labels and selections. Files 1-3 exist, untagged.
fn membership_pack(stages: &[(&str, &str, Option<&[&str]>)]) -> Connection {
    let ids: Vec<&str> = stages.iter().map(|(id, _, _)| *id).collect();
    let mut conn = timeline_pack(&ids);
    tx_on(&mut conn, |tx| {
        for (id, label, tags) in stages {
            set_stage_label(tx, id, label).unwrap();
            if let Some(tags) = tags {
                let tags: Vec<String> = tags.iter().map(|tag| tag.to_string()).collect();
                set_stage_content_tags(tx, id, Some(&tags)).unwrap();
            }
        }
    });
    conn
}

fn tag_file(conn: &Connection, media: u64, tags: &[&str]) {
    for tag in tags {
        conn.execute(
            "INSERT OR IGNORE INTO tags (name) VALUES (?1)",
            params![tag],
        )
        .unwrap();
        conn.execute(
            "INSERT OR IGNORE INTO media_tags (media_id, tag_id)
             SELECT ?1, id FROM tags WHERE name = ?2",
            params![media, tag],
        )
        .unwrap();
    }
}

fn untag_file(conn: &Connection, media: u64, tag: &str) {
    conn.execute(
        "DELETE FROM media_tags WHERE media_id = ?1
         AND tag_id = (SELECT id FROM tags WHERE name = ?2)",
        params![media, tag],
    )
    .unwrap();
}

fn set(conn: &mut Connection, stage: &str, media: &[u64], member: bool) {
    tx_on(conn, |tx| {
        set_stage_membership(tx, stage, media, member).unwrap()
    });
}

fn selection(conn: &Connection, stage: &str) -> ContentSelection {
    read_one_stage(conn, stage).unwrap().unwrap().content
}

fn row(conn: &Connection, media: u64, stage: &str) -> StageMembership {
    stage_membership(conn, media)
        .unwrap()
        .into_iter()
        .find(|row| row.id == stage)
        .unwrap()
}

fn tag_count(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM tags", [], |row| row.get(0))
        .unwrap()
}

// ── The rule ─────────────────────────────────────────────────────────────────

#[test]
fn an_override_beats_the_tags_both_ways() {
    let content = ContentSelection {
        tags: Some(vec!["intense".to_string()]),
        exclude: vec!["extreme".to_string()],
        added: vec![1],
        removed: vec![2],
        ..ContentSelection::default()
    };
    let none: [&str; 0] = [];
    assert!(content.selects(1, &none), "added, though no tag selects it");
    assert!(
        content.selects(1, &["extreme"]),
        "added beats an exclusion too"
    );
    assert!(
        !content.selects(2, &["intense"]),
        "removed, though the tags select it"
    );
    assert!(
        content.selects(3, &["intense"]),
        "no override: the tags decide"
    );
    assert!(!content.selects(3, &["intense", "extreme"]));
}

#[test]
fn the_matcher_answers_as_selects_does() {
    let content = ContentSelection {
        tags: Some(vec!["intense".to_string()]),
        exclude: vec!["extreme".to_string()],
        added: vec![1, 4],
        removed: vec![2],
        ..ContentSelection::default()
    };
    let matcher = content.matcher();
    let cases: [(u64, &[&str]); 6] = [
        (1, &[]),
        (1, &["extreme"]),
        (2, &["intense"]),
        (3, &["intense"]),
        (3, &["intense", "extreme"]),
        (5, &[]),
    ];
    for (id, tags) in cases {
        assert_eq!(
            matcher.selects(id, tags),
            content.selects(id, tags),
            "{id} {tags:?}"
        );
        assert_eq!(matcher.tags_select(tags), content.tags_select(tags));
    }
}

#[test]
fn membership_rows_say_which_answers_are_by_hand() {
    let mut conn = membership_pack(&[
        ("early", "Early", Some(&["soft"])),
        ("late", "Late", Some(&["kinky"])),
    ]);
    tag_file(&conn, 1, &["kinky"]);
    set(&mut conn, "early", &[1], true);

    assert_eq!(
        stage_membership(&conn, 1).unwrap(),
        [
            StageMembership {
                id: "early".to_string(),
                label: "Early".to_string(),
                member: true,
                overridden: true,
            },
            StageMembership {
                id: "late".to_string(),
                label: "Late".to_string(),
                member: true,
                overridden: false,
            },
        ]
    );
}

// ── Setting membership ───────────────────────────────────────────────────────

#[test]
fn joining_and_leaving_never_touch_tags() {
    let mut conn = membership_pack(&[("all", "All", None), ("peak", "Peak", Some(&["intense"]))]);
    tag_file(&conn, 1, &["intense"]);
    let tags_before = tag_count(&conn);

    set(&mut conn, "all", &[1], false);
    set(&mut conn, "peak", &[1], false);
    set(&mut conn, "peak", &[2], true);

    assert_eq!(tag_count(&conn), tags_before, "no tag was created");
    assert!(
        !row(&conn, 1, "all").member,
        "a stage showing everything can lose a file"
    );
    assert!(!row(&conn, 1, "peak").member);
    assert!(row(&conn, 2, "peak").member);
    assert_eq!(
        crate::behaviour::editor::media_tags(&conn, 1).unwrap(),
        ["intense"],
        "the author's tags are untouched"
    );
}

#[test]
fn an_answer_the_tags_already_give_needs_no_override() {
    let mut conn = membership_pack(&[("peak", "Peak", Some(&["intense"]))]);
    tag_file(&conn, 1, &["intense"]);

    set(&mut conn, "peak", &[1, 2], true);
    let content = selection(&conn, "peak");
    assert_eq!(content.added, [2], "file 1 is in by its tags already");
    assert!(content.removed.is_empty());

    // Taking a file out and putting it back leaves no trace.
    set(&mut conn, "peak", &[1], false);
    assert_eq!(selection(&conn, "peak").removed, [1]);
    set(&mut conn, "peak", &[1], true);
    assert!(selection(&conn, "peak").removed.is_empty());
}

/// One edit over many files reads all their tags at once: each file still gets the override its
/// own tags call for, and the stored rows are exactly the overrides, nothing stale.
#[test]
fn a_batch_gives_each_file_the_override_its_own_tags_call_for() {
    let mut conn = membership_pack(&[("peak", "Peak", Some(&["intense"]))]);
    tag_file(&conn, 1, &["intense"]);
    tag_file(&conn, 3, &["intense", "extreme"]);
    tx_on(&mut conn, |tx| {
        set_stage_exclude_tags(tx, "peak", &["extreme".to_string()]).unwrap()
    });

    set(&mut conn, "peak", &[1, 2, 3], true);
    let content = selection(&conn, "peak");
    assert_eq!(
        content.added,
        [2, 3],
        "1 is in by its tags; 3 is excluded by them"
    );
    assert!(content.removed.is_empty());

    set(&mut conn, "peak", &[1, 2], false);
    let content = selection(&conn, "peak");
    assert_eq!(content.added, [3], "3 was not part of this edit");
    assert_eq!(
        content.removed,
        [1],
        "2 is out by its tags, so its override goes"
    );
    let rows: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM behaviour_stage_media WHERE stage_id = 'peak'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 2);
}

#[test]
fn leaving_one_stage_leaves_only_that_stage() {
    let mut conn = membership_pack(&[
        ("warm", "Warm", Some(&["intense"])),
        ("peak", "Peak", Some(&["intense"])),
    ]);
    tag_file(&conn, 1, &["intense"]);
    set(&mut conn, "warm", &[1], false);
    assert!(!row(&conn, 1, "warm").member);
    assert!(row(&conn, 1, "peak").member);
}

#[test]
fn reset_hands_a_file_back_to_the_tags() {
    let mut conn = membership_pack(&[("peak", "Peak", Some(&["intense"]))]);
    tag_file(&conn, 1, &["intense"]);
    set(&mut conn, "peak", &[1], false);
    set(&mut conn, "peak", &[2], true);

    tx_on(&mut conn, |tx| {
        reset_stage_membership(tx, "peak", &[1, 2]).unwrap()
    });
    let content = selection(&conn, "peak");
    assert!(content.added.is_empty() && content.removed.is_empty());
    assert!(row(&conn, 1, "peak").member);
    assert!(!row(&conn, 2, "peak").member);
}

#[test]
fn a_missing_stage_is_refused() {
    let mut conn = membership_pack(&[("peak", "Peak", None)]);
    let tx = conn.transaction().unwrap();
    assert!(set_stage_membership(&tx, "gone", &[1], true).is_err());
}

// ── Overrides as intent ──────────────────────────────────────────────────────

/// Tagging a file the author added by hand makes the override dormant, not gone: take the tag off
/// again and the file is still in, because the author put it there.
#[test]
fn an_override_the_tags_come_to_agree_with_is_dormant_not_dropped() {
    let mut conn = membership_pack(&[("peak", "Peak", Some(&["intense"]))]);
    set(&mut conn, "peak", &[1], true);

    tag_file(&conn, 1, &["intense"]);
    let dormant = row(&conn, 1, "peak");
    assert!(dormant.member);
    assert!(!dormant.overridden, "the tags say the same now");
    assert_eq!(
        selection(&conn, "peak").added,
        [1],
        "the row is still there"
    );

    untag_file(&conn, 1, "intense");
    let back = row(&conn, 1, "peak");
    assert!(back.member && back.overridden);
}

#[test]
fn rule_edits_leave_overrides_alone() {
    let mut conn = membership_pack(&[("peak", "Peak", Some(&["intense"]))]);
    set(&mut conn, "peak", &[1], true);
    tx_on(&mut conn, |tx| {
        set_stage_content_tags(tx, "peak", None).unwrap();
        set_stage_exclude_tags(tx, "peak", &["extreme".to_string()]).unwrap();
    });
    assert_eq!(selection(&conn, "peak").added, [1]);
}

#[test]
fn a_file_cannot_be_both_added_and_removed() {
    let mut conn = membership_pack(&[("peak", "Peak", None)]);
    let tx = conn.transaction().unwrap();
    assert!(crate::behaviour::db::write_stage_overrides(&tx, "peak", &[1], &[1]).is_err());
}

// ── Stages carry their overrides ─────────────────────────────────────────────

#[test]
fn a_duplicated_stage_keeps_its_overrides() {
    let mut conn = membership_pack(&[("peak", "Peak", Some(&["intense"]))]);
    set(&mut conn, "peak", &[2], true);
    let copy = {
        let tx = conn.transaction().unwrap();
        let copy = crate::behaviour::editor::duplicate_stage(&tx, "peak").unwrap();
        tx.commit().unwrap();
        copy
    };
    assert_eq!(selection(&conn, &copy).added, [2]);
}

#[test]
fn overrides_round_trip_through_the_document() {
    let mut conn = membership_pack(&[("peak", "Peak", Some(&["intense"]))]);
    tag_file(&conn, 1, &["intense"]);
    set(&mut conn, "peak", &[1], false);
    set(&mut conn, "peak", &[2], true);

    let behaviour = crate::behaviour::Behaviour::read(&conn).unwrap();
    tx_on(&mut conn, |tx| behaviour.write(tx).unwrap());
    let stage = &read_stages(&conn).unwrap()[0];
    assert_eq!(stage.content.added, [2]);
    assert_eq!(stage.content.removed, [1]);
}

#[test]
fn removing_a_file_clears_its_overrides() {
    let mut conn = membership_pack(&[("peak", "Peak", None)]);
    set(&mut conn, "peak", &[1], false);
    tx_on(&mut conn, |tx| {
        crate::behaviour::editor::clear_media_slots(tx, &[1]).unwrap()
    });
    assert!(selection(&conn, "peak").removed.is_empty());
}

// ── Switching tag selection on and off ───────────────────────────────────────

#[test]
fn switching_tags_on_starts_from_the_previous_stages_tags_and_creates_none() {
    let mut conn = membership_pack(&[
        ("warm", "Warm", Some(&["soft", "solo"])),
        ("peak", "Peak", None),
    ]);
    tx_on(&mut conn, |tx| {
        set_stage_exclude_tags(tx, "peak", &["solo".to_string()]).unwrap()
    });
    let tags_before = tag_count(&conn);
    tx_on(&mut conn, |tx| {
        set_stage_restricts_content(tx, "peak", true).unwrap()
    });
    assert_eq!(
        selection(&conn, "peak").tags.as_deref(),
        Some(&["soft".to_string()][..]),
        "not `solo`, which this stage excludes"
    );
    assert_eq!(tag_count(&conn), tags_before);
}

#[test]
fn toggling_tags_on_and_off_repeatedly_leaves_nothing_behind() {
    let mut conn = membership_pack(&[("first", "First", None)]);
    let tags_before = tag_count(&conn);
    for _ in 0..3 {
        tx_on(&mut conn, |tx| {
            set_stage_restricts_content(tx, "first", true).unwrap()
        });
        assert_eq!(selection(&conn, "first").tags.as_deref(), Some(&[][..]));
        tx_on(&mut conn, |tx| {
            set_stage_restricts_content(tx, "first", false).unwrap()
        });
        assert_eq!(selection(&conn, "first").tags, None);
    }
    assert_eq!(tag_count(&conn), tags_before);
}

#[test]
fn a_tag_cannot_be_on_both_sides_of_one_stages_selection() {
    let mut conn = membership_pack(&[("peak", "Peak", Some(&["intense"]))]);
    tx_on(&mut conn, |tx| {
        set_stage_exclude_tags(tx, "peak", &["intense".to_string()]).unwrap();
    });
    let stage = &read_stages(&conn).unwrap()[0];
    // Otherwise the stage would claim to select by a tag that also guarantees exclusion, and show
    // nothing carrying it.
    assert_eq!(stage.content.tags.as_deref(), Some(&[][..]));
    assert_eq!(stage.content.exclude, ["intense"]);
}
