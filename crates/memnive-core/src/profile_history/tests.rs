use super::*;
use crate::{Knowledge, KnowledgeRef, testing::TestDb};

fn span(known_from: i64, known_to: Option<i64>) -> RecordPeriod {
    RecordPeriod {
        known_from,
        known_to,
    }
}

fn history(db: &TestDb, scope: ScopeId, entity: EntityId, known_at: Option<i64>) -> ProfileHistory {
    db.profile_history(
        &ProfileHistoryInput {
            known_at,
            ..ProfileHistoryInput::new(scope, entity)
        },
        &Cancel::new(),
    )
    .unwrap()
    .unwrap()
}

#[test]
fn graph_at_each_record_time_follows_the_anchor_and_hides_future_closures() {
    let db = TestDb::new();
    let s = db.scope("history");
    let mem = db.memory(s, "evidence");
    let c1 = db.claim(s, "first", &[mem]);
    let t1 = db.topic(s, "one", &[c1]);
    let e1 = db.entity(s, "first", None, &[(c1, true)]);
    let start = db.last_write_at();
    db.rename_profile(e1, "central");
    let renamed = db.last_write_at();
    let c2 = db.claim(s, "second", &[mem]);
    let t2 = db.topic(s, "two", &[c2]);
    let e2 = db.entity(s, "second", Some("description"), &[(c2, false)]);
    db.join_profile(e2, e1);
    let join2 = db.last_write_at();
    let early = history(&db, s, e1, Some(join2));
    let c3 = db.claim(s, "third", &[mem]);
    let e3 = db.entity(s, "third", None, &[(c3, true)]);
    db.join_profile(e3, e1);
    let join3 = db.last_write_at();
    let c4 = db.claim(s, "fourth", &[mem]);
    let e4 = db.entity(s, "fourth", None, &[(c4, true)]);
    db.join_profile(e2, e4);
    let left = db.last_write_at();
    let now = history(&db, s, e1, None);
    assert_eq!(now, history(&db, s, e3, None));
    assert_eq!(
        now.names,
        [
            ProfileNameHistory {
                name: "first".into(),
                period: span(start, Some(renamed))
            },
            ProfileNameHistory {
                name: "central".into(),
                period: span(renamed, None)
            }
        ]
    );
    assert_eq!(now.known_at, left);
    assert_eq!(
        now.entities
            .iter()
            .map(|e| (e.id, e.present.clone()))
            .collect::<Vec<_>>(),
        [
            (e3, vec![span(join3, None)]),
            (e2, vec![span(join2, Some(left))]),
            (e1, vec![span(start, None)])
        ]
    );
    assert_eq!(now.entities[1].description.as_deref(), Some("description"));
    assert_eq!(
        now.entities[1].claims,
        [EntityClaim {
            claim_id: c2,
            is_target: false
        }]
    );
    assert_eq!(
        now.claims
            .iter()
            .map(|c| (c.claim.id, c.present.clone()))
            .collect::<Vec<_>>(),
        [
            (c1, vec![span(start, None)]),
            (c2, vec![span(join2, Some(left))]),
            (c3, vec![span(join3, None)])
        ]
    );
    assert_eq!(
        now.claims[1].others,
        [OtherEntity {
            id: e2,
            name: "second".into(),
            profile_name: Some("fourth".into())
        }]
    );
    for c in &now.claims {
        assert_eq!(
            db.get_knowledge(s, KnowledgeRef::Claim(c.claim.id), left, &Cancel::new())
                .unwrap(),
            Some(Knowledge::Claim(c.claim.clone()))
        );
    }
    assert_eq!(
        now.topics
            .iter()
            .map(|t| (t.id, t.claims.clone(), t.present.clone()))
            .collect::<Vec<_>>(),
        [
            (t1, vec![c1], vec![span(start, None)]),
            (t2, vec![c2], vec![span(join2, Some(left))])
        ]
    );
    assert_eq!(early, history(&db, s, e1, Some(join2)));
    assert_eq!(
        early.entities.iter().map(|e| e.id).collect::<Vec<_>>(),
        [e2, e1]
    );
    assert_eq!(early.claims[1].present, [span(join2, None)]);
    assert_eq!(early.topics[1].present, [span(join2, None)]);
    let moved = history(&db, s, e2, None);
    assert_eq!(
        moved.entities.iter().map(|e| e.id).collect::<Vec<_>>(),
        [e2, e4]
    );
    assert_eq!(
        moved.claims.iter().map(|c| c.claim.id).collect::<Vec<_>>(),
        [c2, c4]
    );
    assert_eq!(moved.topics[0].present, [span(left, None)]);
    assert_eq!(history(&db, s, e1, Some(left)), now);
    db.join_profile(e2, e1);
    let back = db.last_write_at();
    assert_eq!(
        history(&db, s, e1, None).entities[0].present,
        [span(join2, Some(left)), span(back, None)]
    );
}

#[test]
fn merging_pages_recovers_shared_claims_and_topics() {
    let db = TestDb::new();
    let s = db.scope("pages");
    let m = db.memory(s, "evidence");
    let shared = db.claim(s, "shared", &[m]);
    let a = db.claim(s, "a", &[m]);
    let b = db.claim(s, "b", &[m]);
    let e1 = db.entity(s, "first", None, &[(shared, true), (a, false)]);
    let e2 = db.entity(s, "second", None, &[(shared, false), (b, true)]);
    db.join_profile(e2, e1);
    let topic = db.topic(s, "shared topic", &[shared, a, b]);
    let published = db.last_write_at();
    let all = history(&db, s, e1, None);
    assert_eq!(all.topics[0].id, topic);
    assert_eq!(all.topics[0].present, [span(published, None)]);
    let mut input = ProfileHistoryInput {
        limit: Some(1),
        ..ProfileHistoryInput::new(s, e1)
    };
    let page = db.profile_history(&input, &Cancel::new()).unwrap().unwrap();
    input.cursor = Some(page.next_cursor.clone().unwrap());
    input.limit = Some(2);
    let last = db.profile_history(&input, &Cancel::new()).unwrap().unwrap();
    assert_eq!(page.entities, all.entities[..1]);
    assert_eq!(last.entities, all.entities[1..]);
    assert!(last.next_cursor.is_none());
    assert_eq!(page.names, last.names);
    assert_eq!(
        page.claims.iter().map(|c| c.claim.id).collect::<Vec<_>>(),
        [shared, b]
    );
    assert_eq!(
        last.claims.iter().map(|c| c.claim.id).collect::<Vec<_>>(),
        [shared, a]
    );
    assert_eq!(page.topics[0].claims, [shared, b]);
    assert_eq!(last.topics[0].claims, [shared, a]);
    assert_eq!(all.topics[0].claims, [shared, a, b]);
    assert_eq!(page.topics[0].present, all.topics[0].present);
    assert_eq!(last.topics[0].present, all.topics[0].present);
    assert!(page.claims[0].others.is_empty());
    for full in &all.claims {
        let mut combined = Vec::new();
        for c in page
            .claims
            .iter()
            .chain(&last.claims)
            .filter(|c| c.claim.id == full.claim.id)
        {
            combined.extend(&c.present);
        }
        period::merge(&mut combined);
        assert_eq!(combined, full.present);
    }
}

#[test]
fn former_member_does_not_gain_a_claim_from_another_member_on_the_page() {
    let db = TestDb::new();
    let s = db.scope("late publication");
    let m = db.memory(s, "evidence");
    let claim = db.claim(s, "shared", &[m]);
    let anchor = db.entity(s, "anchor", None, &[(claim, true)]);
    let former = db.entity(s, "former", None, &[(claim, false)]);
    let destination = db.entity(s, "other profile", None, &[(claim, false)]);
    db.join_profile(former, anchor);
    db.join_profile(former, destination);
    let left = db.last_write_at();
    let cancel = Cancel::new();
    // Publication at the exclusive end of this member's final period does not overlap it.
    db.write(&cancel, |w| {
        w.execute(
            "UPDATE claim SET known_from = ? WHERE claim_id = ?",
            rusqlite::params![left, claim],
        )?;
        Ok(())
    })
    .unwrap();
    let all = history(&db, s, anchor, None);
    let mut input = ProfileHistoryInput::new(s, anchor);
    input.limit = Some(1);
    let first = db.profile_history(&input, &cancel).unwrap().unwrap();
    assert_eq!(first.entities[0].id, former);
    assert!(first.entities[0].claims.is_empty());
    assert_eq!(first.entities[0], all.entities[0]);
    assert_eq!(all.entities[1].claims[0].claim_id, claim);
}

#[test]
fn claim_budget_counts_distinct_claims_and_keeps_an_oversized_first_entity_whole() {
    let db = TestDb::new();
    let s = db.scope("large");
    let m = db.memory(s, "evidence");
    let claims = (0..=CLAIM_LIMIT)
        .map(|_| (db.claim(s, "claim", &[m]), true))
        .collect::<Vec<_>>();
    let big = db.entity(s, "large", None, &claims);
    let small = db.entity(s, "two", None, &claims[..2]);
    let common = db.entity(s, "shared", None, &claims[..CLAIM_LIMIT]);
    db.join_profile(common, big);
    db.join_profile(small, big);
    let page = history(&db, s, big, None);
    assert_eq!(
        page.entities.iter().map(|e| e.id).collect::<Vec<_>>(),
        [small, common]
    );
    assert_eq!(page.claims.len(), CLAIM_LIMIT);
    let input = ProfileHistoryInput {
        cursor: Some(page.next_cursor.unwrap()),
        ..ProfileHistoryInput::new(s, big)
    };
    let last = db.profile_history(&input, &Cancel::new()).unwrap().unwrap();
    assert_eq!(last.entities[0].id, big);
    assert_eq!(last.entities[0].claims.len(), CLAIM_LIMIT + 1);
    assert_eq!(last.claims.len(), CLAIM_LIMIT + 1);
    assert!(last.next_cursor.is_none());
}

#[test]
fn forgetting_anchor_erases_its_names_and_only_surviving_edges_contribute_periods() {
    let db = TestDb::new();
    let s = db.scope("forget");
    let cancel = Cancel::new();
    let m1 = db.memory(s, "first");
    let m2 = db.memory(s, "second");
    let m3 = db.memory(s, "third");
    let c1 = db.claim(s, "one", &[m1]);
    let c2 = db.claim(s, "two", &[m2]);
    let c3 = db.claim(s, "three", &[m3]);
    let root = db.entity(s, "root", None, &[(c1, true), (c3, false)]);
    db.rename_profile(root, "lost");
    let surviving = db.entity(s, "survivor", None, &[(c2, true)]);
    db.join_profile(surviving, root);
    let at = db.last_write_at();
    let mut input = ProfileHistoryInput {
        limit: Some(1),
        known_at: Some(at),
        ..ProfileHistoryInput::new(s, root)
    };
    input.cursor = Some(
        db.profile_history(&input, &cancel)
            .unwrap()
            .unwrap()
            .next_cursor
            .unwrap(),
    );
    db.forget(s, &[m1], &cancel).unwrap();
    assert!(db.profile_history(&input, &cancel).unwrap().is_none());
    let after = history(&db, s, surviving, Some(at));
    assert!(after.names.is_empty());
    assert_eq!(after.entities.len(), 1);
    assert_eq!(after.entities[0].id, surviving);
    assert_eq!(after.claims.len(), 1);
    assert_eq!(after.claims[0].claim.id, c2);
    assert!(
        db.get_knowledge(s, KnowledgeRef::Claim(c3), at, &cancel)
            .unwrap()
            .is_some()
    );
}

#[test]
fn missing_anchor_validation_and_corrupt_membership() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("known");
    let m = db.memory(scope, "source");
    let c = db.claim(scope, "claim", &[m]);
    let before = db.last_write_at();
    let e = db.entity(scope, "anchor", None, &[(c, true)]);
    let other = db.entity(scope, "other", None, &[(c, true)]);
    let base = ProfileHistoryInput::new(scope, e);
    for input in [
        ProfileHistoryInput {
            entity: EntityId::random(),
            ..base.clone()
        },
        ProfileHistoryInput {
            scope_id: db.scope("other"),
            ..base.clone()
        },
        ProfileHistoryInput {
            known_at: Some(before),
            ..base.clone()
        },
    ] {
        assert!(db.profile_history(&input, &cancel).unwrap().is_none());
    }
    for limit in [0, 101] {
        assert!(matches!(
            db.profile_history(
                &ProfileHistoryInput {
                    limit: Some(limit),
                    ..base.clone()
                },
                &cancel
            ),
            Err(Error::Invalid(_))
        ));
    }
    assert!(matches!(
        db.profile_history(
            &ProfileHistoryInput {
                scope_id: ScopeId::random(),
                ..base.clone()
            },
            &cancel
        ),
        Err(Error::UnknownScope)
    ));
    assert!(matches!(
        db.profile_history(
            &ProfileHistoryInput {
                known_at: Some(-1),
                ..base.clone()
            },
            &cancel
        ),
        Err(Error::Invalid(_))
    ));
    // A published Entity without membership cannot be built through the Writer.
    db.write(&cancel,|w| {
        w.execute("DELETE FROM entity_profile_member WHERE entity_row_id=(SELECT row_id FROM entity WHERE entity_id=?)",[other])?;
        Ok(())
    }).unwrap();
    for anchor in [e, other] {
        assert!(matches!(
            db.profile_history(&ProfileHistoryInput::new(scope, anchor), &cancel),
            Err(Error::Corrupt(_))
        ));
    }
    cancel.cancel();
    assert!(matches!(
        db.profile_history(
            &ProfileHistoryInput {
                limit: Some(0),
                ..base
            },
            &cancel
        ),
        Err(Error::Cancelled)
    ));
}

#[test]
fn late_topics_require_overlap_with_a_returned_claim() {
    let db = TestDb::new();
    let scope = db.scope("overlap");
    let evidence = db.memory(scope, "evidence");
    let root_claim = db.claim(scope, "root", &[evidence]);
    let old_claim = db.claim(scope, "visitor", &[evidence]);
    let outside_claim = db.claim(scope, "elsewhere", &[evidence]);
    let root = db.entity(scope, "root", None, &[(root_claim, true)]);
    let visitor = db.entity(scope, "visitor", None, &[(old_claim, true)]);
    let outside = db.entity(scope, "outside", None, &[(outside_claim, true)]);
    db.join_profile(visitor, root);
    db.join_profile(visitor, outside);
    let _empty = db.topic(scope, "after exit", &[old_claim]);
    let mixed = db.topic(scope, "mixed", &[old_claim, root_claim]);
    let published = db.last_write_at();
    let result = history(&db, scope, root, None);
    assert_eq!(result.topics.len(), 1);
    assert_eq!(result.topics[0].id, mixed);
    assert_eq!(result.topics[0].claims, [root_claim]);
    assert_eq!(result.topics[0].present, [span(published, None)]);
}
