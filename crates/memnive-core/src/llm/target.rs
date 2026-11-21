//! The keys of units of LLM work.
//!
//! A key names one unit of work inside a Scope and a stage. The same key is
//! returned by `list_llm_work`, stored with a failure mark and recorded with
//! LLM usage, so every module must build it the same way. The first byte
//! says what the key names; the rest is filled with zeros.

use crate::ids::{GroupId, TargetKey};

/// A key that names an extraction group (`plan`, and `contents` for a
/// conversation that was read to its end).
const GROUP: u8 = 1;

/// A key that names a section (`contents` for a section marked for a
/// rebuild).
const SECTION: u8 = 2;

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
        assert_ne!(TargetKey::of_section(1), TargetKey::of_section(257));
    }
}
