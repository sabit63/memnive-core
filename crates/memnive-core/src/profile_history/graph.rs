use std::collections::BTreeMap;

use rusqlite::named_params;

use super::{
    HistoryRead, JudgmentHistory, OtherEntity, PageClaim, RecordPeriod, TopicHistory, period,
};
use crate::knowledge::visibility::{open_at, published_at};
use crate::{ClaimDecision, Error, Result, TopicCategory};

impl HistoryRead<'_, '_> {
    /// Membership in the center is tested across the whole profile, independently of pagination.
    pub(super) fn others(&self, claim: i64) -> Result<Vec<OtherEntity>> {
        let sql = format!(
            "SELECT e.entity_id,e.name,p.row_id,n.name FROM entity_claim ec
            CROSS JOIN entity e ON e.row_id=ec.entity_row_id
            LEFT JOIN entity_profile_member m ON m.entity_row_id=e.row_id AND {}
            LEFT JOIN entity_profile p ON p.row_id=m.profile_row_id AND p.scope_id=:scope
            LEFT JOIN entity_profile_name n ON n.profile_row_id=p.row_id AND {}
            WHERE ec.claim_row_id=:claim AND e.scope_id=:scope AND {}
            AND p.row_id IS NOT :profile ORDER BY ec.entity_row_id",
            open_at("m"),
            open_at("n"),
            published_at("e")
        );
        let mut stmt = self.reader.prepare_cached(&sql)?;
        let mut rows = stmt.query(named_params! {":known_at":self.known_at, ":scope":self.scope, ":claim":claim, ":profile":self.profile})?;
        let mut others = Vec::new();
        while let Some(r) = rows.next()? {
            self.reader.check()?;
            r.get::<_, Option<i64>>(2)?
                .ok_or(Error::Corrupt("published Entity membership"))?;
            others.push(OtherEntity {
                id: r.get(0)?,
                name: r.get(1)?,
                profile_name: r.get(3)?,
            });
        }
        Ok(others)
    }

    pub(super) fn relations(
        &self,
        claims: &BTreeMap<i64, PageClaim>,
    ) -> Result<(Vec<TopicHistory>, Vec<JudgmentHistory>)> {
        let keys = serde_json::to_string(&claims.keys().collect::<Vec<_>>())
            .map_err(|_| Error::Corrupt("failed to encode page Claims"))?;
        Ok((self.topics(claims, &keys)?, self.judgments(claims, &keys)?))
    }

    fn topics(&self, claims: &BTreeMap<i64, PageClaim>, keys: &str) -> Result<Vec<TopicHistory>> {
        let sql = format!(
            "SELECT t.row_id,t.topic_id,t.title,t.category,t.known_from,m.claim_row_id
            FROM json_each(:keys) k CROSS JOIN topic_member m ON m.claim_row_id=k.value
            CROSS JOIN topic t ON t.row_id=m.topic_row_id WHERE t.scope_id=:scope AND {}
            ORDER BY t.row_id,m.claim_row_id",
            published_at("t")
        );
        let mut stmt = self.reader.prepare_cached(&sql)?;
        let mut rows =
            stmt.query(named_params! {":keys":keys,":scope":self.scope,":known_at":self.known_at})?;
        let mut topics = BTreeMap::new();
        while let Some(r) = rows.next()? {
            self.reader.check()?;
            let known_from = r.get(4)?;
            let claim = &claims[&r.get::<_, i64>(5)?];
            let mut present = claim
                .present
                .iter()
                .filter_map(|span| span.since(known_from))
                .peekable();
            if present.peek().is_none() {
                continue;
            }
            let topic = match topics.entry(r.get::<_, i64>(0)?) {
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::btree_map::Entry::Vacant(entry) => entry.insert(TopicHistory {
                    id: r.get(1)?,
                    title: r.get(2)?,
                    category: TopicCategory::from_stored(&r.get::<_, String>(3)?)
                        .ok_or(Error::Corrupt("unknown Topic category"))?,
                    known_from,
                    claims: Vec::new(),
                    present: Vec::new(),
                }),
            };
            topic.claims.push(claim.id);
            topic.present.extend(present);
        }
        for topic in topics.values_mut() {
            period::merge(&mut topic.present);
        }
        Ok(topics.into_values().collect())
    }

    fn judgments(
        &self,
        claims: &BTreeMap<i64, PageClaim>,
        keys: &str,
    ) -> Result<Vec<JudgmentHistory>> {
        // UNION identifies a stored judgment once even if both endpoints occur on the page.
        let sql = format!(
            "WITH touched AS (
            SELECT j.row_id FROM json_each(:keys) k CROSS JOIN claim_judgment j ON j.source_claim_row_id=k.value
            UNION SELECT j.row_id FROM json_each(:keys) k CROSS JOIN claim_judgment j ON j.candidate_claim_row_id=k.value)
            SELECT s.row_id,c.row_id,s.claim_id,c.claim_id,j.decision,j.known_from,j.known_to FROM touched
            CROSS JOIN claim_judgment j ON j.row_id=touched.row_id
            JOIN claim s ON s.row_id=j.source_claim_row_id JOIN claim c ON c.row_id=j.candidate_claim_row_id
            WHERE j.decision IN ('corrects','withdraws') AND s.scope_id=:scope AND c.scope_id=:scope AND {} AND {} AND {}
            ORDER BY s.row_id,c.row_id,j.decision,j.known_from",
            published_at("j"), published_at("s"), published_at("c"),
        );
        let mut stmt = self.reader.prepare_cached(&sql)?;
        let mut rows =
            stmt.query(named_params! {":keys":keys,":scope":self.scope,":known_at":self.known_at})?;
        let mut judgments = Vec::new();
        let mut previous = None;
        while let Some(r) = rows.next()? {
            self.reader.check()?;
            let Some(span) = RecordPeriod::at(r.get(5)?, r.get(6)?, self.known_at) else {
                continue;
            };
            let source = r.get::<_, i64>(0)?;
            let candidate = r.get::<_, i64>(1)?;
            let decision = ClaimDecision::from_stored(&r.get::<_, String>(4)?)
                .ok_or(Error::Corrupt("unknown Claim decision"))?;
            let key = (source, candidate, decision);
            let mut periods = [source, candidate]
                .into_iter()
                .filter_map(|id| claims.get(&id))
                .flat_map(|c| &c.present)
                .filter_map(|p| p.overlap(span))
                .peekable();
            if periods.peek().is_none() {
                continue;
            }
            if previous != Some(key) {
                judgments.push(JudgmentHistory {
                    source: r.get(2)?,
                    candidate: r.get(3)?,
                    decision,
                    present: Vec::new(),
                });
                previous = Some(key);
            }
            if let Some(j) = judgments.last_mut() {
                j.present.extend(periods);
            }
        }
        for judgment in &mut judgments {
            period::merge(&mut judgment.present);
        }
        Ok(judgments)
    }
}
