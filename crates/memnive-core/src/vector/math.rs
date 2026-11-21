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

/// How many partial sums a similarity keeps. Each element goes to the sum of
/// its position modulo this, so the sums do not wait for one another and the
/// compiler can compute them side by side.
const LANES: usize = 8;

/// The partial sums of `a·b`, `a·a` and `b·b`.
type Sums = [[f64; LANES]; 3];

/// Adds one block of each vector to the sums. One plain loop per sum is the
/// shape the compiler turns into vector instructions. The products are
/// float64, so no finite float32 value overflows or vanishes.
#[inline(always)]
fn add_block(sums: &mut Sums, a: &[f32; LANES], b: &[f32; LANES]) {
    let a: [f64; LANES] = std::array::from_fn(|lane| f64::from(a[lane]));
    let b: [f64; LANES] = std::array::from_fn(|lane| f64::from(b[lane]));
    for lane in 0..LANES {
        sums[0][lane] += a[lane] * b[lane];
    }
    for lane in 0..LANES {
        sums[1][lane] += a[lane] * a[lane];
    }
    for lane in 0..LANES {
        sums[2][lane] += b[lane] * b[lane];
    }
}

/// The similarity (0..=1) of a query vector and a stored embedding, or
/// `None` when the lengths differ or either cannot be compared.
pub(crate) fn similarity(query: &[f32], embedding: &[u8]) -> Option<f64> {
    if embedding.len() != query.len() * 4 {
        return None;
    }
    let mut sums = Sums::default();
    let (stored, _) = embedding.as_chunks::<4>();
    let (query_blocks, query_rest) = query.as_chunks::<LANES>();
    let (stored_blocks, stored_rest) = stored.as_chunks::<LANES>();
    for (a, b) in query_blocks.iter().zip(stored_blocks) {
        let b = std::array::from_fn(|lane| f32::from_le_bytes(b[lane]));
        add_block(&mut sums, a, &b);
    }
    if !query_rest.is_empty() {
        // The last, shorter block, filled up with zeros.
        let (mut a, mut b) = ([0.0_f32; LANES], [0.0_f32; LANES]);
        a[..query_rest.len()].copy_from_slice(query_rest);
        for (value, bytes) in b.iter_mut().zip(stored_rest) {
            *value = f32::from_le_bytes(*bytes);
        }
        add_block(&mut sums, &a, &b);
    }
    let [dot, aa, bb] = sums.map(|lanes| lanes.iter().sum::<f64>());
    // A NaN or an infinity anywhere in either vector ends up in its own sum.
    if !aa.is_finite() || !bb.is_finite() || aa == 0.0 || bb == 0.0 {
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
        assert_eq!(similarity(&[1.0, 0.0], &encode(&[f32::NAN, 1.0])), None);
        assert_eq!(
            similarity(&[f32::INFINITY, 0.0], &encode(&[1.0, 1.0])),
            None
        );
    }

    #[test]
    fn very_large_and_very_small_values_stay_comparable() {
        // Their squares are outside float32 but inside float64.
        assert_eq!(similarity(&[1e20, 0.0], &encode(&[1e20, 0.0])), Some(1.0));
        assert_eq!(similarity(&[1e-30, 0.0], &encode(&[1e-30, 0.0])), Some(1.0));
        // Parallel vectors reach the highest similarity exactly.
        assert_eq!(similarity(&[0.1, 0.2], &encode(&[0.3, 0.6])), Some(1.0));
    }

    #[test]
    fn similarity_is_the_same_for_every_length() {
        // Lengths below, at and above the number of partial sums.
        for length in [1, 7, 8, 9, 17, 1_024] {
            let a = (0..length)
                .map(|i| (i as f32 * 0.37).sin() + 0.5)
                .collect::<Vec<_>>();
            let b = (0..length)
                .map(|i| (i as f32 * 0.11).cos() + 0.2)
                .collect::<Vec<_>>();
            let (mut dot, mut aa, mut bb) = (0.0_f64, 0.0_f64, 0.0_f64);
            for (a, b) in a.iter().zip(&b) {
                dot += f64::from(*a) * f64::from(*b);
                aa += f64::from(*a) * f64::from(*a);
                bb += f64::from(*b) * f64::from(*b);
            }
            let expected = (dot / (aa * bb).sqrt() + 1.0) / 2.0;
            let actual = similarity(&a, &encode(&b)).unwrap();
            assert!(
                (actual - expected).abs() < 1e-6,
                "{length}: {actual} {expected}"
            );
        }
    }
}
