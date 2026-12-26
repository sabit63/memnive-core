use super::*;
use crate::testing::{TestDb, TestMemory};
use crate::{
    ClaimId, ConversationContextInput, ConversationId, EntityId, FindInput, FindTargets, InputId,
    Knowledge, KnowledgeRef, ProfileHistoryInput, ProfilesInput, RecentConversationsInput,
    RecordKind, RelatedInput, ScopeId, SearchInput, SearchRecord, SearchRef, SearchScope, TopicId,
};

#[test]
fn registration_records_only_changes_and_keeps_history_after_erasure() {
    let mut db = TestDb::new();
    db.stop_scope_sweeper();
    let cancel = Cancel::new();
    let id = EnvironmentId::random();
    let info = EnvironmentInfo {
        name: "laptop".into(),
        os: "macOS".into(),
        os_version: "15".into(),
    };
    let list = || {
        db.list_environments(&cancel)
            .unwrap()
            .into_iter()
            .find(|env| env.id == id)
            .unwrap()
    };
    db.register_environment(id, &info, &cancel).unwrap();
    let first = list();
    assert_eq!(
        first.history,
        [EnvironmentInfoRecord {
            info: info.clone(),
            known_from: first.created_at
        }]
    );
    assert_eq!(first.last_saved_at, None);
    db.register_environment(id, &info, &cancel).unwrap();
    assert_eq!(db.last_write_at(), first.created_at);
    assert_eq!(list(), first);
    let changed = EnvironmentInfo {
        os_version: "16".into(),
        ..info
    };
    db.register_environment(id, &changed, &cancel).unwrap();
    let history = list().history;
    assert_eq!(history.len(), 2);
    assert_eq!(history[0], first.history[0]);
    assert_eq!(history[1].info, changed);
    assert!(history[0].known_from < history[1].known_from);

    let scope = db.scope("project");
    let save = |at| {
        db.memory_with(&TestMemory {
            environment_id: id,
            occurred_at: Some(at),
            ..TestMemory::new(scope, "sample")
        })
    };
    let earlier = save(200);
    let earlier_at = db.last_write_at();
    let later = save(100);
    let later_at = db.last_write_at();
    let _ = db.memory(scope, "another environment");
    assert_eq!(list().last_saved_at, Some(later_at));
    db.forget(scope, &[later], &cancel).unwrap();
    assert_eq!(list().last_saved_at, Some(earlier_at));
    db.forget(scope, &[earlier], &cancel).unwrap();
    assert_eq!(list().last_saved_at, None);
    let _ = save(300);
    db.delete_scope(scope, &cancel).unwrap();
    assert_eq!(list().last_saved_at, None);
    assert_eq!(list().history, history);
}

#[test]
fn unchanged_registration_completes_while_the_writer_is_busy() {
    use std::{sync::mpsc, thread, time::Duration};

    let db = TestDb::new();
    let cancel = Cancel::new();
    let id = EnvironmentId::random();
    let info = EnvironmentInfo {
        name: "desktop".into(),
        os: "Linux".into(),
        os_version: "6".into(),
    };
    db.register_environment(id, &info, &cancel).unwrap();

    let (send, receive) = mpsc::channel();
    thread::scope(|threads| {
        let result = db
            .write(&cancel, |_| {
                threads.spawn(|| {
                    let _ = send.send(db.register_environment(id, &info, &cancel));
                });
                Ok(receive.recv_timeout(Duration::from_secs(5)))
            })
            .unwrap();
        result.expect("registration waited for the writer").unwrap();
    });
}

#[test]
fn registration_validates_all_three_fields_before_writing() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let id = EnvironmentId::random();
    for field in ["name", "os", "os_version"] {
        for (value, reason) in [
            (String::new(), InvalidReason::Empty),
            ("界".repeat(65), InvalidReason::TooLong),
        ] {
            let mut info = EnvironmentInfo {
                name: "界".repeat(64),
                os: "x".into(),
                os_version: "1".into(),
            };
            match field {
                "name" => info.name = value,
                "os" => info.os = value,
                _ => info.os_version = value,
            }
            assert!(
                matches!(db.register_environment(id, &info, &cancel), Err(Error::Invalid(e)) if e == Invalid::new(field, reason))
            );
        }
    }
    assert_eq!(db.list_environments(&cancel).unwrap().len(), 1);
}

struct Records {
    memory: InputId,
    claim: ClaimId,
    topic: TopicId,
    entity: EntityId,
}

fn records(db: &TestDb, scope: ScopeId, environment_id: EnvironmentId, name: &str) -> Records {
    let memory = db.memory_with(&TestMemory {
        environment_id,
        conversation_id: Some(ConversationId::random()),
        ..TestMemory::new(scope, "orchard memory")
    });
    let claim = db.claim(scope, "orchard claim", &[memory]);
    let topic = db.topic(scope, "orchard topic", &[claim]);
    let entity = db.entity(scope, name, Some("orchard description"), &[(claim, true)]);
    Records {
        memory,
        claim,
        topic,
        entity,
    }
}

#[test]
fn find_filters_every_record_kind_and_binds_the_environment_set_to_the_cursor() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("project");
    let a = TestDb::DEFAULT_ENVIRONMENT;
    let b = db.environment("other");
    records(&db, scope, a, "apple");
    records(&db, scope, b, "pear");
    let targets = FindTargets {
        memory: true,
        claim: true,
        topic: true,
        entity: true,
    };
    for words in [None, Some("orchard".into())] {
        let mut input = FindInput {
            scope_ids: vec![scope],
            words,
            targets,
            ..Default::default()
        };
        assert_eq!(db.find(&input, &cancel).unwrap().hits.len(), 8);
        input.environment_ids = Some(vec![EnvironmentId::random()]);
        assert!(db.find(&input, &cancel).unwrap().hits.is_empty());
        input.environment_ids = Some(vec![]);
        assert!(
            matches!(db.find(&input, &cancel), Err(Error::Invalid(e)) if e == Invalid::new("environment_ids", InvalidReason::Empty))
        );
        let missing = EnvironmentId::random();
        input.environment_ids = Some(vec![missing, b]);
        input.limit = Some(1);
        let mut kinds = Vec::new();
        loop {
            let page = db.find(&input, &cancel).unwrap();
            assert_eq!(page.hits.len(), 1);
            assert_eq!(page.hits[0].record.environment_id(), b);
            kinds.push(page.hits[0].record.kind());
            input.cursor = page.next_cursor;
            if input.cursor.is_none() {
                break;
            }
            let changed = FindInput {
                environment_ids: Some(vec![a]),
                ..input.clone()
            };
            assert!(matches!(
                db.find(&changed, &cancel),
                Err(Error::InvalidCursor)
            ));
            input.environment_ids = Some(vec![b, b, missing]);
        }
        kinds.sort();
        assert_eq!(
            kinds,
            [
                RecordKind::Memory,
                RecordKind::Claim,
                RecordKind::Topic,
                RecordKind::Entity
            ]
        );
    }
}

#[test]
fn search_filters_direct_hits_and_claims_reached_through_a_shared_profile() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("project");
    let a = TestDb::DEFAULT_ENVIRONMENT;
    let b = db.environment("other");
    let first = records(&db, scope, a, "juniper");
    let second = records(&db, scope, b, "pear");
    db.join_profile(second.entity, first.entity);
    let mut input = SearchInput {
        scope_ids: vec![scope],
        query: "orchard".into(),
        scope: SearchScope {
            kinds: vec![
                RecordKind::Memory,
                RecordKind::Claim,
                RecordKind::Topic,
                RecordKind::Entity,
            ],
            include_represented: true,
        },
        ..Default::default()
    };
    let run = |input: &SearchInput| db.search(input, None, &cancel).unwrap().hits;
    assert_eq!(run(&input).len(), 8);
    input.environment_ids = Some(vec![b]);
    let hits = run(&input);
    assert_eq!(hits.len(), 4);
    assert!(hits.iter().all(|h| h.record.environment_id() == b));
    let claim = hits
        .iter()
        .find_map(|h| match &h.record {
            SearchRecord::Claim {
                claim,
                topics,
                entities,
            } => Some((claim, topics, entities)),
            _ => None,
        })
        .unwrap();
    assert_eq!(claim.0.id, second.claim);
    assert_eq!(
        (claim.1[0].environment_id, claim.2[0].environment_id),
        (b, b)
    );

    input.scope.kinds = vec![RecordKind::Claim];
    for name in ["juniper", "pear"] {
        input.query = name.into();
        input.environment_ids = None;
        let hits = run(&input);
        assert_eq!(hits.len(), 2);
        for id in [first.claim, second.claim] {
            assert!(hits.iter().any(
                |hit| matches!(&hit.record, SearchRecord::Claim { claim, .. } if claim.id == id)
            ));
        }
        input.environment_ids = Some(vec![a]);
        let hits = run(&input);
        assert_eq!(hits.len(), 1);
        assert!(
            matches!(&hits[0].record, SearchRecord::Claim { claim, .. } if claim.id == first.claim && claim.environment_id == a)
        );
    }
    input.environment_ids = Some(vec![EnvironmentId::random()]);
    assert!(run(&input).is_empty());
    input.environment_ids = Some(vec![]);
    assert!(
        matches!(db.search(&input, None, &cancel), Err(Error::Invalid(e)) if e == Invalid::new("environment_ids", InvalidReason::Empty))
    );

    // A record named by ID is read from any Environment; only the results are filtered.
    input.query = "orchard".into();
    input.environment_ids = Some(vec![b]);
    input.conditions.applies_to = Some(first.entity);
    let hits = run(&input);
    assert_eq!(hits.len(), 1);
    assert!(
        matches!(&hits[0].record, SearchRecord::Claim { claim, .. } if claim.id == second.claim)
    );
    input.conditions = crate::SearchConditions {
        related_to: Some(SearchRef::Entity(first.entity)),
        ..Default::default()
    };
    input.scope.kinds = vec![RecordKind::Entity];
    let hits = run(&input);
    assert_eq!(hits.len(), 1);
    assert!(
        matches!(&hits[0].record, SearchRecord::Entity { entity, .. } if entity.id == second.entity)
    );
}

#[test]
fn conversations_filter_by_environment_and_id_reads_keep_each_records_environment() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("project");
    let a = TestDb::DEFAULT_ENVIRONMENT;
    let b = db.environment("other");
    let first = records(&db, scope, a, "juniper");
    let other = records(&db, scope, b, "pear");
    db.join_profile(other.entity, first.entity);
    let mut input = RecentConversationsInput {
        scope_ids: vec![scope],
        ..Default::default()
    };
    assert_eq!(
        db.recent_conversations(&input, &cancel)
            .unwrap()
            .conversations
            .len(),
        2
    );
    input.limit = Some(1);
    input.environment_ids = Some(vec![a, b, a]);
    input.cursor = db
        .recent_conversations(&input, &cancel)
        .unwrap()
        .next_cursor;
    assert!(input.cursor.is_some());
    input.environment_ids = Some(vec![b, a]);
    assert_eq!(
        db.recent_conversations(&input, &cancel)
            .unwrap()
            .conversations
            .len(),
        1
    );
    for changed in [None, Some(vec![b])] {
        input.environment_ids = changed;
        assert!(matches!(
            db.recent_conversations(&input, &cancel),
            Err(Error::InvalidCursor)
        ));
    }
    input.cursor = None;
    input.limit = None;
    input.environment_ids = Some(vec![b]);
    let conversations = db
        .recent_conversations(&input, &cancel)
        .unwrap()
        .conversations;
    assert_eq!(conversations.len(), 1);
    assert_eq!(conversations[0].first.attributes.environment_id, b);
    assert_eq!(conversations[0].last.attributes.input_id, other.memory);
    input.environment_ids = Some(vec![EnvironmentId::random()]);
    assert!(
        db.recent_conversations(&input, &cancel)
            .unwrap()
            .conversations
            .is_empty()
    );
    input.environment_ids = Some(vec![]);
    assert!(
        matches!(db.recent_conversations(&input, &cancel), Err(Error::Invalid(e)) if e == Invalid::new("environment_ids", InvalidReason::Empty))
    );
    let context = db
        .conversation_context(
            &ConversationContextInput {
                scope_id: scope,
                input_id: other.memory,
                before: 0,
                after: 0,
                known_at: None,
            },
            &cancel,
        )
        .unwrap()
        .unwrap();
    assert_eq!(context.memories[0].attributes.environment_id, b);
    for record in [
        KnowledgeRef::Claim(other.claim),
        KnowledgeRef::Topic(other.topic),
        KnowledgeRef::Entity(other.entity),
    ] {
        let result = db
            .get_knowledge(scope, record, i64::MAX, &cancel)
            .unwrap()
            .unwrap();
        assert_eq!(
            match result {
                Knowledge::Claim(c) => c.environment_id,
                Knowledge::Topic(t) => t.environment_id,
                Knowledge::Entity(e) => e.environment_id,
            },
            b
        );
    }
    let related = db
        .related(
            &RelatedInput::new(scope, SearchRef::Entity(first.entity)),
            &cancel,
        )
        .unwrap();
    assert!(related.hits.iter().any(|h| matches!(h.record, crate::FindRecord::Entity { id, environment_id } if id == other.entity && environment_id == b)));

    let profiles = db
        .profiles(
            &ProfilesInput {
                scope_ids: vec![scope],
                ..Default::default()
            },
            &cancel,
        )
        .unwrap()
        .hits;
    assert_eq!(profiles.len(), 1);
    assert_eq!(
        (
            profiles[0].entity,
            profiles[0].environment_id,
            profiles[0].entities
        ),
        (other.entity, b, 2)
    );
    let history = db
        .profile_history(&ProfileHistoryInput::new(scope, first.entity), &cancel)
        .unwrap()
        .unwrap();
    for (r, env) in [(first, a), (other, b)] {
        assert!(
            history
                .entities
                .iter()
                .any(|e| e.id == r.entity && e.environment_id == env)
        );
        assert!(
            history
                .topics
                .iter()
                .any(|t| t.id == r.topic && t.environment_id == env)
        );
        assert!(
            history
                .claims
                .iter()
                .any(|c| c.claim.id == r.claim && c.claim.environment_id == env)
        );
    }
}
