//! SQL predicates for knowledge at a record time resolved by `db::known_at`.

/// Selects Claim, Topic and Entity rows published by `:known_at`. Drafts
/// have a NULL `known_from`, so they do not satisfy the comparison.
/// `alias` is an identifier from the caller's SQL.
pub(crate) fn published_at(alias: &str) -> String {
    format!("{alias}.known_from <= :known_at")
}

/// Selects judgment and profile rows whose half-open history includes
/// `:known_at`. `alias` is an identifier from the caller's SQL.
pub(crate) fn open_at(alias: &str) -> String {
    format!(
        "{} AND ({alias}.known_to IS NULL OR {alias}.known_to > :known_at)",
        published_at(alias)
    )
}
