use rusqlite::{OptionalExtension, Params, Row, named_params};

use super::visibility::{open_at, published_at};
use super::{ClaimView, EntityClaim, EntityView, ProfileView, TopicClaim, TopicView};
use crate::db::Reader;
use crate::error::{Error, Result};
use crate::ids::{ClaimId, EntityId, ScopeId, TopicId};
use crate::model::{EvidenceSpan, Position, TimeAxis, TimeBound, TopicCategory};

pub(crate) fn claim(
    reader: &Reader<'_>,
    scope: ScopeId,
    id: ClaimId,
    known_at: i64,
) -> Result<Option<ClaimView>> {
    let sql = format!(
        "SELECT c.row_id, c.text, c.position, c.known_from, c.environment_id FROM claim AS c
         WHERE c.scope_id = :scope AND c.claim_id = :id AND {}",
        published_at("c")
    );
    let row = reader
        .prepare_cached(&sql)?
        .query_row(
            named_params! { ":scope": scope, ":id": id, ":known_at": known_at },
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    let Some((row_id, text, position, known_from, environment_id)) = row else {
        return Ok(None);
    };

    let position = position
        .as_deref()
        .map(|stored| Position::from_stored(stored).ok_or(Error::Corrupt("unknown Claim position")))
        .transpose()?;
    let evidence = reader.claim_evidence(row_id, scope, known_at)?;
    let (valid_from, valid_to, occurred) = reader.claim_times(row_id, scope, known_at)?;
    Ok(Some(ClaimView {
        id,
        text,
        position,
        valid_from,
        valid_to,
        occurred,
        evidence,
        known_from,
        environment_id,
    }))
}

type ClaimTimes = (TimeBound, TimeBound, Option<(TimeBound, TimeBound)>);

impl Reader<'_> {
    pub(crate) fn claim_evidence(
        &self,
        row_id: i64,
        scope: ScopeId,
        known_at: i64,
    ) -> Result<Vec<EvidenceSpan>> {
        collect(
            self,
            "SELECT m.input_id, e.start_char, e.end_char FROM claim_evidence AS e
             CROSS JOIN memory_input AS m ON m.row_id = e.input_row_id
             WHERE e.claim_row_id = :row AND m.scope_id = :scope AND m.saved_at <= :known_at
             ORDER BY e.position",
            named_params! { ":row": row_id, ":scope": scope, ":known_at": known_at },
            |row| {
                Ok(EvidenceSpan {
                    input_id: row.get(0)?,
                    start_char: row.get(1)?,
                    end_char: row.get(2)?,
                })
            },
        )
    }

    pub(crate) fn claim_times(
        &self,
        row_id: i64,
        scope: ScopeId,
        known_at: i64,
    ) -> Result<ClaimTimes> {
        // A basis indexes the evidence returned at this snapshot. Build the mapping
        // only when a boundary refers to evidence, and reuse it for the other axes.
        let mut times = self.prepare_cached(
            "WITH visible AS MATERIALIZED (
                 SELECT e.position, row_number() OVER (ORDER BY e.position) - 1 AS basis
                 FROM claim_evidence AS e CROSS JOIN memory_input AS m ON m.row_id = e.input_row_id
                 WHERE e.claim_row_id = :row AND m.scope_id = :scope AND m.saved_at <= :known_at
             )
             SELECT t.axis, t.kind, t.value,
                    CASE WHEN t.basis_position IS NOT NULL THEN
                        (SELECT basis FROM visible WHERE position = t.basis_position)
                    END, t.offset_days, t.resolved_at
             FROM claim_time AS t WHERE t.claim_row_id = :row",
        )?;
        let mut rows = times
            .query(named_params! { ":row": row_id, ":scope": scope, ":known_at": known_at })?;
        let (mut valid_from, mut valid_to, mut occurred_from, mut occurred_to) =
            (None, None, None, None);
        while let Some(row) = rows.next()? {
            self.check()?;
            let axis: String = row.get(0)?;
            let slot = match TimeAxis::from_stored(&axis) {
                Some(TimeAxis::ValidFrom) => &mut valid_from,
                Some(TimeAxis::ValidTo) => &mut valid_to,
                Some(TimeAxis::OccurredFrom) => &mut occurred_from,
                Some(TimeAxis::OccurredTo) => &mut occurred_to,
                None => return Err(Error::Corrupt("unknown Claim time axis")),
            };
            *slot = Some(time_bound(row)?);
        }
        let occurred = match (occurred_from, occurred_to) {
            (None, None) => None,
            (Some(from), Some(to)) => Some((from, to)),
            _ => return Err(Error::Corrupt("incomplete Claim occurrence boundaries")),
        };
        Ok((
            valid_from.ok_or(Error::Corrupt("missing Claim validity start"))?,
            valid_to.ok_or(Error::Corrupt("missing Claim validity end"))?,
            occurred,
        ))
    }
}

fn time_bound(row: &Row<'_>) -> Result<TimeBound> {
    let kind: String = row.get(1)?;
    let basis: Option<u32> = row.get(3)?;
    Ok(match (kind.as_str(), basis) {
        ("unknown", _) | ("absolute" | "relative", None) => TimeBound::Unknown,
        ("unbounded", _) => TimeBound::Unbounded,
        ("absolute", Some(basis)) => TimeBound::Absolute {
            value: row.get(2)?,
            basis,
            resolved_at: row.get(5)?,
        },
        ("relative", Some(basis)) => TimeBound::Relative {
            basis,
            offset_days: row.get(4)?,
            resolved_at: row.get(5)?,
        },
        _ => return Err(Error::Corrupt("unknown Claim time boundary kind")),
    })
}

pub(super) fn topic(
    reader: &Reader<'_>,
    scope: ScopeId,
    id: TopicId,
    known_at: i64,
) -> Result<Option<TopicView>> {
    let sql = format!(
        "SELECT t.row_id, t.title, t.category, t.known_from, t.environment_id FROM topic AS t
         WHERE t.scope_id = :scope AND t.topic_id = :id AND {}",
        published_at("t")
    );
    let row = reader
        .prepare_cached(&sql)?
        .query_row(
            named_params! { ":scope": scope, ":id": id, ":known_at": known_at },
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get(1)?,
                    row.get::<_, String>(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    let Some((row_id, title, category, known_from, environment_id)) = row else {
        return Ok(None);
    };
    let category =
        TopicCategory::from_stored(&category).ok_or(Error::Corrupt("unknown Topic category"))?;
    let claims = collect(
        reader,
        &format!(
            "SELECT c.claim_id, c.text FROM topic_member AS m
             JOIN claim AS c ON c.row_id = m.claim_row_id
             WHERE m.topic_row_id = :row AND c.scope_id = :scope AND {} ORDER BY m.claim_row_id",
            published_at("c")
        ),
        named_params! { ":row": row_id, ":scope": scope, ":known_at": known_at },
        |row| {
            Ok(TopicClaim {
                claim_id: row.get(0)?,
                text: row.get(1)?,
            })
        },
    )?;
    Ok(Some(TopicView {
        id,
        title,
        category,
        claims,
        known_from,
        environment_id,
    }))
}

pub(super) fn entity(
    reader: &Reader<'_>,
    scope: ScopeId,
    id: EntityId,
    known_at: i64,
) -> Result<Option<EntityView>> {
    let sql = format!(
        "SELECT e.row_id, e.name, e.description, e.known_from, e.environment_id FROM entity AS e
         WHERE e.scope_id = :scope AND e.entity_id = :id AND {}",
        published_at("e")
    );
    let row = reader
        .prepare_cached(&sql)?
        .query_row(
            named_params! { ":scope": scope, ":id": id, ":known_at": known_at },
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    let Some((row_id, name, description, known_from, environment_id)) = row else {
        return Ok(None);
    };
    let claims = collect(
        reader,
        &format!(
            "SELECT c.claim_id, ec.is_target FROM entity_claim AS ec
             JOIN claim AS c ON c.row_id = ec.claim_row_id
             WHERE ec.entity_row_id = :row AND c.scope_id = :scope AND {} ORDER BY ec.claim_row_id",
            published_at("c")
        ),
        named_params! { ":row": row_id, ":scope": scope, ":known_at": known_at },
        |row| {
            Ok(EntityClaim {
                claim_id: row.get(0)?,
                is_target: row.get(1)?,
            })
        },
    )?;
    let profile = profile_view(
        reader,
        scope,
        profile_row(reader, scope, row_id, known_at)?,
        known_at,
    )?;
    Ok(Some(EntityView {
        id,
        name,
        description,
        claims,
        profile,
        known_from,
        environment_id,
    }))
}

pub(crate) fn profile_row(
    reader: &Reader<'_>,
    scope: ScopeId,
    entity_row: i64,
    known_at: i64,
) -> Result<i64> {
    let sql = format!(
        "SELECT p.row_id FROM entity_profile_member AS m
         CROSS JOIN entity_profile AS p ON p.row_id = m.profile_row_id
         WHERE m.entity_row_id = :entity AND p.scope_id = :scope AND {}",
        open_at("m"),
    );
    reader
        .prepare_cached(&sql)?
        .query_row(
            named_params! { ":entity": entity_row, ":scope": scope, ":known_at": known_at },
            |row| row.get(0),
        )
        .optional()?
        .ok_or(Error::Corrupt("published Entity membership"))
}

pub(crate) fn profile_view(
    reader: &Reader<'_>,
    scope: ScopeId,
    profile: i64,
    known_at: i64,
) -> Result<ProfileView> {
    let sql = format!(
        "SELECT n.name, creator.description FROM entity_profile_name AS n
         CROSS JOIN entity AS creator ON creator.row_id = n.creator_entity_row_id
         WHERE n.profile_row_id = :row AND creator.scope_id = :scope AND {}",
        open_at("n"),
    );
    let (name, description) = reader
        .prepare_cached(&sql)?
        .query_row(
            named_params! { ":row": profile, ":scope": scope, ":known_at": known_at },
            |row| Ok((Some(row.get(0)?), row.get(1)?)),
        )
        .optional()?
        .unwrap_or_default();
    let members = collect(
        reader,
        &profile_members_sql(),
        named_params! { ":row": profile, ":scope": scope, ":known_at": known_at },
        |row| row.get(0),
    )?;
    Ok(ProfileView {
        name,
        description,
        members,
    })
}

pub(super) fn profile_members_sql() -> String {
    format!(
        "SELECT e.entity_id FROM entity_profile_member AS m
         CROSS JOIN entity AS e ON e.row_id = m.entity_row_id
         WHERE m.profile_row_id = :row AND e.scope_id = :scope AND {} ORDER BY m.entity_row_id",
        open_at("m")
    )
}

pub(crate) fn collect<T>(
    reader: &Reader<'_>,
    sql: &str,
    params: impl Params,
    read: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>> {
    let mut statement = reader.prepare_cached(sql)?;
    let mut records = Vec::new();
    for row in statement.query_map(params, read)? {
        reader.check()?;
        records.push(row?);
    }
    Ok(records)
}
