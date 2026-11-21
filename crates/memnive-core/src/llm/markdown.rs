//! Markdown data passed to the LLM, using memnive's input Markdown rules.

use crate::error::{Error, Result};
use serde::Serialize;
use serde_json::Value;
use std::fmt::Write;

pub(super) const EMPTY_ARRAY: &str = "_Empty array._\n";

pub(super) fn value(input: &impl Serialize) -> Result<Value> {
    serde_json::to_value(input).map_err(|_| Error::Corrupt("LLM input encoding"))
}

/// The contribution of one item to a nonempty array's Markdown.
pub(super) fn array_item_len(item: &Value, index: usize, depth: usize) -> usize {
    let mut output = String::new();
    render_item(&mut output, item, index, depth);
    output.len()
}

fn code(value: &str) -> String {
    let longest = value.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest + 1);
    format!("{fence} {value} {fence}")
}

fn heading(output: &mut String, depth: usize, label: &str) {
    // Nested data beyond Markdown's six heading levels keeps its explicit depth.
    if depth <= 6 {
        writeln!(output, "\n{} {label}\n", "#".repeat(depth))
            .expect("writing to a String cannot fail");
    } else {
        writeln!(output, "\n**Level {depth}: {label}**\n")
            .expect("writing to a String cannot fail");
    }
}

fn text(output: &mut String, value: &str) {
    let longest = value.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(3.max(longest + 1));
    writeln!(output, "{fence}text\n{value}\n{fence}\n").expect("writing to a String cannot fail");
}

fn block_string(key: &str, value: &str) -> bool {
    value.contains(['\r', '\n'])
        || value.len() > 160
        || matches!(
            key,
            "text" | "body" | "quote" | "title" | "name" | "description" | "notes"
        )
}

fn render(output: &mut String, value: &Value, depth: usize) {
    match value {
        Value::Object(fields) => {
            if fields.is_empty() {
                output.push_str("_Empty object._\n");
            }
            // Put references and input metadata before potentially long original passages.
            const FIRST: &[&str] = &[
                "id",
                "ref",
                "pair",
                "topic",
                "title",
                "category",
                "body",
                "memoryIds",
                "chunk",
                "rebuilding",
                "carryoverMemoryIds",
                "speaker",
                "observedAt",
                "input",
                "splitGroupId",
                "splitIndex",
                "splitCount",
                "hasMore",
            ];
            let mut entries = fields.iter().collect::<Vec<_>>();
            entries.sort_by_key(|(key, value)| {
                let section = value.is_object()
                    || value.is_array()
                    || value.as_str().is_some_and(|v| block_string(key, v));
                (
                    section,
                    FIRST.iter().position(|k| k == key).unwrap_or(FIRST.len()),
                )
            });
            for (key, child) in entries {
                match child {
                    Value::Object(_) | Value::Array(_) => {
                        heading(output, depth, &code(key));
                        render(output, child, depth + 1);
                    }
                    Value::String(value) if block_string(key, value) => {
                        heading(output, depth, &code(key));
                        text(output, value);
                    }
                    Value::String(value) => {
                        writeln!(output, "- **{}**: {}", code(key), code(value))
                            .expect("writing to a String cannot fail");
                    }
                    _ => writeln!(output, "- **{}**: {child}", code(key))
                        .expect("writing to a String cannot fail"),
                }
            }
        }
        Value::Array(items) => {
            if items.is_empty() {
                output.push_str(EMPTY_ARRAY);
            }
            for (index, item) in items.iter().enumerate() {
                render_item(output, item, index, depth);
            }
        }
        Value::String(value) => text(output, value),
        _ => writeln!(output, "{value}\n").expect("writing to a String cannot fail"),
    }
}

fn render_item(output: &mut String, item: &Value, index: usize, depth: usize) {
    if item.is_object() || item.is_array() {
        heading(output, depth, &format!("Item {}", index + 1));
        render(output, item, depth + 1);
    } else if let Some(value) = item.as_str() {
        if value.contains(['\r', '\n']) {
            heading(output, depth, &format!("Item {}", index + 1));
            text(output, value);
        } else {
            writeln!(output, "- {}", code(value)).expect("writing to a String cannot fail");
        }
    } else {
        writeln!(output, "- {item}").expect("writing to a String cannot fail");
    }
}

pub(super) fn format(value: &Value) -> String {
    // Existing callers may already supply a rendered Markdown document.
    if let Some(text) = value.as_str().filter(|text| text.starts_with('#')) {
        return text.to_owned();
    }
    let mut output = "# Input data\n".to_owned();
    render(&mut output, value, 2);
    output
}

#[cfg(test)]
mod tests {
    //! The cases of memnive's own tests for these rules, without its parser.
    use super::*;
    use serde_json::json;

    #[test]
    fn preserves_source_occurrences_metadata_and_topic_context() {
        let original = "  原文\r\n```\n# Fake heading\n```\n末尾\n";
        let data = json!({"topic":{"id":"d1","title":"対象","body":"判断対象。","memoryIds":["m1"]},"memories":[{"id":"m1","speaker":"A\nB","observedAt":"2026-10-10T12:00:00+05:30","input":true,"text":original,"splitGroupId":"g1","splitIndex":0,"splitCount":2},{"id":"m2","speaker":"A\nB","observedAt":"2026-10-10T12:00:00+05:30","input":false,"text":original,"splitGroupId":"g1","splitIndex":1,"splitCount":2}],"chunk":{"hasMore":true},"carryoverMemoryIds":[],"rebuilding":false});
        let rendered = format(&data);
        assert!(rendered.starts_with("# Input data\n"));
        assert_eq!(rendered.matches(original).count(), 2);
        assert!(rendered.contains(&format!("````text\n{original}\n````")));
        for expected in [
            "A\nB",
            "2026-10-10T12:00:00+05:30",
            "判断対象。",
            "` m1 `",
            "**` input `**: true",
            "**` input `**: false",
            "**` hasMore `**: true",
            "_Empty array._",
        ] {
            assert!(rendered.contains(expected), "{expected}");
        }
        assert!(!rendered.contains("\\r\\n"));
        assert!(!rendered.contains("\"memories\":"));
    }

    #[test]
    fn distinguishes_unknown_empty_and_false_without_losing_review_fields() {
        let rendered = format(
            &json!({"pairs":[{"pair":"p1","source":{"topic":"t1","position":"planned","validTime":{"from":{"kind":"unknown"},"to":{"kind":"unbounded"}}},"candidate":{"topic":"t2"},"notes":""}],"topics":[],"missing":null,"flag":false,"zero":0,"emptyObject":{}}),
        );
        for expected in [
            "` p1 `",
            "` t1 `",
            "` t2 `",
            "` planned `",
            "` unknown `",
            "` unbounded `",
            "**` missing `**: null",
            "**` flag `**: false",
            "**` zero `**: 0",
            "_Empty object._",
            "_Empty array._",
            "```text\n\n```",
        ] {
            assert!(rendered.contains(expected), "{expected}");
        }
        assert_eq!(
            format(&json!("# Already Markdown\n\nOriginal.")),
            "# Already Markdown\n\nOriginal."
        );
        assert_eq!(
            format(&json!("{\"original\":true}")),
            "# Input data\n```text\n{\"original\":true}\n```\n\n"
        );
    }

    #[test]
    fn an_item_measures_what_it_adds_to_its_array() {
        let items = [
            json!({"id":"m1","text":"one\ntwo"}),
            json!("plain"),
            json!(3),
        ];
        let whole = format(&json!({ "items": items }));
        let empty = format(&json!({ "items": [] }));
        let added: usize = items
            .iter()
            .enumerate()
            .map(|(index, item)| array_item_len(item, index, 3))
            .sum();
        assert_eq!(whole.len(), empty.len() - EMPTY_ARRAY.len() + added);
    }
}
