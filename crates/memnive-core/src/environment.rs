//! Registration and history of the Environments that supply Memories.

use crate::text::validate_text;
use crate::{Cancel, Core, EnvironmentId, Error, Invalid, InvalidReason, Result};
use rusqlite::{Connection, OptionalExtension, params};

/// What a device reports about itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvironmentInfo {
    /// The device name.
    pub name: String,
    /// The operating system.
    pub os: String,
    /// The operating system version.
    pub os_version: String,
}

/// One state of the information, from its recording until the next record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EnvironmentInfoRecord {
    /// The information reported at this time.
    pub info: EnvironmentInfo,
    /// When the information was registered.
    pub known_from: i64,
}

/// One registered Environment and its device history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Environment {
    /// The identifier supplied by the caller.
    pub id: EnvironmentId,
    /// When the Environment was first registered.
    pub created_at: i64,
    /// Oldest first, always containing at least the first report.
    pub history: Vec<EnvironmentInfoRecord>,
    /// When a Memory was last saved in it, or None when it holds no Memory.
    pub last_saved_at: Option<i64>,
}

pub(crate) const FILTER_SQL: &str =
    " AND r.environment_id IN (SELECT unhex(value, '-') FROM json_each(:environments))";

/// Returns the Environment predicate and its binding for a record aliased as `r`.
pub(crate) fn bind_filter(ids: Option<&str>) -> (&'static str, Option<(&'static str, &str)>) {
    match ids {
        Some(ids) => (FILTER_SQL, Some((":environments", ids))),
        None => ("", None),
    }
}

pub(crate) const UNKNOWN: Invalid = Invalid::new("environment_id", InvalidReason::Unknown);

pub(crate) fn exists(db: &Connection, id: EnvironmentId) -> Result<bool> {
    Ok(db
        .prepare_cached("SELECT 1 FROM environment WHERE environment_id = ?")?
        .exists([id])?)
}

pub(crate) fn encode_filter(
    ids: Option<&[EnvironmentId]>,
    cancel: &Cancel,
) -> Result<Option<String>> {
    let Some(ids) = ids else { return Ok(None) };
    if ids.is_empty() {
        return Err(Invalid::new("environment_ids", InvalidReason::Empty).into());
    }
    let mut values = Vec::with_capacity(ids.len());
    for id in ids {
        cancel.check()?;
        values.push(id.to_string());
    }
    Ok(Some(serde_json::to_string(&values).map_err(|_| {
        Error::Corrupt("failed to encode Environments")
    })?))
}

impl Core {
    /// Registers an Environment, appending a history record only when the information changes.
    ///
    /// # Errors
    /// Returns an error for invalid text, cancellation or a database failure.
    pub fn register_environment(
        &self,
        id: EnvironmentId,
        info: &EnvironmentInfo,
        cancel: &Cancel,
    ) -> Result<()> {
        cancel.check()?;
        for (field, value) in [
            ("name", &info.name),
            ("os", &info.os),
            ("os_version", &info.os_version),
        ] {
            validate_text(field, value, 64)?;
        }
        let matches_latest = |db: &Connection| -> Result<Option<bool>> {
            Ok(db
                .prepare_cached(
                    "SELECT name = ?2 AND os = ?3 AND os_version = ?4 FROM environment_info
                     WHERE environment_id = ?1 ORDER BY known_from DESC LIMIT 1",
                )?
                .query_row(params![id, info.name, info.os, info.os_version], |row| {
                    row.get(0)
                })
                .optional()?)
        };
        if self.read(cancel, |reader| matches_latest(reader))? == Some(true) {
            return Ok(());
        }
        self.write(cancel, |writer| {
            // Another registration may have committed since the read.
            let unchanged = matches_latest(writer)?;
            if unchanged == Some(true) {
                return Ok(());
            }
            let now = writer.now();
            if unchanged.is_none() {
                writer
                    .prepare_cached(
                        "INSERT INTO environment(environment_id, created_at) VALUES (?, ?)",
                    )?
                    .execute(params![id, now])?;
            }
            writer
                .prepare_cached(
                    "INSERT INTO environment_info(environment_id, name, os, os_version, known_from)
                     VALUES (?, ?, ?, ?, ?)",
                )?
                .execute(params![id, info.name, info.os, info.os_version, now])?;
            Ok(())
        })
    }

    /// Lists registered Environments in ascending ID order with their history and last remaining Memory.
    ///
    /// # Errors
    /// Returns an error for cancellation or a failed read.
    pub fn list_environments(&self, cancel: &Cancel) -> Result<Vec<Environment>> {
        self.read(cancel, |reader| {
            let mut statement = reader.prepare_cached(
                "WITH latest AS (
                    SELECT environment_id, max(row_id) AS last_row
                    FROM memory_input INDEXED BY memory_input_by_time
                    WHERE scope_id IN (SELECT scope_id FROM scope WHERE name IS NOT NULL)
                    GROUP BY environment_id
                 )
                 SELECT e.environment_id, e.created_at, m.saved_at, i.name, i.os, i.os_version, i.known_from
                 FROM environment e JOIN environment_info i ON i.environment_id = e.environment_id
                 LEFT JOIN latest ON latest.environment_id = e.environment_id
                 LEFT JOIN memory_input m ON m.row_id = latest.last_row
                 ORDER BY e.environment_id, i.known_from"
            )?;
            let mut rows = statement.query([])?;
            let mut environments: Vec<Environment> = Vec::new();
            while let Some(row) = rows.next()? {
                reader.check()?;
                let id = row.get(0)?;
                let record = EnvironmentInfoRecord {
                    info: EnvironmentInfo {
                        name: row.get(3)?,
                        os: row.get(4)?,
                        os_version: row.get(5)?,
                    },
                    known_from: row.get(6)?,
                };
                if let Some(last) = environments.last_mut().filter(|last| last.id == id) {
                    last.history.push(record);
                } else {
                    environments.push(Environment {
                        id,
                        created_at: row.get(1)?,
                        history: vec![record],
                        last_saved_at: row.get(2)?,
                    });
                }
            }
            Ok(environments)
        })
    }
}

#[cfg(test)]
mod tests;
