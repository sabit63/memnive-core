//! Private, statically linked ICU 78.3 text segmentation. The ICU symbols and
//! C++ namespace are suffixed to coexist with an embedding application's ICU.
use std::sync::OnceLock;
include!(concat!(env!("OUT_DIR"), "/data.rs"));
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Boundary {
    start: i32,
    end: i32,
}
unsafe extern "C" {
    fn memnive_icu_word_bounds(
        input: *const u8,
        length: i32,
        output: *mut Boundary,
        capacity: i32,
    ) -> i32;
    fn memnive_icu_graphemes(
        input: *const u8,
        length: i32,
        output: *mut Boundary,
        capacity: i32,
    ) -> i32;
    fn memnive_icu_initialize(data: *const u8) -> i32;
    fn memnive_icu_words(
        input: *const u8,
        length: i32,
        output: *mut Boundary,
        capacity: i32,
    ) -> i32;
    fn memnive_icu_sentences(
        input: *const u8,
        length: i32,
        output: *mut Boundary,
        capacity: i32,
    ) -> i32;
}
/// Returns the ICU words that contain letters, numbers, kana or ideographs,
/// skipping spaces and punctuation.
///
/// # Errors
/// Returns the ICU status code if initialization or segmentation fails.
pub fn word_segments(text: &str) -> Result<Vec<&str>, i32> {
    segments(text, memnive_icu_words)
}
/// Splits text into ICU sentences, keeping trailing whitespace.
///
/// # Errors
/// Returns the ICU status code if initialization or segmentation fails.
pub fn sentence_segments(text: &str) -> Result<Vec<&str>, i32> {
    segments(text, memnive_icu_sentences)
}
/// Splits the whole text at ICU word boundaries, keeping spaces and punctuation.
///
/// # Errors
/// Returns the ICU status code if initialization or segmentation fails.
pub fn word_boundaries(text: &str) -> Result<Vec<&str>, i32> {
    segments(text, memnive_icu_word_bounds)
}
/// Splits text into extended grapheme clusters.
///
/// # Errors
/// Returns the ICU status code if initialization or segmentation fails.
pub fn grapheme_segments(text: &str) -> Result<Vec<&str>, i32> {
    segments(text, memnive_icu_graphemes)
}
fn segments(
    text: &str,
    segment: unsafe extern "C" fn(*const u8, i32, *mut Boundary, i32) -> i32,
) -> Result<Vec<&str>, i32> {
    static INITIALIZED: OnceLock<i32> = OnceLock::new();
    // SAFETY: DATA is an aligned, immutable static, so the pointer ICU retains
    // stays valid for the process lifetime. OnceLock runs this exactly once.
    let status = *INITIALIZED.get_or_init(|| unsafe { memnive_icu_initialize(DATA.0.as_ptr()) });
    if status != 0 {
        return Err(status);
    }
    let length = i32::try_from(text.len()).map_err(|_| 1)?;
    let capacity = i32::try_from(text.chars().count())
        .map_err(|_| 1)?
        .checked_add(1)
        .ok_or(1)?;
    let mut boundaries = vec![Boundary::default(); usize::try_from(capacity).map_err(|_| 1)?];
    // SAFETY: `length` and `capacity` describe the live input and output
    // allocations, which outlive this synchronous call. C++ checks capacity
    // before every write and retains no input pointer.
    let count = unsafe { segment(text.as_ptr(), length, boundaries.as_mut_ptr(), capacity) };
    if count < 0 {
        return Err(-count);
    }
    if count > capacity {
        return Err(1);
    }
    boundaries.truncate(usize::try_from(count).map_err(|_| 1)?);
    boundaries
        .into_iter()
        .map(|boundary| {
            let start = usize::try_from(boundary.start).map_err(|_| 1)?;
            let end = usize::try_from(boundary.end).map_err(|_| 1)?;
            text.get(start..end).ok_or(1)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    type Segmenter = fn(&str) -> Result<Vec<&str>, i32>;

    const SEGMENTERS: [Segmenter; 4] = [
        word_segments,
        sentence_segments,
        word_boundaries,
        grapheme_segments,
    ];

    #[test]
    fn sentences_keep_punctuation_whitespace_and_utf8() {
        let text = "「本番は30日です。」 検証は7日です。\nA is 3.14. B is 2.";
        let sentences = sentence_segments(text).unwrap();
        assert_eq!(sentences.concat(), text);
        assert_eq!(sentences[0], "「本番は30日です。」 ");
        assert!(sentences.contains(&"A is 3.14. "));
        assert!(word_segments("本番は30日です。").unwrap().contains(&"本番"));
    }

    #[test]
    fn cached_iterators_match_first_results_across_calls_and_threads() {
        fn exercise(inputs: &[String]) {
            let expected = inputs
                .iter()
                .map(|text| {
                    let word = word_segments(text).unwrap();
                    let sentence = sentence_segments(text).unwrap();
                    let boundaries = word_boundaries(text).unwrap();
                    let graphemes = grapheme_segments(text).unwrap();
                    assert_eq!(sentence.concat(), text.as_str());
                    assert_eq!(boundaries.concat(), text.as_str());
                    assert_eq!(graphemes.concat(), text.as_str());
                    [word, sentence, boundaries, graphemes]
                        .map(|segments| segments.into_iter().map(str::to_owned).collect::<Vec<_>>())
                })
                .collect::<Vec<_>>();

            for iteration in 0..100 {
                for (input_index, text) in inputs.iter().enumerate() {
                    let rotation = (iteration + input_index) % SEGMENTERS.len();
                    for offset in 0..SEGMENTERS.len() {
                        let segmenter_index = (rotation + offset) % SEGMENTERS.len();
                        let segments = SEGMENTERS[segmenter_index](text).unwrap();
                        if matches!(segmenter_index, 1..=3) {
                            assert_eq!(segments.concat(), text.as_str());
                        }
                        assert_eq!(
                            segments
                                .iter()
                                .map(|part| (*part).to_owned())
                                .collect::<Vec<_>>(),
                            expected[input_index][segmenter_index],
                            "segmenter {segmenter_index}, input {input_index}, iteration {iteration}"
                        );
                    }
                }
            }
        }

        let inputs = vec![
            "今日は東京で会議です。".to_owned(),
            "A short English sentence. Another one!".to_owned(),
            "日本語と English を混ぜたテキスト。".to_owned(),
            String::new(),
            "長い日本語の文章を繰り返してセグメント境界の再利用を確認します。".repeat(40),
        ];
        exercise(&inputs);

        let first_thread_inputs = inputs.clone();
        let second_thread_inputs = inputs.clone();
        let first = std::thread::spawn(move || exercise(&first_thread_inputs));
        let second = std::thread::spawn(move || exercise(&second_thread_inputs));
        first.join().unwrap();
        second.join().unwrap();
    }
}
