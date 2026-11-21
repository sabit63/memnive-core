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
