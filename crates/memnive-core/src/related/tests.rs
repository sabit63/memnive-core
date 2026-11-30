use std::collections::HashSet;

use rusqlite::named_params;

use super::*;
use crate::find::FindRecord;
use crate::ids::{ClaimId, EntityId, InputId};
use crate::model::{ClaimDecision, TopicCategory};
use crate::search::{SearchConditions, SearchInput, SearchScope};
use crate::testing::{TestClaim, TestDb, TestMemory};

fn last_write(db: &TestDb) -> i64 {
    db.query_i64("SELECT last_write_at FROM core_state")
}

fn memory_at(db: &TestDb, scope: ScopeId, body: &str, at: i64) -> InputId {
    db.memory_with(&TestMemory {
        occurred_at: Some(at),
        ..TestMemory::new(scope, body)
    })
}

fn reference(hit: &FindHit) -> SearchRef {
    match &hit.record {
        FindRecord::Memory(attributes) => SearchRef::Memory(attributes.input_id),
        FindRecord::Claim { id, .. } => SearchRef::Claim(*id),
        FindRecord::Topic { id, .. } => SearchRef::Topic(*id),
        FindRecord::Entity { id } => SearchRef::Entity(*id),
    }
}

fn references(output: &RelatedOutput) -> Vec<SearchRef> {
    output.hits.iter().map(reference).collect()
}

fn related(db: &TestDb, input: &RelatedInput) -> RelatedOutput {
    db.related(input, &Cancel::new()).unwrap()
}

/// Every step from `record`, on one page.
fn steps(db: &TestDb, scope: ScopeId, record: SearchRef) -> HashSet<SearchRef> {
    let output = related(
        db,
        &RelatedInput {
            limit: Some(100),
            ..RelatedInput::new(scope, record)
        },
    );
    assert!(output.next_cursor.is_none());
    let steps: HashSet<_> = references(&output).into_iter().collect();
    assert_eq!(steps.len(), output.hits.len(), "a step is listed twice");
    steps
}

/// Follows the cursor from the first page to the last.
fn every_page(db: &TestDb, mut input: RelatedInput) -> Vec<Vec<SearchRef>> {
    let mut pages = Vec::new();
    loop {
        let page = related(db, &input);
        pages.push(references(&page));
        match page.next_cursor {
            Some(cursor) => input.cursor = Some(cursor),
            None => return pages,
        }
    }
}

/// The records `search` keeps with `related_to`, when every record matches.
fn related_to(db: &TestDb, scope: ScopeId, record: SearchRef) -> HashSet<SearchRef> {
    let output = db
        .search(
            &SearchInput {
                scope_ids: vec![scope],
                query: "needle".into(),
                scope: SearchScope {
                    kinds: KINDS.to_vec(),
                    include_represented: true,
                    include_changed_claims: true,
                },
                conditions: SearchConditions {
                    related_to: Some(record),
                    ..SearchConditions::default()
                },
                limit: Some(100),
                ..SearchInput::default()
            },
            None,
            &Cancel::new(),
        )
        .unwrap();
    output
        .hits
        .iter()
        .map(|hit| match &hit.record {
            crate::SearchRecord::Memory { attributes, .. } => {
                SearchRef::Memory(attributes.input_id)
            }
            crate::SearchRecord::Claim { claim, .. } => SearchRef::Claim(claim.id),
            crate::SearchRecord::Topic(topic) => SearchRef::Topic(topic.id),
            crate::SearchRecord::Entity { entity, .. } => SearchRef::Entity(entity.id),
        })
        .collect()
}

struct Graph {
    scope: ScopeId,
    m: InputId,
    m2: InputId,
    a: ClaimId,
    b: ClaimId,
    c: ClaimId,
    d: ClaimId,
    outside: ClaimId,
    t: crate::TopicId,
    t2: crate::TopicId,
    e: EntityId,
    e2: EntityId,
    e3: EntityId,
}

/// Every text contains "needle", so `search` can stand beside `related`.
fn graph(db: &TestDb) -> Graph {
    let scope = db.scope("graph");
    let m = db.memory(scope, "needle evidence");
    let m2 = db.memory(scope, "needle second evidence");
    let a = db.claim(scope, "needle a", &[m]);
    let b = db.claim(scope, "needle b", &[m, m2]);
    let c = db.claim(scope, "needle c", &[m2]);
    let d = db.claim(scope, "needle d", &[m2]);
    let outside = db.claim(scope, "needle outside", &[m2]);
    let t = db.topic(scope, "needle t", &[a, c]);
    let t2 = db.topic(scope, "needle t2", &[b]);
    let e = db.entity(scope, "needle e", None, &[(a, true), (b, false)]);
    let e2 = db.entity(scope, "needle e2", None, &[(c, true)]);
    let e3 = db.entity(scope, "needle e3", None, &[(d, true)]);
    db.join_profile(e3, e);
    db.claim_judgment(a, c, ClaimDecision::Corrects);
    db.claim_judgment(d, a, ClaimDecision::Withdraws);
    db.claim_judgment(outside, a, ClaimDecision::Outside);
    db.claim_judgment(b, a, ClaimDecision::Indeterminate);
    Graph {
        scope,
        m,
        m2,
        a,
        b,
        c,
        d,
        outside,
        t,
        t2,
        e,
        e2,
        e3,
    }
}

#[test]
fn input_is_validated_and_an_unknown_scope_is_refused() {
    let db = TestDb::new();
    let scope = db.scope("validation");
    let m = db.memory(scope, "evidence");
    let cancel = Cancel::new();
    let mut input = RelatedInput::new(scope, SearchRef::Memory(m));
    for limit in [0, 101] {
        input.limit = Some(limit);
        assert!(matches!(
            db.related(&input, &cancel),
            Err(Error::Invalid(Invalid {
                field: "limit",
                reason: InvalidReason::OutOfRange
            }))
        ));
    }
    for limit in [1, 100] {
        input.limit = Some(limit);
        assert!(db.related(&input, &cancel).is_ok());
    }
    input.limit = None;
    input.kinds = Some(Vec::new());
    assert!(matches!(
        db.related(&input, &cancel),
        Err(Error::Invalid(Invalid {
            field: "kinds",
            reason: InvalidReason::Empty
        }))
    ));
    input.kinds = None;
    input.known_at = Some(-1);
    assert!(matches!(
        db.related(&input, &cancel),
        Err(Error::Invalid(Invalid {
            field: "known_at",
            reason: InvalidReason::OutOfRange
        }))
    ));
    input.known_at = None;
    input.scope_id = ScopeId::random();
    assert!(matches!(
        db.related(&input, &cancel),
        Err(Error::UnknownScope)
    ));
    input.scope_id = scope;
    cancel.cancel();
    assert!(matches!(db.related(&input, &cancel), Err(Error::Cancelled)));
}

#[test]
fn each_kind_of_record_takes_the_steps_of_related_to() {
    let db = TestDb::new();
    let g = graph(&db);
    let expected = [
        (
            SearchRef::Memory(g.m),
            vec![SearchRef::Claim(g.a), SearchRef::Claim(g.b)],
        ),
        (
            SearchRef::Claim(g.a),
            vec![
                SearchRef::Memory(g.m),
                SearchRef::Topic(g.t),
                SearchRef::Entity(g.e),
                // Corrects and withdraws in either direction; not Outside or
                // Indeterminate.
                SearchRef::Claim(g.c),
                SearchRef::Claim(g.d),
            ],
        ),
        (
            SearchRef::Topic(g.t),
            vec![
                SearchRef::Claim(g.a),
                SearchRef::Claim(g.c),
                SearchRef::Entity(g.e),
                SearchRef::Entity(g.e2),
            ],
        ),
        (
            SearchRef::Entity(g.e),
            vec![
                SearchRef::Claim(g.a),
                SearchRef::Claim(g.b),
                SearchRef::Topic(g.t),
                SearchRef::Topic(g.t2),
                // The other members of the profile, never the Entity itself.
                SearchRef::Entity(g.e3),
            ],
        ),
        (
            SearchRef::Entity(g.e3),
            vec![SearchRef::Claim(g.d), SearchRef::Entity(g.e)],
        ),
        (
            SearchRef::Memory(g.m2),
            vec![
                SearchRef::Claim(g.b),
                SearchRef::Claim(g.c),
                SearchRef::Claim(g.d),
                SearchRef::Claim(g.outside),
            ],
        ),
    ];
    for (root, neighbors) in expected {
        let neighbors: HashSet<_> = neighbors.into_iter().collect();
        assert_eq!(steps(&db, g.scope, root), neighbors, "steps from {root:?}");
        assert_eq!(
            related_to(&db, g.scope, root),
            neighbors,
            "related_to from {root:?}"
        );
    }
}

#[test]
fn kinds_select_the_steps_returned() {
    let db = TestDb::new();
    let g = graph(&db);
    let mut input = RelatedInput {
        kinds: Some(vec![RecordKind::Topic]),
        ..RelatedInput::new(g.scope, SearchRef::Entity(g.e))
    };
    let topics: HashSet<_> = references(&related(&db, &input)).into_iter().collect();
    assert_eq!(
        topics,
        HashSet::from([SearchRef::Topic(g.t), SearchRef::Topic(g.t2)])
    );
    input.kinds = Some(vec![
        RecordKind::Topic,
        RecordKind::Claim,
        RecordKind::Topic,
    ]);
    assert_eq!(related(&db, &input).hits.len(), 4);
    input.record = SearchRef::Memory(g.m);
    input.kinds = Some(vec![RecordKind::Topic, RecordKind::Entity]);
    assert!(related(&db, &input).hits.is_empty());
}

#[test]
fn hits_are_newest_first_then_by_kind_and_row_with_find_summaries() {
    let db = TestDb::new();
    let scope = db.scope("order");
    let old = memory_at(&db, scope, "old evidence", 10);
    let new = memory_at(&db, scope, "new evidence", 30);
    let first_tie = db.claim(scope, "first tie", &[old]);
    let second_tie = db.claim(scope, "second tie", &[old]);
    let late = db.claim_with(&TestClaim {
        position: Some(crate::Position::Planned),
        ..TestClaim::new(scope, "late", &[new])
    });
    let topic = db.topic(scope, "topic title", &[first_tie, second_tie, late]);
    let entity = db.entity(
        scope,
        "entity name",
        Some("entity description"),
        &[(first_tie, true)],
    );
    let published = last_write(&db);
    let input = RelatedInput::new(scope, SearchRef::Topic(topic));
    let output = related(&db, &input);
    assert_eq!(
        references(&output),
        [
            SearchRef::Entity(entity),
            SearchRef::Claim(late),
            SearchRef::Claim(second_tie),
            SearchRef::Claim(first_tie),
        ]
    );
    assert_eq!(
        output.hits.iter().map(|hit| hit.at).collect::<Vec<_>>(),
        [published, 30, 10, 10]
    );
    assert!(output.hits.iter().all(|hit| hit.scope_id == scope));
    assert_eq!(
        output.hits[0].excerpt.text,
        "entity name\nentity description"
    );
    assert_eq!(
        output.hits[1].record,
        FindRecord::Claim {
            id: late,
            position: Some(crate::Position::Planned)
        }
    );
    assert_eq!(output.hits[1].excerpt.text, "late");
    assert_eq!(output.known_at, published);

    // A Memory comes before a Claim of the same time.
    db.claim_judgment(second_tie, first_tie, ClaimDecision::Corrects);
    let output = related(&db, &RelatedInput::new(scope, SearchRef::Claim(first_tie)));
    assert_eq!(
        references(&output),
        [
            SearchRef::Entity(entity),
            SearchRef::Topic(topic),
            SearchRef::Memory(old),
            SearchRef::Claim(second_tie),
        ]
    );
    assert_eq!(
        output.hits[1].record,
        FindRecord::Topic {
            id: topic,
            category: TopicCategory::Semantic
        }
    );
    assert_eq!(output.hits[1].excerpt.text, "topic title");
    let FindRecord::Memory(attributes) = &output.hits[2].record else {
        panic!("expected the evidence");
    };
    assert_eq!(attributes.occurred_at, Some(10));
    assert_eq!(output.hits[2].excerpt.text, "old evidence");

    // Every page size walks the same order.
    for limit in 1..=4 {
        let pages = every_page(
            &db,
            RelatedInput {
                limit: Some(limit),
                ..RelatedInput::new(scope, SearchRef::Topic(topic))
            },
        );
        assert_eq!(
            pages.len(),
            4_usize.div_ceil(limit as usize),
            "limit {limit}"
        );
        assert_eq!(
            pages.concat(),
            [
                SearchRef::Entity(entity),
                SearchRef::Claim(late),
                SearchRef::Claim(second_tie),
                SearchRef::Claim(first_tie),
            ],
            "limit {limit}"
        );
    }
}

#[test]
fn record_time_hides_later_unpublished_and_closed_steps() {
    let db = TestDb::new();
    let scope = db.scope("record time");
    let m = db.memory(scope, "evidence");
    let a = db.claim(scope, "a", &[m]);
    let b = db.claim(scope, "b", &[m]);
    let draft = db.claim_with(&TestClaim {
        published: false,
        ..TestClaim::new(scope, "draft", &[m])
    });
    let before_entity = last_write(&db);
    let e = db.entity(scope, "e", None, &[(a, true), (draft, false)]);
    let entity_only = last_write(&db);
    // Shares only the draft with the Entity, so it is no step from it.
    let unrelated_topic = db.topic(scope, "via draft", &[b, draft]);
    let topic = db.topic(scope, "t", &[a]);
    let member = db.entity(scope, "member", None, &[(b, true)]);
    let other = db.entity(scope, "other", None, &[(b, true)]);
    db.join_profile(member, e);
    let joined = last_write(&db);
    db.join_profile(member, other);
    let left = last_write(&db);

    let at = |known_at| {
        related(
            &db,
            &RelatedInput {
                known_at: Some(known_at),
                limit: Some(100),
                ..RelatedInput::new(scope, SearchRef::Entity(e))
            },
        )
    };
    let output = at(before_entity);
    assert!(output.hits.is_empty() && output.next_cursor.is_none());
    assert_eq!(output.known_at, before_entity);
    assert_eq!(references(&at(entity_only)), [SearchRef::Claim(a)]);
    let set = |output: RelatedOutput| references(&output).into_iter().collect::<HashSet<_>>();
    assert_eq!(
        set(at(joined)),
        HashSet::from([
            SearchRef::Claim(a),
            SearchRef::Topic(topic),
            SearchRef::Entity(member),
        ])
    );
    assert_eq!(
        set(at(left)),
        HashSet::from([SearchRef::Claim(a), SearchRef::Topic(topic)])
    );
    assert!(!set(at(left)).contains(&SearchRef::Topic(unrelated_topic)));
    // A published Claim it shares does lead to the Topic.
    assert_eq!(
        steps(&db, scope, SearchRef::Entity(other)),
        HashSet::from([
            SearchRef::Claim(b),
            SearchRef::Topic(unrelated_topic),
            SearchRef::Entity(member),
        ])
    );
    // The draft is neither a root nor a step.
    assert_eq!(
        steps(&db, scope, SearchRef::Memory(m)),
        HashSet::from([SearchRef::Claim(a), SearchRef::Claim(b)])
    );
    assert!(steps(&db, scope, SearchRef::Claim(draft)).is_empty());
}

#[test]
fn other_scopes_neither_resolve_the_record_nor_leak_steps() {
    let db = TestDb::new();
    let scope = db.scope("home");
    let elsewhere = db.scope("elsewhere");
    let m = db.memory(scope, "evidence");
    let a = db.claim(scope, "a", &[m]);
    let e = db.entity(scope, "e", None, &[(a, true)]);
    // Fixtures can tie records of two Scopes together; steps stay in one.
    let foreign = db.entity(elsewhere, "foreign", None, &[(a, true)]);
    db.join_profile(foreign, e);
    assert!(
        related(&db, &RelatedInput::new(elsewhere, SearchRef::Claim(a)))
            .hits
            .is_empty()
    );
    assert_eq!(
        steps(&db, scope, SearchRef::Claim(a)),
        HashSet::from([SearchRef::Memory(m), SearchRef::Entity(e)])
    );
    assert_eq!(
        steps(&db, scope, SearchRef::Entity(e)),
        HashSet::from([SearchRef::Claim(a)])
    );
    assert!(steps(&db, elsewhere, SearchRef::Entity(foreign)).is_empty());
}

#[test]
fn a_published_entity_without_an_open_membership_is_corrupt() {
    let db = TestDb::new();
    let g = graph(&db);
    // A profile of one is sound.
    assert_eq!(
        steps(&db, g.scope, SearchRef::Entity(g.e2)),
        HashSet::from([SearchRef::Claim(g.c), SearchRef::Topic(g.t)])
    );
    db.write(&Cancel::new(), |w| {
        w.execute(
            "DELETE FROM entity_profile_member
             WHERE entity_row_id = (SELECT row_id FROM entity WHERE entity_id = ?)",
            [g.e2],
        )?;
        Ok(())
    })
    .unwrap();
    let corrupt =
        |result: Result<_>| matches!(result, Err(Error::Corrupt("published Entity membership")));
    let input = RelatedInput::new(g.scope, SearchRef::Entity(g.e2));
    assert!(corrupt(db.related(&input, &Cancel::new()).map(|_| ())));
    let search = SearchInput {
        scope_ids: vec![g.scope],
        query: "needle".into(),
        conditions: SearchConditions {
            related_to: Some(SearchRef::Entity(g.e2)),
            ..SearchConditions::default()
        },
        ..SearchInput::default()
    };
    assert!(corrupt(
        db.search(&search, None, &Cancel::new()).map(|_| ())
    ));
}

#[test]
fn cursor_reaches_every_step_once_across_writes_and_forgets() {
    let db = TestDb::new();
    let scope = db.scope("pages");
    let root_memory = db.memory(scope, "root evidence");
    let a = db.claim(scope, "a", &[root_memory]);
    let root = db.entity(scope, "root", None, &[(a, true)]);
    let mut members = Vec::new();
    for index in 0..6 {
        let memory = db.memory(scope, &format!("member evidence {index}"));
        let claim = db.claim(scope, &format!("member claim {index}"), &[memory]);
        let entity = db.entity(scope, &format!("member {index}"), None, &[(claim, true)]);
        db.join_profile(entity, root);
        members.push((memory, entity));
    }
    // Newest first: the members from the last, then the Claim.
    let mut order: Vec<_> = members
        .iter()
        .rev()
        .map(|&(_, entity)| SearchRef::Entity(entity))
        .collect();
    order.push(SearchRef::Claim(a));

    let mut input = RelatedInput {
        limit: Some(2),
        ..RelatedInput::new(scope, SearchRef::Entity(root))
    };
    let first = related(&db, &input);
    assert_eq!(references(&first), order[..2]);
    input.cursor = first.next_cursor;

    // A later member is not in the frozen record time. Forgetting the last
    // hit of the page and a step further on leaves the rest reachable.
    let late_memory = db.memory(scope, "late evidence");
    let late_claim = db.claim(scope, "late claim", &[late_memory]);
    let late = db.entity(scope, "late", None, &[(late_claim, true)]);
    db.join_profile(late, root);
    let forgotten = [members[4].0, members[2].0];
    assert_eq!(
        db.forget(scope, &forgotten, &Cancel::new()).unwrap(),
        forgotten
    );
    let mut rest = Vec::new();
    while let Some(cursor) = input.cursor.take() {
        input.cursor = Some(cursor);
        let page = related(&db, &input);
        assert_eq!(page.known_at, first.known_at);
        assert!(page.hits.len() <= 2);
        rest.extend(references(&page));
        input.cursor = page.next_cursor;
    }
    let expected: Vec<_> = order[2..]
        .iter()
        .copied()
        .filter(|record| {
            ![
                SearchRef::Entity(members[4].1),
                SearchRef::Entity(members[2].1),
            ]
            .contains(record)
        })
        .collect();
    assert_eq!(rest, expected);
    assert!(
        steps(&db, scope, SearchRef::Entity(root)).contains(&SearchRef::Entity(late)),
        "a new first page sees the later member"
    );
}

#[test]
fn continuation_reads_empty_after_the_record_or_its_scope_is_gone() {
    let mut db = TestDb::new();
    db.stop_scope_sweeper();
    let scope = db.scope("gone");
    let m = db.memory(scope, "evidence");
    for index in 0..3 {
        let _ = db.claim(scope, &format!("claim {index}"), &[m]);
    }
    let cancel = Cancel::new();
    let mut input = RelatedInput {
        limit: Some(1),
        ..RelatedInput::new(scope, SearchRef::Memory(m))
    };
    let first = related(&db, &input);
    assert_eq!(first.hits.len(), 1);
    input.cursor = first.next_cursor.clone();

    assert_eq!(db.forget(scope, &[m], &cancel).unwrap(), [m]);
    let page = related(&db, &input);
    assert!(page.hits.is_empty() && page.next_cursor.is_none());
    assert_eq!(page.known_at, first.known_at);

    let other = db.scope("deleted");
    let m = db.memory(other, "evidence");
    let _ = db.claim(other, "one", &[m]);
    let _ = db.claim(other, "two", &[m]);
    let mut input = RelatedInput {
        limit: Some(1),
        ..RelatedInput::new(other, SearchRef::Memory(m))
    };
    input.cursor = related(&db, &input).next_cursor;
    assert!(input.cursor.is_some());
    assert_eq!(db.delete_scope(other, &cancel).unwrap(), 1);
    assert!(db.memory_row(m).is_some(), "the sweeper has not run");
    let page = related(&db, &input);
    assert!(page.hits.is_empty() && page.next_cursor.is_none());
    input.cursor = None;
    assert!(matches!(
        db.related(&input, &cancel),
        Err(Error::UnknownScope)
    ));
}

#[test]
fn cursor_requires_the_same_input_and_the_database_it_came_from() {
    let mut db = TestDb::new();
    let scope = db.scope("cursor");
    let other = db.scope("other");
    let _ = db.memory(scope, "older evidence");
    let m = db.memory(scope, "evidence");
    for index in 0..3 {
        let _ = db.claim(scope, &format!("claim {index}"), &[m]);
    }
    let cancel = Cancel::new();
    let mut input = RelatedInput {
        kinds: Some(vec![RecordKind::Claim, RecordKind::Topic]),
        limit: Some(1),
        ..RelatedInput::new(scope, SearchRef::Memory(m))
    };
    let first = related(&db, &input);
    input.cursor = first.next_cursor;
    assert!(
        input
            .cursor
            .as_deref()
            .is_some_and(|cursor| cursor.starts_with("related:"))
    );
    // The kinds are a set; the page size may change.
    let same = RelatedInput {
        kinds: Some(vec![
            RecordKind::Topic,
            RecordKind::Claim,
            RecordKind::Topic,
        ]),
        limit: Some(5),
        ..input.clone()
    };
    assert_eq!(related(&db, &same).hits.len(), 2);
    let all = RelatedInput {
        kinds: None,
        ..input.clone()
    };
    let every = RelatedInput {
        kinds: Some(KINDS.to_vec()),
        cursor: None,
        ..input.clone()
    };
    let every = RelatedInput {
        cursor: related(&db, &every).next_cursor,
        kinds: None,
        ..every
    };
    assert!(
        related(&db, &every).next_cursor.is_some(),
        "all kinds equal none"
    );
    for changed in [
        all,
        RelatedInput {
            scope_id: other,
            ..input.clone()
        },
        RelatedInput {
            record: SearchRef::Memory(InputId::random()),
            ..input.clone()
        },
        RelatedInput {
            kinds: Some(vec![RecordKind::Claim]),
            ..input.clone()
        },
        RelatedInput {
            cursor: Some("related:{}".into()),
            ..input.clone()
        },
        RelatedInput {
            cursor: Some("garbage".into()),
            ..input.clone()
        },
    ] {
        assert!(
            matches!(db.related(&changed, &cancel), Err(Error::InvalidCursor)),
            "{changed:?}"
        );
    }
    let find_cursor = db
        .find(
            &crate::FindInput {
                scope_ids: vec![scope],
                period: Some(crate::Period::default()),
                limit: Some(1),
                ..crate::FindInput::default()
            },
            &cancel,
        )
        .unwrap()
        .next_cursor;
    assert!(find_cursor.is_some());
    assert!(matches!(
        db.related(
            &RelatedInput {
                cursor: find_cursor,
                ..input.clone()
            },
            &cancel
        ),
        Err(Error::InvalidCursor)
    ));
    let mut forged = cursor::Cursor::decode(input.cursor.as_deref().unwrap()).unwrap();
    forged.known_at = last_write(&db) + 1;
    assert!(matches!(
        db.related(
            &RelatedInput {
                cursor: Some(forged.encode().unwrap()),
                ..input.clone()
            },
            &cancel
        ),
        Err(Error::InvalidCursor)
    ));
    assert!(matches!(
        db.related(
            &RelatedInput {
                known_at: Some(first.known_at),
                ..input.clone()
            },
            &cancel
        ),
        Err(Error::KnownAtMismatch)
    ));

    let backup = db.directory().join("backup.db");
    db.backup(&backup, &cancel).unwrap();
    db.close();
    Core::restore(db.db_path(), backup).unwrap();
    db.reopen();
    assert!(matches!(
        db.related(&input, &cancel),
        Err(Error::CursorExpired)
    ));
    input.cursor = None;
    assert_eq!(related(&db, &input).hits.len(), 1);
}

#[test]
fn clamped_record_time_continues_with_the_value_first_given() {
    let db = TestDb::new();
    let scope = db.scope("clamped");
    let m = db.memory(scope, "evidence");
    let first_claim = db.claim(scope, "first", &[m]);
    let second_claim = db.claim(scope, "second", &[m]);
    let frozen = last_write(&db);
    let mut input = RelatedInput {
        known_at: Some(i64::MAX),
        limit: Some(1),
        ..RelatedInput::new(scope, SearchRef::Memory(m))
    };
    let first = related(&db, &input);
    assert_eq!(first.known_at, frozen);
    assert_eq!(references(&first), [SearchRef::Claim(second_claim)]);
    let _ = db.claim(scope, "later", &[m]);
    input.cursor = first.next_cursor;
    let rest = related(&db, &input);
    assert_eq!(rest.known_at, frozen);
    assert_eq!(references(&rest), [SearchRef::Claim(first_claim)]);
    assert!(rest.next_cursor.is_none());
    input.known_at = Some(frozen);
    assert!(matches!(
        db.related(&input, &Cancel::new()),
        Err(Error::KnownAtMismatch)
    ));
}

#[test]
fn steps_read_each_neighbor_by_its_row_id() {
    let db = TestDb::new();
    let plans = db
        .read(&Cancel::new(), |reader| {
            let mut plans = Vec::new();
            for root in KINDS {
                for peer in KINDS {
                    let Some(neighbors) = neighbors_sql(root, peer)? else {
                        continue;
                    };
                    let sql = format!("EXPLAIN QUERY PLAN {}", page_sql(peer, &neighbors));
                    let mut statement = reader.prepare(&sql)?;
                    let rows = statement.query_map(
                        named_params! {
                            ":row": 1_i64, ":known_at": i64::MAX, ":last_at": 1_i64,
                            ":last_kind": 1_u8, ":last_row": 1_i64, ":kind": 1_u8, ":take": 21_u32,
                        },
                        |row| row.get::<_, String>(3),
                    )?;
                    plans.push((
                        format!("{root:?}->{peer:?}"),
                        rows.collect::<rusqlite::Result<Vec<_>>>()?,
                    ));
                }
            }
            Ok(plans)
        })
        .unwrap();
    assert_eq!(plans.len(), 10, "every step of the related_to table");
    let forbidden = [
        "topic_by_scope",
        "entity_by_scope",
        "claim_by_group",
        "section_by_group",
        "memory_input_by_time",
        "memory_input_by_conversation",
    ];
    for (path, details) in plans {
        assert!(
            details
                .iter()
                .any(|detail| detail.starts_with("LIST SUBQUERY")),
            "{path} does not read the neighbors as a list: {details:?}"
        );
        for detail in details {
            assert!(
                !detail.starts_with("SCAN "),
                "{path} scans a table: {detail}"
            );
            for index in forbidden {
                assert!(!detail.contains(index), "{path} uses {index}: {detail}");
            }
        }
    }
}
