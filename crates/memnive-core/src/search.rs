//! `search`: what is known about a subject, closest first.
//!
//! The input and output types here are a first outline. Stream G settles
//! them when it implements the operation.

use crate::cancel::Cancel;
use crate::db::Core;
use crate::error::Result;
use crate::ids::ScopeId;
use crate::types::{Period, VectorTarget};

/// The Vector of the query, made by the caller.
#[derive(Clone, Debug, PartialEq)]
pub struct QueryVector {
    /// The target the Vector was made for.
    pub target: VectorTarget,
    /// The Vector of the whole query.
    pub vector: Vec<f32>,
    /// The lowest similarity (0 to 1) of a semantic candidate; 0.78 when absent.
    pub min_similarity: Option<f64>,
}

/// The input of `search`.
#[derive(Clone, Debug, PartialEq)]
pub struct SearchInput {
    /// The Scopes to read.
    pub scope_ids: Vec<ScopeId>,
    /// The query; required.
    pub query: String,
    /// The Vector of the query, for semantic candidates.
    pub query_vector: Option<QueryVector>,
    /// The period of the time it was said (or saved, when that is unknown).
    pub period: Option<Period>,
    /// The record time; the time of the last write when absent.
    pub known_at: Option<i64>,
    /// The most results (1 to 100; 20 when absent).
    pub limit: Option<u32>,
}

/// The output of `search`.
#[derive(Clone, Debug, PartialEq)]
pub struct SearchOutput {
    /// The number of candidates before the limit was applied.
    pub candidates: u64,
    /// The record time that was used; put it into references.
    pub known_at: i64,
}

#[expect(unused_variables, reason = "implemented by stream G")]
impl Core {
    /// Returns the closest records for a query: lexical closeness, semantic
    /// closeness and relations combined by reciprocal rank fusion. There is
    /// no next page.
    ///
    /// # Errors
    /// - [`crate::Error::UnknownScope`] for an unknown Scope.
    /// - [`crate::Error::Invalid`] for an input out of range.
    pub fn search(&self, input: &SearchInput, cancel: &Cancel) -> Result<SearchOutput> {
        todo!()
    }
}
