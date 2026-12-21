//! Text rules: word extraction, lexical matching,
//! excerpts and lossless splitting, plus the FTS5 index helpers built on them.

pub(crate) mod index;
pub(crate) mod lexical;
pub(crate) mod split;
mod unicode;
pub(crate) mod words;

pub use lexical::Excerpt;
pub use split::first_piece;

use crate::error::{Invalid, InvalidReason};

/// The number of Unicode scalars in `text`, the unit of every length limit.
pub(crate) fn scalar_len(text: &str) -> usize {
    text.chars().count()
}

/// Checks a text field: not empty, no NUL character (U+0000) and at most
/// `max_scalars` Unicode scalars.
///
/// SQLite's `length()` stops at a NUL character, so refusing it keeps this
/// count and the `CHECK` of the column in agreement.
///
/// # Errors
/// Returns which rule the value breaks, with the name of the field.
pub(crate) fn validate_text(
    field: &'static str,
    value: &str,
    max_scalars: usize,
) -> Result<(), Invalid> {
    let reason = if value.is_empty() {
        InvalidReason::Empty
    } else if value.contains('\0') {
        InvalidReason::ContainsNul
    } else if scalar_len(value) > max_scalars {
        InvalidReason::TooLong
    } else {
        return Ok(());
    };
    Err(Invalid::new(field, reason))
}

/// The byte range of the scalar range `start..end` in `text`, or `None` when
/// the range does not fit.
pub(crate) fn scalar_range(text: &str, start: usize, end: usize) -> Option<(usize, usize)> {
    if start > end {
        return None;
    }
    let mut offsets = text
        .char_indices()
        .map(|(byte, _)| byte)
        .chain([text.len()]);
    let from = offsets.nth(start)?;
    let to = if end == start {
        from
    } else {
        offsets.nth(end - start - 1)?
    };
    Some((from, to))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalar_ranges_map_to_byte_ranges() {
        let text = "a😀界b";
        assert_eq!(scalar_len(text), 4);
        assert_eq!(scalar_range(text, 1, 3), Some((1, 8)));
        assert_eq!(scalar_range(text, 0, 4), Some((0, 9)));
        assert_eq!(scalar_range(text, 4, 4), Some((9, 9)));
        assert_eq!(scalar_range(text, 2, 5), None);
        assert_eq!(scalar_range(text, 3, 2), None);
    }
}
