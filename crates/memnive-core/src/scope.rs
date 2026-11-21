//! The list of Scopes.

use crate::cancel::Cancel;
use crate::db::Core;
use crate::error::Result;
use crate::ids::ScopeId;

/// The kind of a Scope. A database has at most one Global Scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScopeKind {
    /// The single Scope shared by every project.
    Global,
    /// One project.
    Project,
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

#[expect(unused_variables, reason = "implemented by stream A")]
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
        todo!()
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
        todo!()
    }

    /// Lists every Scope with its aliases.
    ///
    /// # Errors
    /// Returns an error if the read fails.
    pub fn list_scopes(&self, cancel: &Cancel) -> Result<Vec<Scope>> {
        todo!()
    }
}
