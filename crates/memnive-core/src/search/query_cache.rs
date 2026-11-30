//! In-memory query Vectors, ordered from least to most recently used.

use crate::{TargetId, VectorTarget};
use std::mem;

const MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Default)]
pub(crate) struct QueryVectorCache {
    entries: Vec<Entry>,
    bytes: usize,
    clears: u64,
}

pub(super) struct Entry {
    target: VectorTarget,
    query: Box<str>,
    vector: Box<[f32]>,
}

impl Entry {
    fn bytes(query: &str, vector: &[f32]) -> usize {
        size_of_val(vector)
            .saturating_add(query.len())
            .saturating_add(size_of::<Self>())
    }
}

impl QueryVectorCache {
    pub(super) fn clears(&self) -> u64 {
        self.clears
    }

    fn position(&self, target: VectorTarget, query: &str) -> Option<usize> {
        self.entries
            .iter()
            .position(|entry| entry.target == target && entry.query.as_ref() == query)
    }

    pub(super) fn get(&mut self, target: VectorTarget, query: &str) -> Option<Vec<f32>> {
        let index = self.position(target, query)?;
        let entry = self.entries.remove(index);
        let vector = entry.vector.to_vec();
        self.entries.push(entry);
        Some(vector)
    }

    pub(super) fn insert(
        &mut self,
        clears_seen: u64,
        target: VectorTarget,
        query: &str,
        vector: &[f32],
    ) {
        if clears_seen != self.clears {
            return;
        }
        let bytes = Entry::bytes(query, vector);
        if bytes > MAX_BYTES {
            return;
        }
        if let Some(index) = self.position(target, query) {
            let old = self.entries.remove(index);
            self.bytes -= Entry::bytes(&old.query, &old.vector);
        }
        let mut evicted = 0;
        while self.bytes > MAX_BYTES - bytes {
            let old = &self.entries[evicted];
            self.bytes -= Entry::bytes(&old.query, &old.vector);
            evicted += 1;
        }
        self.entries.drain(..evicted);
        self.entries.push(Entry {
            target,
            query: query.into(),
            vector: vector.into(),
        });
        self.bytes += bytes;
    }

    pub(crate) fn remove_target(&mut self, target_id: TargetId) {
        self.entries.retain(|entry| {
            if entry.target.id == target_id {
                self.bytes -= Entry::bytes(&entry.query, &entry.vector);
                return false;
            }
            true
        });
        self.clears = self.clears.wrapping_add(1);
    }

    pub(super) fn clear(&mut self) -> Vec<Entry> {
        self.bytes = 0;
        self.clears = self.clears.wrapping_add(1);
        mem::take(&mut self.entries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> VectorTarget {
        VectorTarget {
            id: TargetId::from_bytes([1; 32]),
            dimensions: 2,
            max_chars: 128,
        }
    }

    #[test]
    fn cache_evicts_least_recently_used_queries() {
        let mut cache = QueryVectorCache::default();
        let target = target();
        let quarter = vec![1.0; (MAX_BYTES / 4 - size_of::<Entry>() - 4) / 4];
        for query in ["aaaa", "bbbb", "cccc", "dddd"] {
            cache.insert(0, target, query, &quarter);
        }
        assert_eq!(
            cache.get(target, "aaaa").as_deref(),
            Some(quarter.as_slice())
        );
        let half = vec![2.0; (MAX_BYTES / 2 - size_of::<Entry>() - 4) / 4];
        cache.insert(0, target, "eeee", &half);
        assert!(cache.get(target, "bbbb").is_none());
        assert!(cache.get(target, "cccc").is_none());
        for query in ["aaaa", "dddd"] {
            assert_eq!(
                cache.get(target, query).as_deref(),
                Some(quarter.as_slice())
            );
        }
        assert_eq!(cache.get(target, "eeee").as_deref(), Some(half.as_slice()));
    }

    #[test]
    fn removed_and_cleared_entries_free_their_bytes() {
        let mut cache = QueryVectorCache::default();
        let target = target();
        let other = VectorTarget {
            id: TargetId::from_bytes([2; 32]),
            ..target
        };
        let quarter = vec![1.0; (MAX_BYTES / 4 - size_of::<Entry>() - 4) / 4];

        for (target, query) in [
            (target, "aaaa"),
            (other, "bbbb"),
            (target, "cccc"),
            (other, "dddd"),
        ] {
            cache.insert(0, target, query, &quarter);
        }
        cache.remove_target(target.id);
        assert_eq!(cache.clears(), 1);

        let clears_seen = cache.clears();
        for query in ["eeee", "ffff"] {
            cache.insert(clears_seen, other, query, &quarter);
        }
        for query in ["bbbb", "dddd", "eeee", "ffff"] {
            assert!(cache.get(other, query).as_deref() == Some(quarter.as_slice()));
        }
        for query in ["aaaa", "cccc"] {
            assert!(cache.get(target, query).is_none());
        }

        assert_eq!(cache.clear().len(), 4);
        assert_eq!(cache.entries.capacity(), 0);
        for query in ["gggg", "hhhh", "iiii", "jjjj"] {
            cache.insert(cache.clears(), other, query, &quarter);
        }
        for query in ["gggg", "hhhh", "iiii", "jjjj"] {
            assert!(cache.get(other, query).as_deref() == Some(quarter.as_slice()));
        }
    }

    #[test]
    fn cache_accepts_exact_byte_limit_and_preserves_entries_on_overflow() {
        assert_eq!(MAX_BYTES, 4 * 1024 * 1024);
        let mut cache = QueryVectorCache::default();
        let target = target();
        let vector = vec![1.0; (MAX_BYTES - size_of::<Entry>() - 4) / 4];
        cache.insert(0, target, "éé", &vector);
        assert_eq!(cache.bytes, MAX_BYTES);
        cache.insert(0, target, "ééx", &vector);
        assert!(cache.get(target, "ééx").is_none());
        // Even a rejected replacement must leave the original entry available.
        cache.insert(0, target, "éé", &vec![2.0; MAX_BYTES / 4 + 1]);
        assert_eq!(cache.get(target, "éé").as_deref(), Some(vector.as_slice()));
        cache.insert(0, target, "éé", &[3.0]);
        assert_eq!(cache.get(target, "éé"), Some(vec![3.0]));
        assert_eq!(cache.bytes, size_of::<Entry>() + 8);
    }
}
