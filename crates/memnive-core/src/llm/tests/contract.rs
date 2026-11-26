use super::{Invalid, Published, Saved, claim, list, model_value, prepare, save, work_query};
use crate::llm::entity::judge::fixtures::target;
use crate::llm::prompt;
use crate::testing::TestDb;
use crate::{
    Cancel, ClaimDecision, ClaimId, LlmInputRequest, Position, SaveLlmOutcome, ScopeId, Stage,
    TopicCategory, VectorSubjectId,
};
use serde_json::{Value, json};

fn assert_schema_objects(schema: &Value, instructions: &str) {
    if schema["type"] == "object" {
        assert_eq!(schema["additionalProperties"], false, "{schema}");
        let properties = schema["properties"].as_object().unwrap();
        let required = schema["required"].as_array().unwrap();
        assert_eq!(required.len(), properties.len(), "{schema}");
        for (key, field) in properties {
            assert!(
                instructions.contains(key.as_str()),
                "instructions omit {key}"
            );
            assert!(required.contains(&json!(key)), "{schema}");
            assert_schema_objects(field, instructions);
        }
    }
    if let Some(items) = schema.get("items") {
        assert_schema_objects(items, instructions);
    }
    if let Some(choices) = schema.get("anyOf") {
        for choice in choices.as_array().unwrap() {
            assert_schema_objects(choice, instructions);
        }
    }
}

fn visit_enums(schema: &Value, path: &str, visit: &mut impl FnMut(&str, &Value)) {
    match schema {
        Value::Object(fields) => {
            for (key, value) in fields {
                if key == "enum" {
                    visit(path, value);
                } else {
                    visit_enums(value, &format!("{path}/{key}"), visit);
                }
            }
        }
        Value::Array(items) => {
            for (index, value) in items.iter().enumerate() {
                visit_enums(value, &format!("{path}/{index}"), visit);
            }
        }
        _ => {}
    }
}

#[test]
fn bundled_schema_enum_values_are_accepted_by_rust() {
    for stage in Stage::ALL {
        let schema: Value = serde_json::from_str(prompt::for_stage(stage).response_schema).unwrap();
        visit_enums(&schema, "", &mut |path, values| {
            let accepts: fn(&str) -> bool = match (stage, path) {
                (Stage::Plan, "/properties/claims/items/properties/position/anyOf/0") => {
                    |value| Position::from_stored(value).is_some()
                }
                (Stage::Contents, "/properties/topics/items/properties/category") => {
                    |value| TopicCategory::from_stored(value).is_some()
                }
                (Stage::Claim, "/properties/judgments/items/properties/decision") => {
                    |value| ClaimDecision::from_stored(value).is_some()
                }
                _ => panic!("{stage:?} enum at {path} has no Rust parser check"),
            };
            for value in values.as_array().expect("enum must be an array") {
                assert!(
                    value.as_str().is_some_and(accepts),
                    "{stage:?} enum at {path} has an unsupported value: {value}"
                );
            }
        });
    }
}

fn assert_example(
    schema: &Value,
    sample: &Value,
    path: &mut Vec<String>,
    remove_required: &mut impl FnMut(&[String], &str),
) {
    if let Some(choices) = schema.get("anyOf") {
        let kind = if sample.is_object() {
            "object"
        } else if sample.is_null() {
            "null"
        } else {
            "string"
        };
        let choice = choices
            .as_array()
            .unwrap()
            .iter()
            .find(|choice| {
                choice["type"] == kind
                    && choice["properties"]["kind"]
                        .get("const")
                        .is_none_or(|tag| *tag == sample["kind"])
            })
            .expect("the schema declares the response variant");
        assert_example(choice, sample, path, remove_required);
        return;
    }
    if let Some(fields) = sample.as_object() {
        let properties = schema["properties"].as_object().unwrap();
        assert!(
            fields.len() == properties.len()
                && fields.keys().all(|key| properties.contains_key(key)),
            "{path:?}: expected keys {:?}, got {:?}",
            properties.keys().collect::<Vec<_>>(),
            fields.keys().collect::<Vec<_>>(),
        );
        for key in schema["required"].as_array().unwrap() {
            remove_required(path, key.as_str().unwrap());
        }
        for (key, value) in fields {
            path.push(key.clone());
            assert_example(&properties[key], value, path, remove_required);
            path.pop();
        }
    } else if let Some(items) = sample.as_array() {
        assert_eq!(schema["type"], "array", "{path:?}");
        let len = items.len() as u64;
        assert!(len >= schema["minItems"].as_u64().unwrap_or(0), "{path:?}");
        assert!(
            len <= schema["maxItems"].as_u64().unwrap_or(u64::MAX),
            "{path:?}"
        );
        for (index, value) in items.iter().enumerate() {
            path.push(index.to_string());
            assert_example(&schema["items"], value, path, remove_required);
            path.pop();
        }
    } else if let Some(values) = schema["enum"].as_array() {
        assert!(values.contains(sample), "{path:?}: {sample}");
    }
}

fn assert_stage_contract(
    db: &TestDb,
    scope: ScopeId,
    stage: Stage,
    markers: &[(&str, &str)],
    example: &Value,
    expected: SaveLlmOutcome,
) {
    let work = list(db, stage, &[scope], 10);
    assert_eq!(work.len(), 1, "{stage:?}");
    let prepared = db
        .prepare_llm_input(
            &LlmInputRequest {
                query: work_query(stage),
                scope_id: scope,
                target_key: work[0].target_key,
                input_limit_bytes: 65_536,
            },
            &Cancel::new(),
        )
        .unwrap()
        .unwrap();
    let request = prepared.request.as_ref().unwrap();
    let schema: Value = serde_json::from_str(request.response_schema).unwrap();
    assert_eq!(schema["type"], "object", "{stage:?}");
    assert_schema_objects(&schema, request.instructions);
    for (in_instruction, in_body) in markers {
        assert!(
            request.instructions.contains(in_instruction),
            "{stage:?} instructions omit {in_instruction}"
        );
        assert!(
            request.input.contains(in_body),
            "{stage:?} input omits {in_body}: {}",
            request.input
        );
    }

    assert_example(&schema, example, &mut Vec::new(), &mut |path, key| {
        let mut invalid = example.clone();
        let mut object = &mut invalid;
        for part in path {
            object = if object.is_array() {
                &mut object[part.parse::<usize>().unwrap()]
            } else {
                &mut object[part.as_str()]
            };
        }
        object.as_object_mut().unwrap().remove(key).unwrap();
        assert_eq!(
            save(db, &prepared.ticket, invalid.to_string()),
            Invalid,
            "{stage:?} accepted a missing {key} at {path:?}"
        );
    });
    assert_eq!(
        save(db, &prepared.ticket, example.to_string()),
        expected,
        "{stage:?}"
    );
}

#[test]
fn bundled_contracts_match_prepared_inputs_and_saved_responses() {
    let db = TestDb::new();
    let scope = db.scope("contract");
    let _ = db.memory(
        scope,
        "Beacon started on 2026-11-22. Beacon is a monitoring service.",
    );

    let mut first = claim("c1", "Beacon started on 2026-11-22.", &["m1"]);
    first["validTime"] = json!({
        "from":{"kind":"relative","basisMemoryId":"m1","offsetDays":0},
        "to":{"kind":"unbounded"}
    });
    first["occurredTime"] = json!({"from":"2026-11-22","to":"2026-11-23","basisMemoryId":"m1"});
    let mut second = claim("c2", "Beacon is a monitoring service.", &["m1"]);
    second["position"] = json!("asserted");
    second["validTime"]["from"] = json!({"kind":"absolute","value":"2026-11-22"});
    assert_stage_contract(
        &db,
        scope,
        Stage::Plan,
        &[
            ("`memories`", "## memories"),
            ("speaker", "- speaker: null"),
            ("observedAt", "- observedAt: null"),
            ("fenced passage", "```text"),
            ("m1", "### m1"),
        ],
        &json!({"claims":[first,second]}),
        Saved,
    );
    assert_stage_contract(
        &db,
        scope,
        Stage::Contents,
        &[
            ("`claims`", "## claims"),
            ("c1", "### c1"),
            ("`position`", "- position:"),
            ("`validFrom`", "- validFrom:"),
            ("`validTo`", "- validTo:"),
        ],
        &json!({
            "topics":[{"id":"d1","title":"Beacon","category":"semantic","claimIds":["c1","c2"]}],
            "entities":[
                {"id":"e1","name":"Beacon","description":null,"claimIds":["c1"],"targetClaimIds":[]},
                {"id":"e2","name":"Beacon","description":"Monitoring service","claimIds":["c2"],"targetClaimIds":["c2"]}
            ]
        }),
        Published,
    );
    db.mark_judgment_vectors_failed(&target(1), scope);
    assert_stage_contract(
        &db,
        scope,
        Stage::Entity,
        &[
            ("`source`", "## source"),
            ("`candidates`", "## candidates"),
            ("contextTexts", "#### contextTexts"),
            ("e1", "### e1"),
            ("p1", "### p1"),
        ],
        &json!({"profileId":"p1","name":null}),
        Published,
    );
    let claims = db
        .read(&Cancel::new(), |reader| {
            let mut query = reader.prepare("SELECT claim_id FROM claim ORDER BY row_id")?;
            let rows = query.query_map([], |row| row.get::<_, ClaimId>(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap();
    for claim in claims {
        db.vector(&target(1), VectorSubjectId::Claim(claim), &[1.0, 0.0]);
    }
    assert_stage_contract(
        &db,
        scope,
        Stage::Claim,
        &[
            ("`source`", "## source"),
            ("`candidates`", "## candidates"),
            ("p1", "### p1"),
            ("`validFrom`", "- validFrom:"),
            ("`validTo`", "- validTo:"),
        ],
        &json!({"judgments":[{"pair":"p1","decision":"outside"}]}),
        Published,
    );
}

#[test]
fn plan_schema_requires_local_dates_and_times_for_each_absolute_boundary() {
    const LOCAL_TIME_PATTERN: &str = r"^\d{4}-\d{2}-\d{2}(?:T\d{2}:\d{2}:\d{2}(?:\.\d+)?)?$";
    let schema: Value =
        serde_json::from_str(super::super::prompt::for_stage(Stage::Plan).response_schema).unwrap();
    let claim = &schema["properties"]["claims"]["items"]["properties"];
    let occurrence = &claim["occurredTime"]["anyOf"][0]["properties"];
    for axis in ["from", "to"] {
        assert_eq!(occurrence[axis]["pattern"], LOCAL_TIME_PATTERN);
        let alternatives = claim["validTime"]["properties"][axis]["anyOf"]
            .as_array()
            .unwrap();
        let absolute = alternatives
            .iter()
            .find(|boundary| boundary["properties"]["kind"]["const"] == "absolute")
            .expect("absolute variant");
        assert_eq!(
            absolute["properties"]["value"]["pattern"],
            LOCAL_TIME_PATTERN
        );
    }
}

#[test]
fn plan_fragment_contract_matches_the_prepared_input() {
    let db = TestDb::new();
    let scope = db.scope("contract");
    let prefix = "先に読んだ文。".repeat(12) + "\n\n";
    let body = prefix.clone() + &"まだ読んでいない文。".repeat(12);
    let id = db.memory(scope, &body);
    let key = crate::TargetKey::of_group(id.into());
    let expected = json!({
        "memories":[{
            "id":"m1", "speaker":null, "observedAt":null, "text":prefix,
            "continuesBefore":false,"continuesAfter":true
        }]
    });
    let markdown = format!(
        "# Input data\n\n## memories\n\n### m1\n\n- speaker: null\n- observedAt: null\n- continuesBefore: false\n- continuesAfter: true\n\n```text\n{prefix}\n```\n"
    );
    let prepared = prepare(
        &db,
        Stage::Plan,
        scope,
        key,
        markdown.len().try_into().unwrap(),
    );
    let request = prepared.request.as_ref().unwrap();
    assert_eq!(model_value(&db, &prepared), expected);
    assert_eq!(request.input, markdown);
    for (field, section) in [
        ("`continuesBefore`", "- continuesBefore: false"),
        ("`continuesAfter`", "- continuesAfter: true"),
    ] {
        assert!(request.instructions.contains(field), "{field}");
        assert!(request.input.contains(section), "{section}");
    }
}
