//! Storage shared by the four Vector subjects.

use rusqlite::{Connection, OptionalExtension, params};

use crate::db::Writer;
use crate::error::{Error, Invalid, InvalidReason, Result};
use crate::ids::TargetId;
use crate::types::{VectorSubject, VectorTarget};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum EntityField {
    Name,
    Description,
}

impl EntityField {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Description => "description",
        }
    }
}

pub(super) struct SubjectStorage {
    table: &'static str,
    id: &'static str,
    text: &'static str,
    eligible: &'static str,
    vectors: &'static str,
    failures: &'static str,
    foreign_key: &'static str,
    field: Option<EntityField>,
}

const MEMORY: SubjectStorage = SubjectStorage {
    table: "memory_input",
    id: "input_id",
    text: "body",
    eligible: "1",
    vectors: "memory_vector",
    failures: "vector_failure",
    foreign_key: "input_row_id",
    field: None,
};

const CLAIM: SubjectStorage = SubjectStorage {
    table: "claim",
    id: "claim_id",
    text: "text",
    eligible: "s.known_from IS NOT NULL",
    vectors: "claim_vector",
    failures: "claim_vector_failure",
    foreign_key: "claim_row_id",
    field: None,
};

const ENTITY_NAME: SubjectStorage = SubjectStorage {
    table: "entity",
    id: "entity_id",
    text: EntityField::Name.as_str(),
    eligible: "s.known_from IS NOT NULL",
    vectors: "entity_vector",
    failures: "entity_vector_failure",
    foreign_key: "entity_row_id",
    field: Some(EntityField::Name),
};

const ENTITY_DESCRIPTION: SubjectStorage = SubjectStorage {
    text: EntityField::Description.as_str(),
    eligible: "s.known_from IS NOT NULL AND s.description IS NOT NULL",
    field: Some(EntityField::Description),
    ..ENTITY_NAME
};

impl SubjectStorage {
    pub(super) fn for_subject(subject: VectorSubject) -> Self {
        match subject {
            VectorSubject::Memory => MEMORY,
            VectorSubject::Claim => CLAIM,
            VectorSubject::EntityName => ENTITY_NAME,
            VectorSubject::EntityDescription => ENTITY_DESCRIPTION,
        }
    }

    pub(super) fn entity_field(&self) -> Option<EntityField> {
        self.field
    }

    // These fragments interpolate only schema identifiers and fixed field values.
    fn exists_sql(&self, table: &str) -> String {
        let field_filter = self.field.map_or_else(String::new, |field| {
            format!(" AND field = '{}'", field.as_str())
        });
        format!(
            "EXISTS (SELECT 1 FROM {table} WHERE target_id = ?1 \
             AND {} = s.row_id{field_filter})",
            self.foreign_key
        )
    }

    pub(super) fn missing_sql(&self) -> String {
        // One bound JSON array keeps the Scope list independent of SQLite's
        // parameter count limit. unhex converts the UUIDs back to BLOBs.
        format!(
            "SELECT s.{id}, s.{text} FROM {table} AS s \
             WHERE s.scope_id IN (SELECT unhex(value, '-') FROM json_each(?2)) \
               AND {eligible} AND NOT {has_vector} AND NOT {has_failure} \
             ORDER BY s.row_id LIMIT ?3",
            id = self.id,
            text = self.text,
            table = self.table,
            eligible = self.eligible,
            has_vector = self.exists_sql(self.vectors),
            has_failure = self.exists_sql(self.failures),
        )
    }

    pub(super) fn subject_row_sql(&self) -> String {
        format!(
            "SELECT s.row_id FROM {} AS s JOIN scope ON scope.scope_id = s.scope_id \
             WHERE s.{} = ? AND scope.name IS NOT NULL AND {}",
            self.table, self.id, self.eligible
        )
    }

    pub(super) fn subject_text_sql(&self) -> String {
        format!(
            "SELECT s.row_id, CASE WHEN NOT {has_vector} THEN s.{text} END \
             FROM {table} AS s JOIN scope ON scope.scope_id = s.scope_id \
             WHERE s.{id} = ?2 AND scope.name IS NOT NULL AND {eligible}",
            has_vector = self.exists_sql(self.vectors),
            text = self.text,
            table = self.table,
            id = self.id,
            eligible = self.eligible,
        )
    }

    fn field_columns(&self) -> (&'static str, String) {
        self.field.map_or_else(
            || ("", String::new()),
            |field| (", field", format!(", '{}'", field.as_str())),
        )
    }

    pub(super) fn insert_vector_sql(&self) -> String {
        let (field_column, field_value) = self.field_columns();
        format!(
            "INSERT INTO {}(target_id, {}{field_column}, chunk_index, \
             start_char, end_char, embedding) VALUES (?, ?{field_value}, ?, ?, ?, ?)",
            self.vectors, self.foreign_key
        )
    }

    pub(super) fn clear_failure_sql(&self) -> String {
        let field_filter = self.field.map_or_else(String::new, |field| {
            format!(" AND field = '{}'", field.as_str())
        });
        format!(
            "DELETE FROM {} WHERE target_id = ? AND {} = ?{field_filter}",
            self.failures, self.foreign_key
        )
    }

    pub(super) fn mark_failure_sql(&self) -> String {
        let (field_column, field_value) = self.field_columns();
        format!(
            "INSERT INTO {table}(target_id, {foreign_key}{field_column}, reason) \
             VALUES (?, ?{field_value}, ?) \
             ON CONFLICT(target_id, {foreign_key}{field_column}) \
             DO UPDATE SET reason = excluded.reason",
            table = self.failures,
            foreign_key = self.foreign_key,
        )
    }
}

pub(super) fn target_registered(db: &Connection, target: &VectorTarget) -> Result<bool> {
    let stored = db
        .prepare_cached("SELECT dimensions, max_chars FROM vector_target WHERE target_id = ?")?
        .query_row([target.id], |row| {
            Ok((row.get::<_, u32>(0)?, row.get::<_, u32>(1)?))
        })
        .optional()?;
    if stored.is_some_and(|stored| stored != (target.dimensions, target.max_chars)) {
        return Err(Error::VectorTargetMismatch);
    }
    for (field, value) in [
        ("dimensions", target.dimensions),
        ("max_chars", target.max_chars),
    ] {
        if value == 0 {
            return Err(Invalid::new(field, InvalidReason::OutOfRange).into());
        }
    }
    Ok(stored.is_some())
}

pub(super) fn register_target(writer: &Writer<'_>, target: &VectorTarget) -> Result<()> {
    writer
        .prepare_cached(
            "INSERT INTO vector_target(target_id, dimensions, max_chars) VALUES (?, ?, ?)",
        )?
        .execute(params![target.id, target.dimensions, target.max_chars])?;
    Ok(())
}

pub(super) fn clear_failures(writer: &Writer<'_>, target: TargetId) -> Result<u64> {
    delete_rows(
        writer,
        target,
        [MEMORY.failures, CLAIM.failures, ENTITY_NAME.failures],
    )
}

pub(super) fn delete_embeddings(writer: &Writer<'_>, target: TargetId) -> Result<u64> {
    delete_rows(
        writer,
        target,
        [MEMORY.vectors, CLAIM.vectors, ENTITY_NAME.vectors],
    )
}

fn delete_rows(writer: &Writer<'_>, target: TargetId, tables: [&str; 3]) -> Result<u64> {
    let mut count = 0;
    for table in tables {
        writer.check()?;
        count += writer
            .prepare_cached(&format!("DELETE FROM {table} WHERE target_id = ?"))?
            .execute([target])? as u64;
    }
    Ok(count)
}
