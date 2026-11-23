use rusqlite::{named_params, params};

use super::visibility::open_at;
use super::*;
use crate::error::Error;
use crate::model::{ClaimDecision, TimeAxis};
use crate::testing::{TestClaim, TestDb};

#[test]
fn profile_members_are_loaded_by_profile_row_then_entity_rowid() {
    let db = TestDb::new();
    let scope = db.scope("profile plan");
    let details = db
        .read(&Cancel::new(), |reader| {
            let sql = format!("EXPLAIN QUERY PLAN {}", read::profile_members_sql());
            let mut statement = reader.prepare(&sql)?;
            let rows = statement.query_map(
                named_params! { ":row": 1_i64, ":scope": scope, ":known_at": i64::MAX },
                |row| row.get::<_, String>(3),
            )?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap();

    assert!(
        details
            .iter()
            .all(|detail| !detail.contains("entity_by_scope")),
        "unexpected Scope index: {details:?}"
    );
    assert!(
        details
            .iter()
            .all(|detail| !detail.contains("USE TEMP B-TREE")),
        "unexpected temporary sort: {details:?}"
    );
    let member = details
        .iter()
        .position(|detail| detail.contains("SEARCH m") && detail.contains("profile_row_id=?"))
        .expect("members should be selected by profile row");
    let entity = details
        .iter()
        .position(|detail| detail.contains("SEARCH e") && detail.contains("rowid=?"))
        .expect("Entities should be selected by rowid");
    assert!(
        member < entity,
        "members must precede Entity lookup: {details:?}"
    );
}

#[test]
fn claim_returns_stored_boundaries_and_evidence_in_citation_order() {
    let db = TestDb::new();
    let scope = db.scope("claim");
    let first = db.memory(scope, "first");
    let second = db.memory(scope, "二😀三");
    let evidence = [second, first];
    let mut claim = TestClaim::new(scope, "a statement", &evidence);
    claim.position = Some(Position::Proposed);
    let id = db.claim_with(&claim);
    let known_from = db.query_i64("SELECT last_write_at FROM core_state");
    let absolute = TimeBound::Absolute {
        value: "2026-02-01".into(),
        basis: 1,
        resolved_at: Some(1_769_904_000_000),
    };
    let relative = TimeBound::Relative {
        basis: 0,
        offset_days: -2,
        resolved_at: None,
    };
    db.claim_time(id, TimeAxis::ValidFrom, &relative);
    db.claim_time(id, TimeAxis::ValidTo, &TimeBound::Unbounded);
    db.claim_time(id, TimeAxis::OccurredFrom, &absolute);
    db.claim_time(id, TimeAxis::OccurredTo, &TimeBound::Unknown);
    db.write(&Cancel::new(), |w| {
        w.execute(
            "UPDATE claim_evidence SET start_char = 1 WHERE position = 0
             AND claim_row_id = (SELECT row_id FROM claim WHERE claim_id = ?)",
            [id],
        )?;
        Ok(())
    })
    .unwrap();

    assert_eq!(
        db.get_knowledge(scope, KnowledgeRef::Claim(id), known_from, &Cancel::new())
            .unwrap(),
        Some(Knowledge::Claim(ClaimView {
            id,
            text: "a statement".into(),
            position: Some(Position::Proposed),
            valid_from: relative,
            valid_to: TimeBound::Unbounded,
            occurred: Some((absolute, TimeBound::Unknown)),
            evidence: vec![
                EvidenceSpan {
                    input_id: second,
                    start_char: 1,
                    end_char: 3
                },
                EvidenceSpan {
                    input_id: first,
                    start_char: 0,
                    end_char: 5
                },
            ],
            known_from,
        })),
    );
}

#[test]
fn topic_returns_members_in_claim_row_order() {
    let db = TestDb::new();
    let scope = db.scope("topic");
    let memory = db.memory(scope, "evidence");
    let first = db.claim(scope, "first", &[memory]);
    let second = db.claim(scope, "second", &[memory]);
    let id = db.topic(scope, "topic heading", &[second, first]);
    let known_from = db.query_i64("SELECT last_write_at FROM core_state");
    assert_eq!(
        db.get_knowledge(scope, KnowledgeRef::Topic(id), i64::MAX, &Cancel::new())
            .unwrap(),
        Some(Knowledge::Topic(TopicView {
            id,
            title: "topic heading".into(),
            category: TopicCategory::Semantic,
            claims: vec![
                TopicClaim {
                    claim_id: first,
                    text: "first".into()
                },
                TopicClaim {
                    claim_id: second,
                    text: "second".into()
                },
            ],
            known_from,
        })),
    );
}

#[test]
fn public_knowledge_requires_a_known_scope_and_a_visible_row() {
    let db = TestDb::new();
    let scope = db.scope("owner");
    let other = db.scope("other");
    let memory = db.memory(scope, "evidence");
    let claim = db.claim(scope, "statement", &[memory]);
    let topic = db.topic(scope, "title", &[claim]);
    let entity = db.entity(scope, "name", None, &[(claim, true)]);
    let cancel = Cancel::new();
    for (record, table) in [
        (KnowledgeRef::Claim(claim), "claim"),
        (KnowledgeRef::Topic(topic), "topic"),
        (KnowledgeRef::Entity(entity), "entity"),
    ] {
        let published = db.query_i64(&format!("SELECT known_from FROM {table}"));
        assert!(
            db.get_knowledge(scope, record, published - 1, &cancel)
                .unwrap()
                .is_none()
        );
        assert!(
            db.get_knowledge(scope, record, published, &cancel)
                .unwrap()
                .is_some()
        );
        assert!(
            db.get_knowledge(other, record, i64::MAX, &cancel)
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            db.get_knowledge(ScopeId::random(), record, i64::MAX, &cancel),
            Err(Error::UnknownScope)
        ));
    }
    assert!(
        db.get_knowledge(
            scope,
            KnowledgeRef::Claim(ClaimId::random()),
            i64::MAX,
            &cancel
        )
        .unwrap()
        .is_none()
    );
    let Some(Knowledge::Claim(view)) = db
        .get_knowledge(scope, KnowledgeRef::Claim(claim), i64::MAX, &cancel)
        .unwrap()
    else {
        panic!("published Claim missing");
    };
    assert_eq!(
        (view.position, view.valid_from, view.valid_to, view.occurred),
        (None, TimeBound::Unknown, TimeBound::Unknown, None)
    );

    let evidence = [memory];
    let mut draft = TestClaim::new(scope, "draft", &evidence);
    draft.published = false;
    let draft_claim = db.claim_with(&draft);
    db.write(&cancel, |w| {
        w.execute(
            "UPDATE topic SET known_from = NULL WHERE topic_id = ?",
            [topic],
        )?;
        w.execute(
            "UPDATE entity SET known_from = NULL WHERE entity_id = ?",
            [entity],
        )?;
        Ok(())
    })
    .unwrap();
    for draft in [
        KnowledgeRef::Claim(draft_claim),
        KnowledgeRef::Topic(topic),
        KnowledgeRef::Entity(entity),
    ] {
        assert!(
            db.get_knowledge(scope, draft, i64::MAX, &cancel)
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn entity_reads_the_profile_open_at_the_requested_time() {
    let db = TestDb::new();
    let scope = db.scope("profile");
    let memory = db.memory(scope, "evidence");
    let first = db.claim(scope, "first", &[memory]);
    let second = db.claim(scope, "second", &[memory]);
    let a = db.entity(
        scope,
        "name",
        Some("description"),
        &[(first, true), (second, false)],
    );
    let known_from = db.query_i64("SELECT last_write_at FROM core_state");
    let b = db.entity(scope, "alias", None, &[(first, true)]);
    db.rename_profile(a, "old profile");
    let old_name = db.query_i64("SELECT last_write_at FROM core_state");
    db.rename_profile(a, "new profile");
    let new_name = db.query_i64("SELECT last_write_at FROM core_state");
    db.join_profile(b, a);
    let joined = db.query_i64("SELECT last_write_at FROM core_state");
    let cancel = Cancel::new();
    let read = |at| {
        let Some(Knowledge::Entity(view)) = db
            .get_knowledge(scope, KnowledgeRef::Entity(a), at, &cancel)
            .unwrap()
        else {
            panic!("published Entity missing at {at}");
        };
        view
    };
    assert_eq!(
        read(known_from).profile,
        ProfileView {
            name: Some("name".into()),
            description: Some("description".into()),
            members: vec![a],
        }
    );
    let expected = EntityView {
        id: a,
        name: "name".into(),
        description: Some("description".into()),
        claims: vec![
            EntityClaim {
                claim_id: first,
                is_target: true,
            },
            EntityClaim {
                claim_id: second,
                is_target: false,
            },
        ],
        profile: ProfileView {
            name: Some("old profile".into()),
            description: Some("description".into()),
            members: vec![a],
        },
        known_from,
    };
    assert_eq!(read(old_name), expected);
    assert_eq!(read(new_name - 1), expected);
    assert_eq!(read(new_name).profile.name.as_deref(), Some("new profile"));
    assert_eq!(read(joined - 1).profile.members, [a]);
    assert_eq!(
        read(joined).profile,
        ProfileView {
            name: Some("new profile".into()),
            description: Some("description".into()),
            members: vec![a, b],
        }
    );
    assert_eq!(read(i64::MAX), read(joined));
}

#[test]
fn judgment_visibility_includes_opening_but_excludes_closing() {
    let db = TestDb::new();
    let scope = db.scope("judgment");
    let memory = db.memory(scope, "evidence");
    let first = db.claim(scope, "first", &[memory]);
    let second = db.claim(scope, "second", &[memory]);
    db.claim_judgment(second, first, ClaimDecision::Corrects);
    let cancel = Cancel::new();
    let table = "claim_judgment";
    {
        let opened = db.query_i64(&format!("SELECT known_from FROM {table}"));
        let present = |at| {
            db.read(&cancel, |r| {
                let at = db::known_at(r, Some(at))?;
                let query = format!(
                    "SELECT EXISTS (SELECT 1 FROM {table} AS j WHERE {})",
                    open_at("j")
                );
                Ok(r.query_row(&query, params![at], |row| row.get::<_, bool>(0))?)
            })
            .unwrap()
        };
        assert!(!present(opened - 1));
        assert!(present(opened));
        assert!(present(i64::MAX));
        let closed = db
            .write(&cancel, |w| {
                let now = w.now();
                w.execute(&format!("UPDATE {table} SET known_to = ?"), [now])?;
                Ok(now)
            })
            .unwrap();
        assert!(present(closed - 1));
        assert!(!present(closed));
        assert!(!present(i64::MAX));
    }
}
