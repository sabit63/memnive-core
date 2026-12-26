use super::*;
use crate::{ClaimId, InputId, ProfileHistoryInput, testing::TestDb};

fn member(
    db: &TestDb,
    scope: ScopeId,
    name: &str,
    desc: Option<&str>,
) -> (EntityId, InputId, ClaimId) {
    let memory = db.memory(scope, name);
    let claim = db.claim(scope, name, &[memory]);
    (
        db.entity(scope, name, desc, &[(claim, true)]),
        memory,
        claim,
    )
}

#[test]
fn listing_uses_current_members_for_ranking_and_one_member_or_name_for_all_words() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("read");
    let other = db.scope("other");
    let _ = member(&db, other, "alpha beta", None);
    let (old, _, _) = member(&db, scope, "alpha", Some("beta"));
    let original = db.last_write_at();
    db.rename_profile(old, "harbor");
    let (new, _, _) = member(&db, scope, "gamma", None);
    let before = db.last_write_at();
    let (single, _, _) = member(&db, scope, "alpha beta", None);
    db.join_profile(new, old);
    let joined = db.last_write_at();
    let list = |words: Option<&str>, at| {
        db.profiles(
            &ProfilesInput {
                scope_ids: vec![scope],
                words: words.map(str::to_owned),
                known_at: at,
                ..Default::default()
            },
            &cancel,
        )
        .unwrap()
        .hits
    };
    assert!(list(Some("harbor"), Some(original)).is_empty());
    assert_eq!(list(None, Some(original))[0].name.as_deref(), Some("alpha"));
    let all = list(None, None);
    assert_eq!(
        all.iter()
            .map(|h| (h.entity, h.entities))
            .collect::<Vec<_>>(),
        [(new, 2), (single, 1)]
    );
    assert_eq!(all[0].at, joined);
    assert_eq!(all[0].name.as_deref(), Some("harbor"));
    assert_eq!(list(Some("harbor"), None), all[..1]);
    assert!(list(Some("alpha gamma"), None).is_empty());
    let past = list(None, Some(before));
    assert_eq!(
        past.iter()
            .map(|h| (h.entity, h.entities))
            .collect::<Vec<_>>(),
        [(new, 1), (old, 1)]
    );
    assert_eq!(past[0].name.as_deref(), Some("gamma"));

    let mut input = ProfilesInput {
        scope_ids: vec![scope, scope],
        words: Some("alpha beta".into()),
        limit: Some(1),
        ..Default::default()
    };
    let first = db.profiles(&input, &cancel).unwrap();
    assert_eq!(
        (
            first.hits[0].entity,
            first.hits[0].entity_name.as_str(),
            first.hits[0].at
        ),
        (old, "alpha", joined)
    );
    input.scope_ids = vec![scope];
    input.limit = Some(100);
    input.cursor = Some(first.next_cursor.unwrap());
    let last = db.profiles(&input, &cancel).unwrap();
    assert_eq!(last.hits, all[1..]);
    assert!(last.next_cursor.is_none());
}

#[test]
fn forgetting_the_ordering_member_can_repeat_a_profile_or_remove_a_name_match() {
    let db = TestDb::new();
    let scope = db.scope("forget");
    let (old, _, _) = member(&db, scope, "old", None);
    let (creator, creator_mem, _) = member(&db, scope, "creator", None);
    db.rename_profile(creator, "harbor");
    let (survivor, _, _) = member(&db, scope, "survivor", None);
    db.join_profile(survivor, creator);
    let (new, mem, _) = member(&db, scope, "harbor", None);
    db.join_profile(new, old);
    let cancel = Cancel::new();
    let mut input = ProfilesInput {
        scope_ids: vec![scope],
        limit: Some(1),
        ..Default::default()
    };
    let first = db.profiles(&input, &cancel).unwrap();
    assert_eq!(first.hits[0].entity, new);
    input.cursor = Some(first.next_cursor.unwrap());
    let mut by_name = ProfilesInput {
        cursor: None,
        words: Some("harbor".into()),
        ..input.clone()
    };
    by_name.cursor = Some(db.profiles(&by_name, &cancel).unwrap().next_cursor.unwrap());
    db.forget(scope, &[mem, creator_mem], &cancel).unwrap();
    assert!(db.profiles(&by_name, &cancel).unwrap().hits.is_empty());
    input.limit = Some(20);
    let rest = db.profiles(&input, &cancel).unwrap();
    assert_eq!(
        rest.hits.iter().map(|h| h.entity).collect::<Vec<_>>(),
        [survivor, old]
    );
    assert_eq!(rest.hits[0].name, None);
}

#[test]
fn cursor_errors_restore_and_deleted_scopes_for_both_reads() {
    let mut db = TestDb::new();
    let kept = db.scope("keep");
    let removed = db.scope("remove");
    let (single, _, _) = member(&db, kept, "single", None);
    let (root, _, _) = member(&db, removed, "root", None);
    let (leaf, _, _) = member(&db, removed, "leaf", None);
    db.join_profile(leaf, root);
    let cancel = Cancel::new();
    let future = Some(i64::MAX);
    let mut list = ProfilesInput {
        scope_ids: vec![removed, kept],
        limit: Some(1),
        known_at: future,
        ..Default::default()
    };
    let mut hist = ProfileHistoryInput {
        limit: Some(1),
        known_at: future,
        ..ProfileHistoryInput::new(removed, root)
    };
    let first = db.profiles(&list, &cancel).unwrap();
    list.cursor = Some(first.next_cursor.unwrap());
    hist.cursor = Some(
        db.profile_history(&hist, &cancel)
            .unwrap()
            .unwrap()
            .next_cursor
            .unwrap(),
    );
    for wrong in [None, Some(first.known_at)] {
        assert!(matches!(
            db.profiles(
                &ProfilesInput {
                    known_at: wrong,
                    ..list.clone()
                },
                &cancel
            ),
            Err(Error::KnownAtMismatch)
        ));
        assert!(matches!(
            db.profile_history(
                &ProfileHistoryInput {
                    known_at: wrong,
                    ..hist.clone()
                },
                &cancel
            ),
            Err(Error::KnownAtMismatch)
        ));
    }
    assert!(matches!(
        db.profile_history(
            &ProfileHistoryInput {
                entity: leaf,
                ..hist.clone()
            },
            &cancel
        ),
        Err(Error::InvalidCursor)
    ));
    assert!(matches!(
        db.profiles(
            &ProfilesInput {
                words: Some("".into()),
                ..list.clone()
            },
            &cancel
        ),
        Err(Error::Invalid(invalid)) if invalid.field == "words"
    ));
    for cursor in [
        hist.cursor.clone(),
        Some("bad".into()),
        Some(format!("{:1025}", list.cursor.as_deref().unwrap())),
    ] {
        assert!(matches!(
            db.profiles(
                &ProfilesInput {
                    cursor,
                    ..list.clone()
                },
                &cancel
            ),
            Err(Error::InvalidCursor)
        ));
    }
    for cursor in [list.cursor.clone(), Some("bad".into())] {
        assert!(matches!(
            db.profile_history(
                &ProfileHistoryInput {
                    cursor,
                    ..hist.clone()
                },
                &cancel
            ),
            Err(Error::InvalidCursor)
        ));
    }
    let backup = db.directory().join("original.db");
    db.backup(&backup, &cancel).unwrap();
    db.delete_scope(removed, &cancel).unwrap();
    list.scope_ids.reverse();
    assert_eq!(db.profiles(&list, &cancel).unwrap().hits[0].entity, single);
    assert!(db.profile_history(&hist, &cancel).unwrap().is_none());
    db.close();
    Core::restore(db.db_path(), backup).unwrap();
    db.reopen();
    assert!(matches!(
        db.profiles(&list, &cancel),
        Err(Error::CursorExpired)
    ));
    assert!(matches!(
        db.profile_history(&hist, &cancel),
        Err(Error::CursorExpired)
    ));
}

#[test]
fn validates_arguments_before_returning_empty_results() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let mut input = ProfilesInput::default();
    assert!(db.profiles(&input, &cancel).unwrap().hits.is_empty());
    for limit in [0, 101] {
        input.limit = Some(limit);
        assert!(matches!(
            db.profiles(&input, &cancel),
            Err(Error::Invalid(_))
        ));
    }
    input.limit = None;
    for word in ["", "a\0b"] {
        input.words = Some(word.into());
        assert!(matches!(
            db.profiles(&input, &cancel),
            Err(Error::Invalid(_))
        ));
    }
    input.words = Some("!!!".into());
    input.known_at = Some(-1);
    assert!(matches!(
        db.profiles(&input, &cancel),
        Err(Error::Invalid(_))
    ));
    input.scope_ids = vec![ScopeId::random()];
    assert!(matches!(
        db.profiles(&input, &cancel),
        Err(Error::UnknownScope)
    ));
    input.known_at = None;
    input.scope_ids = vec![db.scope("empty terms")];
    assert!(db.profiles(&input, &cancel).unwrap().hits.is_empty());
    cancel.cancel();
    input.limit = Some(0);
    assert!(matches!(
        db.profiles(&input, &cancel),
        Err(Error::Cancelled)
    ));
}

#[test]
fn simultaneous_joins_page_by_ordering_row_and_omit_a_zero_length_visit() {
    use crate::entity_profiles::{Membership, move_to};
    let db = TestDb::new();
    let s = db.scope("ties");
    let (a, _, _) = member(&db, s, "match one", None);
    let (b, _, _) = member(&db, s, "match two", None);
    let (third, _, _) = member(&db, s, "third", None);
    let (fourth, _, _) = member(&db, s, "fourth", None);
    let cancel = Cancel::new();
    // The single-Entity fixture starts a new transaction for every move. Use the
    // same membership writer in one transaction to exercise equal record times.
    db.write(&cancel, |w| {
        let membership = |id| {
            w.query_row(
                "SELECT e.row_id, m.row_id, m.profile_row_id FROM entity e
             JOIN entity_profile_member m ON m.entity_row_id = e.row_id
             WHERE e.entity_id = ? AND m.known_to IS NULL",
                [id],
                |row| {
                    Ok((
                        row.get(0)?,
                        Membership {
                            row: row.get(1)?,
                            profile: row.get(2)?,
                        },
                    ))
                },
            )
        };
        for (from, to) in [(third, b), (fourth, b), (fourth, a)] {
            let (entity, current) = membership(from)?;
            let (_, destination) = membership(to)?;
            move_to(w, current, entity, destination.profile)?;
        }
        Ok(())
    })
    .unwrap();
    let mut input = ProfilesInput {
        scope_ids: vec![s],
        words: Some("match".into()),
        limit: Some(1),
        ..Default::default()
    };
    let first = db.profiles(&input, &cancel).unwrap();
    assert_eq!(first.hits[0].entity, a);
    input.cursor = Some(first.next_cursor.unwrap());
    let last = db.profiles(&input, &cancel).unwrap();
    assert_eq!(last.hits[0].entity, b);
    assert_eq!(first.hits[0].at, last.hits[0].at);
    assert!(last.next_cursor.is_none());
    let history = db
        .profile_history(&ProfileHistoryInput::new(s, b), &cancel)
        .unwrap()
        .unwrap();
    assert_eq!(
        history.entities.iter().map(|e| e.id).collect::<Vec<_>>(),
        [third, b]
    );
}
