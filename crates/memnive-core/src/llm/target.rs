//! The keys of units of LLM work.
//!
//! A key names one unit of work inside a Scope and a stage. The same key is
//! returned by `list_llm_work` and recorded with LLM usage. It also identifies
//! failure marks for extraction and Entity work. The first byte says what
//! the key names. Any unused bytes are filled with zeros.

use crate::ids::{GroupId, TargetKey};

/// A key that names an extraction group (`plan`, and `contents` for a
/// conversation that was read to its end).
const GROUP: u8 = 1;

/// A key that names a section (`contents` for a section marked for a
/// rebuild).
const SECTION: u8 = 2;

/// A key that names the source of Entity identity work.
const ENTITY_SOURCE: u8 = 3;

/// A key that names the source of Claim correction and withdrawal work.
const CLAIM_SOURCE: u8 = 6;

impl TargetKey {
    /// The key of an extraction group.
    #[must_use]
    pub(crate) fn of_group(group: GroupId) -> Self {
        let mut bytes = [0; 32];
        bytes[0] = GROUP;
        bytes[1..17].copy_from_slice(group.as_bytes());
        Self::from_bytes(bytes)
    }

    /// The key of the section stored at `section_row_id`.
    #[must_use]
    pub(crate) fn of_section(section_row_id: i64) -> Self {
        let mut bytes = [0; 32];
        bytes[0] = SECTION;
        bytes[1..9].copy_from_slice(&section_row_id.to_le_bytes());
        Self::from_bytes(bytes)
    }

    /// The key of the Entity whose candidates are being judged.
    #[must_use]
    pub(crate) fn of_entity_source(entity_row_id: i64) -> Self {
        Self::of_source(ENTITY_SOURCE, entity_row_id)
    }

    /// The `row_id` of the Entity this key names, if it names an Entity source.
    #[must_use]
    pub(crate) fn entity_source(&self) -> Option<i64> {
        self.source(ENTITY_SOURCE)
    }

    /// The key of the Claim whose candidates are being judged.
    #[must_use]
    pub(crate) fn of_claim_source(claim_row_id: i64) -> Self {
        Self::of_source(CLAIM_SOURCE, claim_row_id)
    }

    /// The `row_id` of the Claim this key names, if it names a Claim source.
    #[must_use]
    pub(crate) fn claim_source(&self) -> Option<i64> {
        self.source(CLAIM_SOURCE)
    }

    fn of_source(tag: u8, row_id: i64) -> Self {
        let mut bytes = [0; 32];
        bytes[0] = tag;
        bytes[1..9].copy_from_slice(&row_id.to_le_bytes());
        Self::from_bytes(bytes)
    }

    fn source(&self, expected_tag: u8) -> Option<i64> {
        let (tag, rest) = self.as_bytes().split_first()?;
        let (row_id, padding) = rest.split_first_chunk::<8>()?;
        let row_id = i64::from_le_bytes(*row_id);
        (*tag == expected_tag && row_id > 0 && padding.iter().all(|&byte| byte == 0))
            .then_some(row_id)
    }

    /// The extraction group this key names, if it names one.
    #[must_use]
    pub(crate) fn group(&self) -> Option<GroupId> {
        let (tag, rest) = self.as_bytes().split_first()?;
        let (id, padding) = rest.split_first_chunk::<16>()?;
        (*tag == GROUP && padding.iter().all(|byte| *byte == 0)).then(|| GroupId::from_bytes(*id))
    }

    /// The `row_id` of the section this key names, if it names one.
    #[must_use]
    pub(crate) fn section(&self) -> Option<i64> {
        let (tag, rest) = self.as_bytes().split_first()?;
        let (row_id, padding) = rest.split_first_chunk::<8>()?;
        (*tag == SECTION && padding.iter().all(|byte| *byte == 0))
            .then(|| i64::from_le_bytes(*row_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_name_one_kind_of_unit() {
        let group = GroupId::from_bytes([9; 16]);
        let key = TargetKey::of_group(group);
        assert_eq!(key.group(), Some(group));
        assert_eq!(key.section(), None);

        let key = TargetKey::of_section(42);
        assert_eq!(key.section(), Some(42));
        assert_eq!(key.group(), None);

        assert_eq!(
            TargetKey::from_bytes([1; 32]).group(),
            None,
            "padding must be zero"
        );
        let source = TargetKey::of_claim_source(42);
        assert_eq!(source.claim_source(), Some(42));
        assert_eq!(source.section(), None);
        assert_eq!(key.claim_source(), None);

        let entity = TargetKey::of_entity_source(42);
        assert_eq!(entity.as_bytes()[0], 3);
        assert_eq!(&entity.as_bytes()[1..9], &42_i64.to_le_bytes());
        assert_eq!(entity.entity_source(), Some(42));
        assert_eq!(entity.claim_source(), None);
        assert_eq!(source.entity_source(), None);

        let mut padded = *entity.as_bytes();
        padded[9] = 7;
        assert_eq!(TargetKey::from_bytes(padded).entity_source(), None);
        assert_ne!(TargetKey::of_section(1), TargetKey::of_section(257));
    }
}
