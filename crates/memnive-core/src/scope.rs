//! The list of Scopes.

use crate::cancel::Cancel;
use crate::db::{Core, Writer, require_scope};
use crate::error::{Error, Result};
use crate::ids::ScopeId;
use crate::text::validate_text;
use rusqlite::{ffi, params};

/// The kind of a Scope. A database has at most one Global Scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScopeKind {
    /// The single Scope shared by every project.
    Global,
    /// One project.
    Project,
}

impl ScopeKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Project => "project",
        }
    }

    fn from_stored(kind: &str) -> Option<Self> {
        [Self::Global, Self::Project]
            .into_iter()
            .find(|value| value.as_str() == kind)
    }
}

/// What an alias of a Scope names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AliasKind {
    /// The path of a project.
    ProjectPath,
    /// A git remote, already normalized by the caller.
    GitRemote,
    /// A display name.
    DisplayName,
    /// A label used by imports.
    ImportLabel,
}

impl AliasKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::ProjectPath => "project_path",
            Self::GitRemote => "git_remote",
            Self::DisplayName => "display_name",
            Self::ImportLabel => "import_label",
        }
    }

    fn from_stored(kind: &str) -> Option<Self> {
        [
            Self::ProjectPath,
            Self::GitRemote,
            Self::DisplayName,
            Self::ImportLabel,
        ]
        .into_iter()
        .find(|value| value.as_str() == kind)
    }
}

/// One alias of a Scope, stored exactly as given. No two Scopes share one.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ScopeAlias {
    /// What the alias names.
    pub kind: AliasKind,
    /// The alias (1 to 4,096 scalars).
    pub value: String,
}

/// A Scope and its aliases.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scope {
    /// The Scope ID.
    pub id: ScopeId,
    /// Global or Project.
    pub kind: ScopeKind,
    /// The unique name (1 to 64 scalars).
    pub name: String,
    /// The aliases.
    pub aliases: Vec<ScopeAlias>,
}

/// What `update_scope` changes; a `None` field is left as it is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScopeUpdate {
    /// The new name.
    pub name: Option<String>,
    /// The new aliases, replacing all the old ones.
    pub aliases: Option<Vec<ScopeAlias>>,
}

impl Core {
    /// Creates a Scope and returns its ID.
    ///
    /// # Errors
    /// - [`crate::Error::Invalid`] for a name or alias out of range.
    /// - [`crate::Error::ScopeConflict`] for a second Global Scope, a name in
    ///   use or an alias in use.
    pub fn create_scope(
        &self,
        kind: ScopeKind,
        name: &str,
        aliases: &[ScopeAlias],
        cancel: &Cancel,
    ) -> Result<ScopeId> {
        cancel.check()?;
        validate_text("name", name, 64)?;
        validate_aliases(aliases, cancel)?;
        self.write(cancel, |writer| {
            let id = ScopeId::random();
            writer
                .prepare_cached(
                    "INSERT INTO scope(scope_id, kind, name, created_at) VALUES (?, ?, ?, ?)",
                )?
                .execute(params![id, kind.as_str(), name, writer.now()])
                .map_err(scope_name_or_kind_conflict)?;
            insert_aliases(writer, id, aliases)?;
            Ok(id)
        })
    }

    /// Changes the name or the aliases of a Scope.
    ///
    /// # Errors
    /// - [`crate::Error::UnknownScope`] for an unknown Scope.
    /// - [`crate::Error::Invalid`] for a name or alias out of range.
    /// - [`crate::Error::ScopeConflict`] for a name or alias in use.
    pub fn update_scope(
        &self,
        scope_id: ScopeId,
        update: &ScopeUpdate,
        cancel: &Cancel,
    ) -> Result<()> {
        cancel.check()?;
        if let Some(name) = &update.name {
            validate_text("name", name, 64)?;
        }
        if let Some(aliases) = &update.aliases {
            validate_aliases(aliases, cancel)?;
        }
        self.write(cancel, |writer| {
            require_scope(writer, scope_id)?;
            if let Some(name) = &update.name {
                writer
                    .prepare_cached("UPDATE scope SET name = ? WHERE scope_id = ?")?
                    .execute(params![name, scope_id])
                    .map_err(scope_name_or_kind_conflict)?;
            }
            if let Some(aliases) = &update.aliases {
                writer
                    .prepare_cached("DELETE FROM scope_alias WHERE scope_id = ?")?
                    .execute([scope_id])?;
                insert_aliases(writer, scope_id, aliases)?;
            }
            Ok(())
        })
    }

    /// Lists every Scope with its aliases.
    ///
    /// # Errors
    /// Returns an error if the read fails.
    pub fn list_scopes(&self, cancel: &Cancel) -> Result<Vec<Scope>> {
        self.read(cancel, |reader| {
            let mut statement = reader.prepare_cached(
                "SELECT s.scope_id, s.kind, s.name, a.kind, a.value FROM scope AS s \
                 LEFT JOIN scope_alias AS a ON a.scope_id = s.scope_id \
                 WHERE s.name IS NOT NULL \
                 ORDER BY s.name, a.kind, a.value",
            )?;
            let mut rows = statement.query([])?;
            let mut scopes: Vec<Scope> = Vec::new();
            while let Some(row) = rows.next()? {
                reader.check()?;
                let id = row.get(0)?;
                if scopes.last().is_none_or(|scope| scope.id != id) {
                    let kind: String = row.get(1)?;
                    scopes.push(Scope {
                        id,
                        kind: ScopeKind::from_stored(&kind)
                            .ok_or(Error::Corrupt("unknown Scope kind"))?,
                        name: row.get(2)?,
                        aliases: Vec::new(),
                    });
                }
                if let (Some(scope), Some(kind)) =
                    (scopes.last_mut(), row.get::<_, Option<String>>(3)?)
                {
                    scope.aliases.push(ScopeAlias {
                        kind: AliasKind::from_stored(&kind)
                            .ok_or(Error::Corrupt("unknown Scope alias kind"))?,
                        value: row.get(4)?,
                    });
                }
            }
            Ok(scopes)
        })
    }
}

fn validate_aliases(aliases: &[ScopeAlias], cancel: &Cancel) -> Result<()> {
    for alias in aliases {
        cancel.check()?;
        validate_text("value", &alias.value, 4_096)?;
    }
    Ok(())
}

fn insert_aliases(writer: &Writer<'_>, scope_id: ScopeId, aliases: &[ScopeAlias]) -> Result<()> {
    let mut insert = writer.prepare_cached(
        "INSERT INTO scope_alias(scope_id, kind, value) VALUES (?, ?, ?) \
         ON CONFLICT(kind, value) DO NOTHING",
    )?;
    for alias in aliases {
        writer.check()?;
        if insert.execute(params![scope_id, alias.kind.as_str(), alias.value])? == 0 {
            return Err(Error::ScopeConflict);
        }
    }
    Ok(())
}

fn scope_name_or_kind_conflict(error: rusqlite::Error) -> Error {
    if error
        .sqlite_error()
        .is_some_and(|error| error.extended_code == ffi::SQLITE_CONSTRAINT_UNIQUE)
    {
        Error::ScopeConflict
    } else {
        error.into()
    }
}

#[cfg(test)]
mod tests;
