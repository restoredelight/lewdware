use super::{pack, store};
use crate::behaviour::schema::{Behaviour, Caption, Timeline};

/// The point of the whole step: a slot is a foreign key now, so pointing one at media the pack
/// does not have is refused by the database rather than discovered later.
#[test]
fn a_slot_cannot_point_at_media_the_pack_does_not_have() {
    let mut conn = pack();
    let behaviour = Behaviour {
        content: crate::behaviour::Content {
            wallpaper: Some(404),
            ..Default::default()
        },
        ..Behaviour::new()
    };
    let tx = conn.transaction().unwrap();
    let error = behaviour.write(&tx).unwrap_err();
    assert!(
        error.to_string().to_lowercase().contains("foreign key"),
        "unexpected error: {error}"
    );
}

/// Nothing is left in `pack_data`: the document is rows, end to end.
#[test]
fn the_document_no_longer_touches_pack_data() {
    let mut conn = pack();
    let behaviour = Behaviour {
        content: crate::behaviour::Content {
            captions: vec![Caption {
                id: 1,
                text: "Obey.".to_string(),
                tags: vec!["kinky".to_string()],
            }],
            wallpaper: Some(1),
            ..Default::default()
        },
        timeline: Some(Timeline::default()),
    };
    store(&mut conn, &behaviour);

    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM pack_data", [], |row| row.get(0))
        .unwrap();
    assert_eq!(rows, 0, "the behaviour blob is gone, not merely smaller");
    assert_eq!(Behaviour::read(&conn).unwrap(), behaviour);
}
