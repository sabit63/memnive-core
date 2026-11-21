//! Vector storage format and similarity.
//!
//! A vector is stored as little-endian float32 values. Similarity is always
//! cosine, mapped to 0..=1 by `(cos + 1) / 2`.

/// Whether a vector can be compared: every value finite and a nonzero norm.
pub(crate) fn is_comparable(vector: &[f32]) -> bool {
    !vector.is_empty()
        && vector.iter().all(|value| value.is_finite())
        && vector.iter().any(|value| *value != 0.0)
}

/// The bytes stored in an `embedding` column.
pub(crate) fn encode(vector: &[f32]) -> Vec<u8> {
    vector
        .iter()
        .flat_map(|value| value.to_le_bytes())
        .collect()
}

/// The similarity (0..=1) of a query vector and a stored embedding, or
/// `None` when the lengths differ or either cannot be compared.
pub(crate) fn similarity(query: &[f32], embedding: &[u8]) -> Option<f64> {
    if embedding.len() != query.len() * 4 {
        return None;
    }
    let (mut dot, mut aa, mut bb) = (0.0, 0.0, 0.0);
    for (a, b) in query.iter().zip(embedding.as_chunks::<4>().0) {
        let a = f64::from(*a);
        let b = f64::from(f32::from_le_bytes(*b));
        if !a.is_finite() || !b.is_finite() {
            return None;
        }
        dot += a * b;
        aa += a * a;
        bb += b * b;
    }
    if aa == 0.0 || bb == 0.0 {
        return None;
    }
    Some(((dot / (aa * bb).sqrt()).clamp(-1.0, 1.0) + 1.0) / 2.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn similarity_maps_cosine_to_the_unit_interval() {
        let query = [1.0_f32, 0.0];
        assert_eq!(similarity(&query, &encode(&[2.0, 0.0])), Some(1.0));
        assert_eq!(similarity(&query, &encode(&[0.0, 3.0])), Some(0.5));
        assert_eq!(similarity(&query, &encode(&[-1.0, 0.0])), Some(0.0));
    }

    #[test]
    fn vectors_that_cannot_be_compared_are_rejected() {
        assert!(is_comparable(&[0.0, 0.5]));
        assert!(!is_comparable(&[0.0, 0.0]));
        assert!(!is_comparable(&[f32::NAN, 1.0]));
        assert!(!is_comparable(&[f32::INFINITY]));
        assert!(!is_comparable(&[]));
        assert_eq!(similarity(&[1.0, 0.0], &encode(&[1.0])), None);
        assert_eq!(similarity(&[1.0, 0.0], &encode(&[0.0, 0.0])), None);
    }
}
