use crate::{Result, db::Reader};
use rusqlite::{OptionalExtension, Params};

/// Failure marks that remain for one Scope and one kind of work.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkFailureSummary {
    /// Total number of marked targets or subjects across all reasons.
    pub count: u64,
    /// The most frequent stored reason code, or `None` when there are no marks.
    /// Ties are broken by ascending code.
    pub reason: Option<String>,
}

impl WorkFailureSummary {
    pub(crate) fn read(reader: &Reader<'_>, from: &str, params: impl Params) -> Result<Self> {
        // The window sums the per-reason counts before LIMIT selects the representative.
        let sql = format!(
            "SELECT sum(count(*)) OVER (), f.reason FROM {from}
             GROUP BY f.reason ORDER BY count(*) DESC, f.reason LIMIT 1"
        );
        Ok(reader
            .prepare_cached(&sql)?
            .query_row(params, |row| {
                Ok(Self {
                    count: row.get::<_, i64>(0)?.unsigned_abs(),
                    reason: Some(row.get(1)?),
                })
            })
            .optional()?
            .unwrap_or_default())
    }
}
