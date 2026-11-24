//! Backend selection for the ICU replacement investigation.
//! See `docs/proposals/remove-memnive-icu.md`.

#[cfg(any(feature = "text-icu4x", feature = "text-unicode"))]
mod casefold;
#[cfg(feature = "text-icu4x")]
mod icu4x;
#[cfg(all(
    test,
    feature = "text-icu4c",
    feature = "text-icu4x",
    feature = "text-unicode"
))]
mod probe;
#[cfg(feature = "text-unicode")]
mod uax29;

#[derive(Clone, Copy, Debug)]
#[cfg_attr(
    all(
        any(
            feature = "text-icu4x",
            all(feature = "text-icu4c", feature = "text-unicode")
        ),
        not(all(
            test,
            feature = "text-icu4c",
            feature = "text-icu4x",
            feature = "text-unicode"
        ))
    ),
    expect(
        dead_code,
        reason = "only the probes select alternatives to the default"
    )
)]
enum Backend {
    #[cfg(feature = "text-icu4c")]
    Icu4c,
    #[cfg(feature = "text-icu4x")]
    Icu4x,
    #[cfg(feature = "text-icu4x")]
    Icu4xDictionary,
    /// The `Icu4x` boundaries with the word test of `Uax29` in place of
    /// ICU4X's word type.
    #[cfg(feature = "text-icu4x")]
    Icu4xAlphanumeric,
    #[cfg(feature = "text-unicode")]
    Uax29,
}

#[cfg(feature = "text-icu4c")]
const DEFAULT_BACKEND: Backend = Backend::Icu4c;
#[cfg(all(not(feature = "text-icu4c"), feature = "text-icu4x"))]
const DEFAULT_BACKEND: Backend = Backend::Icu4x;
#[cfg(all(
    not(any(feature = "text-icu4c", feature = "text-icu4x")),
    feature = "text-unicode"
))]
const DEFAULT_BACKEND: Backend = Backend::Uax29;
#[cfg(not(any(
    feature = "text-icu4c",
    feature = "text-icu4x",
    feature = "text-unicode"
)))]
const DEFAULT_BACKEND: Backend = compile_error!("enable text-icu4c, text-icu4x, or text-unicode");

#[cfg(not(test))]
const fn backend() -> Backend {
    DEFAULT_BACKEND
}

#[cfg(test)]
fn backend() -> Backend {
    BACKEND_OVERRIDE.get().unwrap_or(DEFAULT_BACKEND)
}

#[cfg(test)]
thread_local! {
    static BACKEND_OVERRIDE: std::cell::Cell<Option<Backend>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
#[cfg_attr(
    not(all(
        feature = "text-icu4c",
        feature = "text-icu4x",
        feature = "text-unicode"
    )),
    expect(dead_code, reason = "the probes require all three features")
)]
fn with_backend<T>(backend: Backend, run: impl FnOnce() -> T) -> T {
    struct RestoreBackend(Option<Backend>);

    impl Drop for RestoreBackend {
        fn drop(&mut self) {
            BACKEND_OVERRIDE.set(self.0);
        }
    }

    let _restore = RestoreBackend(BACKEND_OVERRIDE.replace(Some(backend)));
    run()
}

/// Returns word-like segments, leaving out spaces and punctuation.
pub(crate) fn word_segments(text: &str) -> Result<Vec<&str>, i32> {
    match backend() {
        #[cfg(feature = "text-icu4c")]
        Backend::Icu4c => memnive_icu::word_segments(text),
        #[cfg(feature = "text-icu4x")]
        Backend::Icu4x => Ok(icu4x::word_segments(text, icu4x::auto())),
        #[cfg(feature = "text-icu4x")]
        Backend::Icu4xDictionary => Ok(icu4x::word_segments(text, icu4x::dictionary())),
        #[cfg(feature = "text-icu4x")]
        Backend::Icu4xAlphanumeric => Ok(icu4x::alphanumeric_segments(text, icu4x::auto())),
        #[cfg(feature = "text-unicode")]
        Backend::Uax29 => Ok(uax29::word_segments(text)),
    }
}

/// Splits at word boundaries, retaining the entire text.
pub(crate) fn word_boundaries(text: &str) -> Result<Vec<&str>, i32> {
    match backend() {
        #[cfg(feature = "text-icu4c")]
        Backend::Icu4c => memnive_icu::word_boundaries(text),
        #[cfg(feature = "text-icu4x")]
        Backend::Icu4x | Backend::Icu4xAlphanumeric => {
            Ok(icu4x::word_boundaries(text, icu4x::auto()))
        }
        #[cfg(feature = "text-icu4x")]
        Backend::Icu4xDictionary => Ok(icu4x::word_boundaries(text, icu4x::dictionary())),
        #[cfg(feature = "text-unicode")]
        Backend::Uax29 => Ok(uax29::word_boundaries(text)),
    }
}

/// Splits at sentence boundaries, retaining the entire text.
pub(crate) fn sentence_segments(text: &str) -> Result<Vec<&str>, i32> {
    match backend() {
        #[cfg(feature = "text-icu4c")]
        Backend::Icu4c => memnive_icu::sentence_segments(text),
        #[cfg(feature = "text-icu4x")]
        Backend::Icu4x | Backend::Icu4xDictionary | Backend::Icu4xAlphanumeric => {
            Ok(icu4x::sentence_segments(text))
        }
        #[cfg(feature = "text-unicode")]
        Backend::Uax29 => Ok(uax29::sentence_segments(text)),
    }
}

/// Splits into extended grapheme clusters, retaining the entire text.
pub(crate) fn grapheme_segments(text: &str) -> Result<Vec<&str>, i32> {
    match backend() {
        #[cfg(feature = "text-icu4c")]
        Backend::Icu4c => memnive_icu::grapheme_segments(text),
        #[cfg(feature = "text-icu4x")]
        Backend::Icu4x | Backend::Icu4xDictionary | Backend::Icu4xAlphanumeric => {
            Ok(icu4x::grapheme_segments(text))
        }
        #[cfg(feature = "text-unicode")]
        Backend::Uax29 => Ok(uax29::grapheme_segments(text)),
    }
}

/// Returns the backend's compatibility-normalized, case-folded form.
pub(crate) fn nfkc_casefold(text: &str) -> Result<String, i32> {
    match backend() {
        #[cfg(feature = "text-icu4c")]
        Backend::Icu4c => memnive_icu::nfkc_casefold(text),
        #[cfg(feature = "text-icu4x")]
        Backend::Icu4x | Backend::Icu4xDictionary | Backend::Icu4xAlphanumeric => {
            Ok(casefold::nfkc_casefold(text))
        }
        #[cfg(feature = "text-unicode")]
        Backend::Uax29 => Ok(casefold::nfkc_casefold(text)),
    }
}
