//! Low-level prompt and validation fixtures. Public request lifecycle tests use leases.
use super::super::*;
use crate::error::{Invalid, InvalidReason};
use crate::types::LIMIT_RANGE;
use rusqlite::OptionalExtension;
impl crate::testing::TestDb {
    pub(crate) fn list_llm_work(
        &self,
        query: LlmWorkQuery,
        scope_ids: &[ScopeId],
        limit: u32,
        cancel: &Cancel,
    ) -> Result<LlmWorkList> {
        if !LIMIT_RANGE.contains(&limit) {
            return Err(Invalid::new("limit", InvalidReason::OutOfRange).into());
        }
        let mut scopes = scope_ids.to_vec();
        scopes.sort_unstable_by_key(|scope| *scope.as_bytes());
        scopes.dedup();
        self.read(cancel, |reader| {
            list_work(reader, query, &scopes, limit, ContentsWorkKind::All)
        })
    }

    pub(crate) fn prepare_llm_input(
        &self,
        request: &LlmInputRequest,
        cancel: &Cancel,
    ) -> Result<Option<PreparedLlmInput>> {
        self.write(cancel, |w| prepare_work(w, request))
    }

    pub(crate) fn save_llm_response(
        &self,
        ticket: &Ticket,
        response: &str,
        generator: GeneratorId,
        cancel: &Cancel,
    ) -> Result<SaveLlmOutcome> {
        self.write(cancel, |writer| {
            CheckedWork::load(writer, ticket)?.save(writer, ticket, response, generator)
        })
    }

    pub(crate) fn mark_llm_failed(&self, ticket: &Ticket, cancel: &Cancel) -> Result<bool> {
        self.write(cancel, |writer| {
            let work = CheckedWork::load(writer, ticket)?;
            let Some(target) = work.failure_target(writer, ticket)? else {
                return Ok(false);
            };
            target.mark(writer)?;
            Ok(true)
        })
    }
}
pub(super) fn prepare_work(
    w: &Writer,
    request: &LlmInputRequest,
) -> Result<Option<PreparedLlmInput>> {
    let reader = &w.reader();
    require_scope(reader, request.scope_id)?;
    if let LlmWorkQuery::Entity(target) = request.query {
        vector::target_registered(reader, &target)?;
        if !vector::judgment_vectors_ready(reader, target.id, request.scope_id)? {
            return Ok(None);
        }
    }
    let mut ticket = Ticket {
        chunk: None,
        stage: request.query.stage(),
        scope_id: request.scope_id,
        target_key: request.target_key,
        input_limit_bytes: request.input_limit_bytes,
        input_fingerprint: [0; 32],
        entity_comparison: None,
    };
    if let Some(group) = ticket.target_key.group() {
        let exists = match ticket.stage {
            Stage::Plan => w.prepare_cached(
                "SELECT 1 FROM memory_input m
                 LEFT JOIN extraction_draft d
                   ON d.scope_id=m.scope_id AND d.group_id=coalesce(m.conversation_id,m.input_id)
                 WHERE m.scope_id=? AND coalesce(m.conversation_id,m.input_id)=?
                   AND coalesce(d.phase,'plan')='plan'
                   AND NOT EXISTS(SELECT 1 FROM extraction_done WHERE input_row_id=m.row_id)",
            )?.exists(params![ticket.scope_id,group])?,
            Stage::Contents => w.prepare_cached(
                "SELECT 1 FROM extraction_draft WHERE scope_id=? AND group_id=? AND phase='contents'",
            )?.exists(params![ticket.scope_id,group])?,
            Stage::Entity => false,
        };
        if !exists || chunks::ensure(w, &ticket, group)? != chunks::Split::Ready {
            return Ok(None);
        }
        ticket.chunk = w
            .query_row(
                "SELECT chunk_row_id FROM extraction_chunk
             WHERE scope_id=? AND group_id=? AND stage=? AND status='pending'
             ORDER BY chunk_index LIMIT 1",
                params![ticket.scope_id, group, ticket.stage.as_str()],
                |row| row.get(0),
            )
            .optional()?;
    }
    let db = ReadView::Writer(w);
    if ticket.stage == Stage::Entity {
        return entity::prepare(&db, ticket);
    }
    let Some(rebuilt) = rebuild(&db, &ticket)? else {
        return Ok(None);
    };
    ticket.input_fingerprint = rebuilt.fingerprint;
    Ok(Some(PreparedLlmInput::new(
        ticket,
        rebuilt.input.map(|built| built.markdown),
    )))
}
