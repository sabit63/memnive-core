use super::{AliasKind, Scope, ScopeAlias, ScopeKind, ScopeUpdate};
use crate::db::known_at;
use crate::testing::TestDb;
use crate::{Cancel, Error, Invalid, InvalidReason, ScopeId};

fn alias(kind: AliasKind, value: impl Into<String>) -> ScopeAlias {
    ScopeAlias {
        kind,
        value: value.into(),
    }
}

#[test]
fn create_and_list_round_trip_scopes_and_aliases_in_order() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let global = db
        .create_scope(ScopeKind::Global, "z-global", &[], &[], &cancel)
        .unwrap();
    let aliases = [
        alias(AliasKind::DisplayName, "Project"),
        alias(AliasKind::GitRemote, " ssh://example.com/project.git "),
        alias(AliasKind::ImportLabel, " 同じ "),
    ];
    let project = db
        .create_scope(ScopeKind::Project, "a-project", &aliases, &[], &cancel)
        .unwrap();
    assert_ne!(global, project);
    assert_eq!(
        db.list_scopes(&cancel).unwrap(),
        [
            Scope {
                id: project,
                kind: ScopeKind::Project,
                name: "a-project".into(),
                paths: vec![],
                aliases: aliases.to_vec()
            },
            Scope {
                id: global,
                kind: ScopeKind::Global,
                name: "z-global".into(),
                paths: vec![],
                aliases: vec![]
            },
        ]
    );
    db.read(&cancel, |reader| {
        let created_at: i64 = reader.query_row(
            "SELECT created_at FROM scope WHERE scope_id = ?",
            [project],
            |row| row.get(0),
        )?;
        assert_eq!(created_at, known_at(reader, None)?);
        Ok(())
    })
    .unwrap();
}

#[test]
fn create_rejects_global_name_and_alias_conflicts_atomically() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let _ = db.global_scope();
    let original = alias(AliasKind::DisplayName, "shared value");
    let also = alias(AliasKind::ImportLabel, "shared value");
    db.create_scope(
        ScopeKind::Project,
        "first",
        std::slice::from_ref(&original),
        &[],
        &cancel,
    )
    .unwrap();
    db.create_scope(
        ScopeKind::Project,
        "second",
        std::slice::from_ref(&also),
        &[],
        &cancel,
    )
    .unwrap();
    for (kind, name, aliases) in [
        (ScopeKind::Global, "another global", vec![]),
        (ScopeKind::Project, "first", vec![]),
        (
            ScopeKind::Project,
            "duplicate alias",
            vec![alias(AliasKind::DisplayName, "new"), original],
        ),
        (
            ScopeKind::Project,
            "repeated alias",
            vec![alias(AliasKind::ImportLabel, "label"); 2],
        ),
    ] {
        assert!(
            matches!(
                db.create_scope(kind, name, &aliases, &[], &cancel),
                Err(Error::ScopeConflict)
            ),
            "{name}"
        );
    }
    assert_eq!(db.count("scope"), 3);
    assert_eq!(db.count("scope_alias"), 2);
}

#[test]
fn create_and_update_validate_scalar_ranges_and_nul() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let max_name = "😀".repeat(64);
    let _ = db.scope("x");
    let max_alias = alias(AliasKind::ImportLabel, "界".repeat(4_096));
    let scope = db
        .create_scope(
            ScopeKind::Project,
            &max_name,
            std::slice::from_ref(&max_alias),
            &[],
            &cancel,
        )
        .unwrap();
    let before = db.list_scopes(&cancel).unwrap();
    let created = before.iter().find(|item| item.id == scope).unwrap();
    assert_eq!(created.name, max_name);
    assert_eq!(created.aliases, [max_alias]);

    for reason in [
        InvalidReason::Empty,
        InvalidReason::ContainsNul,
        InvalidReason::TooLong,
    ] {
        let text = |max: usize| match reason {
            InvalidReason::Empty => String::new(),
            InvalidReason::ContainsNul => "a\0b".into(),
            InvalidReason::TooLong => "😀".repeat(max + 1),
            _ => unreachable!("the test only enumerates text validation errors"),
        };
        let name = text(64);
        let aliases = [alias(AliasKind::ImportLabel, text(4_096))];
        for (field, result) in [
            (
                "name",
                db.create_scope(ScopeKind::Project, &name, &[], &[], &cancel),
            ),
            (
                "value",
                db.create_scope(ScopeKind::Project, "x", &aliases, &[], &cancel),
            ),
        ] {
            assert!(
                matches!(result, Err(Error::Invalid(got)) if got == Invalid::new(field, reason))
            );
        }
        for (field, update) in [
            (
                "name",
                ScopeUpdate {
                    paths: None,
                    name: Some(name),
                    aliases: None,
                },
            ),
            (
                "value",
                ScopeUpdate {
                    paths: None,
                    name: Some("x".into()),
                    aliases: Some(aliases.into()),
                },
            ),
        ] {
            assert!(matches!(
                db.update_scope(scope, &update, &cancel),
                Err(Error::Invalid(got)) if got == Invalid::new(field, reason)
            ));
        }
    }
    assert_eq!(db.list_scopes(&cancel).unwrap(), before);
}

#[test]
fn update_only_replaces_provided_fields_and_rolls_back_conflicts() {
    let db = TestDb::new();
    let cancel = Cancel::new();
    let scope = db.scope("project");
    let initial = alias(AliasKind::ImportLabel, "/first");
    let other = alias(AliasKind::ImportLabel, "/other");
    db.create_scope(
        ScopeKind::Project,
        "other",
        std::slice::from_ref(&other),
        &[],
        &cancel,
    )
    .unwrap();
    db.update_scope(
        scope,
        &ScopeUpdate {
            paths: None,
            name: None,
            aliases: Some(vec![initial.clone()]),
        },
        &cancel,
    )
    .unwrap();
    db.update_scope(
        scope,
        &ScopeUpdate {
            paths: None,
            name: Some("renamed".into()),
            aliases: None,
        },
        &cancel,
    )
    .unwrap();
    let current = || {
        db.list_scopes(&cancel)
            .unwrap()
            .into_iter()
            .find(|item| item.id == scope)
            .unwrap()
    };
    assert_eq!(current().name, "renamed");
    assert_eq!(current().aliases, [initial]);

    for update in [
        ScopeUpdate {
            paths: None,
            name: Some("other".into()),
            aliases: None,
        },
        ScopeUpdate {
            paths: None,
            name: Some("rolled back".into()),
            aliases: Some(vec![alias(AliasKind::ImportLabel, "/new"), other]),
        },
    ] {
        let before = db.list_scopes(&cancel).unwrap();
        assert!(matches!(
            db.update_scope(scope, &update, &cancel),
            Err(Error::ScopeConflict)
        ));
        assert_eq!(db.list_scopes(&cancel).unwrap(), before);
    }
    let new = alias(AliasKind::ImportLabel, "/new");
    db.update_scope(
        scope,
        &ScopeUpdate {
            paths: None,
            name: None,
            aliases: Some(vec![new.clone()]),
        },
        &cancel,
    )
    .unwrap();
    assert_eq!(current().name, "renamed");
    assert_eq!(current().aliases, [new]);
    db.update_scope(
        scope,
        &ScopeUpdate {
            paths: None,
            name: None,
            aliases: Some(vec![]),
        },
        &cancel,
    )
    .unwrap();
    assert_eq!(current().name, "renamed");
    assert!(current().aliases.is_empty());
    assert!(matches!(
        db.update_scope(ScopeId::random(), &ScopeUpdate::default(), &cancel),
        Err(Error::UnknownScope)
    ));
}

#[test]
fn project_paths_are_unique_and_replaced_within_one_environment() {
    use crate::{EnvironmentId, ScopePath, ScopePathsUpdate};
    let db = TestDb::new();
    let cancel = Cancel::new();
    let a = TestDb::DEFAULT_ENVIRONMENT;
    let b = db.environment("other");
    let path = |environment_id, value: &str| ScopePath {
        environment_id,
        path: value.into(),
    };
    let create =
        |name, paths: &[ScopePath]| db.create_scope(ScopeKind::Project, name, &[], paths, &cancel);
    let first = create("first", &[path(a, "/repo"), path(b, "/old")]).unwrap();
    let other = create("other", &[path(b, "/repo")]).unwrap();
    let update = |environment_id, paths| {
        db.update_scope(
            first,
            &ScopeUpdate {
                paths: Some(ScopePathsUpdate {
                    environment_id,
                    paths,
                }),
                ..Default::default()
            },
            &cancel,
        )
    };
    assert!(matches!(
        create("conflict", &[path(a, "/repo")]),
        Err(Error::ScopeConflict)
    ));
    assert!(matches!(
        update(b, vec!["/repo".into()]),
        Err(Error::ScopeConflict)
    ));
    let listed = || {
        db.list_scopes(&cancel)
            .unwrap()
            .into_iter()
            .find(|s| s.id == first)
            .unwrap()
            .paths
    };
    assert!(listed().contains(&path(b, "/old")));
    assert!(
        matches!(update(EnvironmentId::random(), vec![]), Err(Error::Invalid(e)) if e == crate::environment::UNKNOWN)
    );
    assert!(
        matches!(create("missing", &[path(EnvironmentId::random(), "/x")]), Err(Error::Invalid(e)) if e == crate::environment::UNKNOWN)
    );
    for (invalid, reason) in [
        (String::new(), InvalidReason::Empty),
        ("界".repeat(4097), InvalidReason::TooLong),
    ] {
        assert!(
            matches!(update(b, vec![invalid]), Err(Error::Invalid(e)) if e == Invalid::new("path", reason))
        );
    }
    update(b, vec!["/new".into()]).unwrap();
    let mut expected = vec![path(a, "/repo"), path(b, "/new")];
    expected.sort();
    assert_eq!(listed(), expected);
    db.delete_scope(other, &cancel).unwrap();
    update(b, vec!["/repo".into()]).unwrap();
}
