//! Persists identity candidates when an Entity is published.

use super::Pair;
use crate::db::Writer;
use crate::error::Result;
use crate::ids::ScopeId;
use rusqlite::{Statement, params};
use std::collections::HashMap;

const INSERT_PAIR: &str =
    "INSERT INTO entity_candidate(left_entity_row_id, right_entity_row_id) VALUES (?, ?)
     ON CONFLICT(left_entity_row_id, right_entity_row_id) DO NOTHING";

fn insert_pair(insert: &mut Statement<'_>, a: i64, b: i64) -> Result<()> {
    let pair = Pair::ordered(a, b);
    insert.execute(params![pair.first, pair.second])?;
    Ok(())
}

/// Writes name matches for Entities published by this transaction.
pub(crate) fn write_name_candidates(writer: &Writer<'_>, scope: ScopeId) -> Result<()> {
    let now = writer.now();
    let mut select = writer
        .prepare_cached("SELECT row_id, name FROM entity WHERE scope_id = ? AND known_from = ?")?;
    let mut rows = select.query(params![scope, now])?;
    let mut published = HashMap::<String, Vec<i64>>::new();
    while let Some(row) = rows.next()? {
        writer.check()?;
        published
            .entry(normalize_name(&row.get::<_, String>(1)?))
            .or_default()
            .push(row.get(0)?);
    }
    if published.is_empty() {
        return Ok(());
    }

    let mut select = writer.prepare_cached(
        "SELECT row_id, name, known_from FROM entity WHERE scope_id = ? AND known_from IS NOT NULL",
    )?;
    let mut rows = select.query([scope])?;
    let mut insert = writer.prepare_cached(INSERT_PAIR)?;
    while let Some(row) = rows.next()? {
        writer.check()?;
        let peer: i64 = row.get(0)?;
        let published_now = row.get::<_, i64>(2)? == now;
        if let Some(matches) = published.get(&normalize_name(&row.get::<_, String>(1)?)) {
            for &entity in matches {
                writer.check()?;
                // When both endpoints were just published, visit the pair once.
                if !published_now || entity < peer {
                    insert_pair(&mut insert, entity, peer)?;
                }
            }
        }
    }
    Ok(())
}

fn normalize_name(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}
