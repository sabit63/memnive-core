//! Calls an OpenAI-compatible embeddings endpoint over HTTP.

use std::ops::RangeInclusive;

use serde::Deserialize;
use serde_json::json;
use url::Url;

use super::transport::{self, Auth, Post};
use super::{ApiError, ApiErrorKind, Embedder, HttpEndpoint, unless_cancelled};
use crate::hash::FieldHasher;
use crate::vector::math;
use crate::{Cancel, Error, Invalid, InvalidReason, TargetId, VectorTarget};

const EMBEDDINGS_PATH: &str = "/v1/embeddings";
const DIMENSIONS: RangeInclusive<u32> = 1..=8192;

#[derive(Clone, Copy)]
enum Validation {
    Comparable,
    ForStorage,
}

const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Sends texts to an OpenAI-compatible embeddings endpoint in batches of up to 64.
///
/// HTTP calls block the calling thread. On Tokio, call from
/// `tokio::task::spawn_blocking`.
///
/// # Panics
/// HTTP calls panic when made directly from a Tokio runtime thread.
#[derive(Clone, Debug)]
pub struct HttpEmbedder {
    endpoint: HttpEndpoint,
    url: Url,
    target: VectorTarget,
}

impl HttpEmbedder {
    /// Builds an embedder and derives its Vector target from the endpoint and chunk settings.
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] if `dimensions` is outside 1–8192 or `max_chars` is zero.
    pub fn new(endpoint: HttpEndpoint, dimensions: u32, max_chars: u32) -> crate::Result<Self> {
        if !DIMENSIONS.contains(&dimensions) {
            return Err(Error::Invalid(Invalid::new(
                "dimensions",
                InvalidReason::OutOfRange,
            )));
        }
        if max_chars == 0 {
            return Err(Error::Invalid(Invalid::new(
                "max_chars",
                InvalidReason::OutOfRange,
            )));
        }
        let url = embeddings_url(endpoint.parsed_url());
        let id = FieldHasher::new("http-embedding-target")
            .text("http_embedding")
            .text(url.as_str())
            .text(endpoint.model())
            .int(i64::from(dimensions))
            .int(i64::from(max_chars))
            .finish();
        let target = VectorTarget {
            id: TargetId::from_bytes(id),
            dimensions,
            max_chars,
        };
        Ok(Self {
            endpoint,
            url,
            target,
        })
    }

    /// Embeds `memnive` and reports the number of dimensions the endpoint returned.
    ///
    /// # Errors
    /// Returns an [`ApiError`] if the request fails or the response does not contain
    /// a single valid Vector of 1–8192 dimensions.
    pub fn probe(endpoint: &HttpEndpoint, cancel: &Cancel) -> Result<u32, ApiError> {
        let url = embeddings_url(endpoint.parsed_url());
        let vectors = request_embeddings(
            endpoint,
            &url,
            &[super::PROBE_TEXT],
            DIMENSIONS,
            Validation::Comparable,
            cancel,
        );
        unless_cancelled(cancel, vectors).and_then(|vectors| {
            let vector = vectors.first().ok_or(ApiErrorKind::InvalidResponse)?;
            // The response validation bounds the length to DIMENSIONS.
            Ok(vector.len() as u32)
        })
    }

    fn embed_batches(
        &self,
        texts: &[&str],
        cancel: &Cancel,
        validation: Validation,
    ) -> Result<Vec<Vec<f32>>, ApiError> {
        let dimensions = self.target.dimensions;
        let embedded = texts
            .chunks(crate::vector::MAX_TEXTS_PER_CALL as usize)
            .try_fold(Vec::with_capacity(texts.len()), |mut vectors, batch| {
                vectors.extend(request_embeddings(
                    &self.endpoint,
                    &self.url,
                    batch,
                    dimensions..=dimensions,
                    validation,
                    cancel,
                )?);
                Ok(vectors)
            });
        unless_cancelled(cancel, embedded)
    }
}

impl Embedder for HttpEmbedder {
    fn target(&self) -> VectorTarget {
        self.target
    }

    fn embed(&self, texts: &[&str], cancel: &Cancel) -> Result<Vec<Vec<f32>>, ApiError> {
        self.embed_batches(texts, cancel, Validation::Comparable)
    }

    fn embed_for_storage(
        &self,
        texts: &[&str],
        cancel: &Cancel,
    ) -> Result<Vec<Vec<f32>>, ApiError> {
        self.embed_batches(texts, cancel, Validation::ForStorage)
    }
}

fn embeddings_url(endpoint: &Url) -> Url {
    super::endpoint::api_url(endpoint, EMBEDDINGS_PATH)
}

fn request_embeddings(
    endpoint: &HttpEndpoint,
    url: &Url,
    texts: &[&str],
    dimensions: RangeInclusive<u32>,
    validation: Validation,
    cancel: &Cancel,
) -> Result<Vec<Vec<f32>>, ApiError> {
    let body = json!({
        "model": endpoint.model(),
        "input": texts,
        "encoding_format": "float",
    });
    let bytes = transport::post_json(
        Post {
            url,
            body: body.to_string(),
            auth: Auth::bearer(endpoint.api_key()),
            headers: &[],
            timeout: endpoint.timeout(),
            limit: MAX_RESPONSE_BYTES,
        },
        cancel,
    )?;
    Ok(parse_embeddings(
        &bytes,
        texts.len(),
        dimensions,
        validation,
    )?)
}

fn parse_embeddings(
    bytes: &[u8],
    count: usize,
    dimensions: RangeInclusive<u32>,
    validation: Validation,
) -> Result<Vec<Vec<f32>>, ApiErrorKind> {
    let invalid = ApiErrorKind::InvalidResponse;
    let text = std::str::from_utf8(bytes).map_err(|_| invalid)?;
    // Typed, so fields this parser does not read are skipped unallocated.
    let response: EmbeddingResponse =
        serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(text)).map_err(|_| invalid)?;
    if response.data.len() != count {
        return Err(invalid);
    }
    let mut ordered = vec![None; count];
    for entry in response.data {
        let slot = usize::try_from(entry.index)
            .ok()
            .and_then(|index| ordered.get_mut(index))
            .filter(|slot| slot.is_none())
            .ok_or(invalid)?;
        let length = u32::try_from(entry.embedding.len()).map_err(|_| invalid)?;
        if !dimensions.contains(&length)
            || (matches!(validation, Validation::Comparable)
                && !math::is_comparable(&entry.embedding))
        {
            return Err(invalid);
        }
        *slot = Some(entry.embedding);
    }
    ordered
        .into_iter()
        .map(|slot| slot.ok_or(invalid))
        .collect()
}

/// The part of an OpenAI-compatible embeddings response the parser reads.
#[derive(Deserialize)]
struct EmbeddingResponse {
    data: Vec<EmbeddingEntry>,
}

#[derive(Deserialize)]
struct EmbeddingEntry {
    index: u64,
    embedding: Vec<f32>,
}

#[cfg(test)]
mod tests {
    use super::super::ApiKey;
    use super::super::test_server::{Canned, TestServer};
    use super::*;
    use serde_json::Value;

    const BASE_URL: &str = "https://example.test";
    const TEST_KEY: &str = "test-embedding-key";

    fn embedder(server: &TestServer, dimensions: u32) -> HttpEmbedder {
        let endpoint = HttpEndpoint::new(server.url(), "model", None, 5).unwrap();
        HttpEmbedder::new(endpoint, dimensions, 100).unwrap()
    }

    fn reversed_batch(start: u16, count: u16) -> Canned {
        let data: Vec<_> = (0..count)
            .rev()
            .map(|index| json!({"index": index, "embedding": [start + index]}))
            .collect();
        Canned::json(200, &json!({"data": data}).to_string())
    }

    #[test]
    fn embedding_endpoints_preserve_prefixes_without_repeating_the_api_path() {
        for (path, expected) in [
            ("", "/v1/embeddings"),
            ("/", "/v1/embeddings"),
            ("/v1/", "/v1/embeddings"),
            ("/gateway", "/gateway/v1/embeddings"),
            ("/gateway/v1", "/gateway/v1/embeddings"),
            ("/gateway/v1/", "/gateway/v1/embeddings"),
            ("/gateway/v1/embeddings/", "/gateway/v1/embeddings"),
        ] {
            let url = Url::parse(&format!("{BASE_URL}{path}")).unwrap();
            assert_eq!(embeddings_url(&url).path(), expected, "base path {path:?}");
        }
    }

    #[test]
    fn sends_exact_texts_as_json_with_optional_authorization() {
        let server = TestServer::start(vec![reversed_batch(1, 2); 2]);
        let url = format!("{}/gateway/v1/", server.url());
        let texts = ["会話\nbody", ""];
        for api_key in [Some(ApiKey::new(TEST_KEY).unwrap()), None] {
            let endpoint = HttpEndpoint::new(&url, "model", api_key, 5).unwrap();
            let embedder = HttpEmbedder::new(endpoint, 1, 1).unwrap();
            let debug = format!("{embedder:?}");
            assert!(!debug.contains(TEST_KEY), "Debug must hide the API key");
            assert_eq!(
                embedder.embed(&texts, &Cancel::new()).unwrap(),
                vec![vec![1.0], vec![2.0]],
            );
        }
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert_eq!(request.method, "POST");
            assert_eq!(request.path, "/gateway/v1/embeddings");
            let body: Value = serde_json::from_str(&request.body).unwrap();
            assert_eq!(
                body,
                json!({"model": "model", "input": texts, "encoding_format": "float"}),
            );
        }
        let bearer = format!("Bearer {TEST_KEY}");
        assert!(
            requests[0].header("authorization") == Some(bearer.as_str()),
            "the first request must carry the bearer token"
        );
        assert!(
            requests[1].header("authorization").is_none(),
            "the second request must omit authorization"
        );
    }

    #[test]
    fn embeds_three_batches_and_returns_vectors_in_text_order() {
        let server = TestServer::start(vec![
            reversed_batch(1, 64),
            reversed_batch(65, 64),
            reversed_batch(129, 2),
        ]);
        let texts: Vec<_> = (0..130).map(|index| format!("text {index}")).collect();
        let input: Vec<_> = texts.iter().map(String::as_str).collect();
        let vectors = embedder(&server, 1).embed(&input, &Cancel::new()).unwrap();
        let expected: Vec<_> = (1..=130_u16).map(|index| vec![f32::from(index)]).collect();
        assert_eq!(vectors, expected);

        let requests = server.requests();
        assert_eq!(requests.len(), 3);
        for (request, batch) in requests.iter().zip(input.chunks(64)) {
            let body: Value = serde_json::from_str(&request.body).unwrap();
            assert_eq!(body["input"], json!(batch));
        }
    }

    #[test]
    fn a_second_batch_failure_stops_before_the_third_request() {
        let server = TestServer::start(vec![
            reversed_batch(1, 64),
            Canned::json(503, "{}"),
            reversed_batch(129, 2),
        ]);
        assert_eq!(
            embedder(&server, 1).embed(&["text"; 130], &Cancel::new()),
            Err(ApiError::new(ApiErrorKind::HttpStatus(503))),
        );
        assert_eq!(server.requests().len(), 2);
    }

    #[test]
    fn a_raised_flag_cancels_even_without_a_request() {
        let server = TestServer::start(vec![reversed_batch(1, 1)]);
        let cancel = Cancel::new();
        cancel.cancel();
        assert_eq!(
            embedder(&server, 1).embed(&[], &cancel),
            Err(ApiError::new(ApiErrorKind::Cancelled)),
        );
        let endpoint = HttpEndpoint::new(server.url(), "model", None, 5).unwrap();
        assert_eq!(
            HttpEmbedder::probe(&endpoint, &cancel),
            Err(ApiError::new(ApiErrorKind::Cancelled)),
        );
        assert!(server.requests().is_empty());
    }

    #[test]
    fn empty_texts_send_no_request() {
        let server = TestServer::start(vec![reversed_batch(1, 1)]);
        assert!(
            embedder(&server, 1)
                .embed(&[], &Cancel::new())
                .unwrap()
                .is_empty()
        );
        assert!(server.requests().is_empty());
    }

    const INVALID_RESPONSES: &[(&str, &str)] = &[
        (
            "missing index",
            r#"{"data":[{"index":0,"embedding":[1]},{"embedding":[2]}]}"#,
        ),
        (
            "duplicate index",
            r#"{"data":[{"index":0,"embedding":[1]},{"index":0,"embedding":[2]}]}"#,
        ),
        (
            "out-of-range index",
            r#"{"data":[{"index":0,"embedding":[1]},{"index":2,"embedding":[2]}]}"#,
        ),
        (
            "negative index",
            r#"{"data":[{"index":-1,"embedding":[1]},{"index":1,"embedding":[2]}]}"#,
        ),
        (
            "fractional index",
            r#"{"data":[{"index":0.5,"embedding":[1]},{"index":1,"embedding":[2]}]}"#,
        ),
        (
            "index written as a float",
            r#"{"data":[{"index":0.0,"embedding":[1]},{"index":1,"embedding":[2]}]}"#,
        ),
        (
            "too few entries",
            r#"{"data":[{"index":0,"embedding":[1]}]}"#,
        ),
        (
            "too many entries",
            r#"{"data":[{"index":0,"embedding":[1]},{"index":1,"embedding":[2]},{"index":2,"embedding":[3]}]}"#,
        ),
        (
            "wrong dimension",
            r#"{"data":[{"index":0,"embedding":[1]},{"index":1,"embedding":[2,3]}]}"#,
        ),
        (
            "f32 overflow",
            r#"{"data":[{"index":0,"embedding":[1]},{"index":1,"embedding":[3.5e38]}]}"#,
        ),
        (
            "zero vector",
            r#"{"data":[{"index":0,"embedding":[1]},{"index":1,"embedding":[0]}]}"#,
        ),
        (
            "non-number component",
            r#"{"data":[{"index":0,"embedding":[1]},{"index":1,"embedding":["2"]}]}"#,
        ),
        (
            "non-array embedding",
            r#"{"data":[{"index":0,"embedding":[1]},{"index":1,"embedding":2}]}"#,
        ),
        (
            "non-object entry",
            r#"{"data":[{"index":0,"embedding":[1]},1]}"#,
        ),
        ("non-array data", r#"{"data":{}}"#),
        ("missing data", r#"{"object":"list"}"#),
        ("bare array", "[[1],[2]]"),
        ("invalid JSON", "{"),
    ];
    const INVALID_UTF8_RESPONSE: &[u8] =
        b"{\"data\":[{\"index\":0,\"embedding\":[1]}],\"ignored\":\"\xff\"}";

    #[test]
    fn parses_ordered_vectors_and_rejects_malformed_responses() {
        for &(case, body) in INVALID_RESPONSES {
            assert_eq!(
                parse_embeddings(body.as_bytes(), 2, 1..=1, Validation::Comparable),
                Err(ApiErrorKind::InvalidResponse),
                "{case}",
            );
        }
        assert_eq!(
            parse_embeddings(INVALID_UTF8_RESPONSE, 1, 1..=1, Validation::Comparable),
            Err(ApiErrorKind::InvalidResponse),
        );
        let bom = concat!(
            "\u{feff}",
            r#"{"data":[{"index":1,"embedding":[2]},{"index":0,"embedding":[1.25]}]}"#,
        );
        assert_eq!(
            parse_embeddings(bom.as_bytes(), 2, 1..=1, Validation::Comparable),
            Ok(vec![vec![1.25], vec![2.0]]),
        );
    }

    #[test]
    fn rejects_invalid_indices_counts_dimensions_and_response_shapes() {
        let server = TestServer::start(
            INVALID_RESPONSES
                .iter()
                .map(|(_, body)| Canned::json(200, body))
                .collect(),
        );
        let embedder = embedder(&server, 1);
        for &(case, _) in INVALID_RESPONSES {
            assert_eq!(
                embedder.embed(&["first", "second"], &Cancel::new()),
                Err(ApiError::new(ApiErrorKind::InvalidResponse)),
                "{case}",
            );
        }
    }

    #[test]
    fn vector_step_marks_only_the_record_with_a_zero_http_embedding() {
        use crate::testing::TestDb;
        use crate::{VectorMark, VectorPolicy, VectorStep, VectorStepOutcome, VectorSubjectId};

        let db = TestDb::new();
        let scope = db.scope("p");
        let bad = db.memory(scope, "zero");
        let _ = db.memory(scope, "good");
        let response = Canned::json(
            200,
            r#"{"data":[{"index":1,"embedding":[1]},{"index":0,"embedding":[0]}]}"#,
        );
        let server = TestServer::start(vec![response]);
        let embedder = embedder(&server, 1);
        let run = || {
            db.run_vector_step(
                &[scope],
                &embedder,
                &|_, _| true,
                &VectorPolicy::default(),
                &Cancel::new(),
            )
            .unwrap()
        };
        let VectorStep::Ran(report) = run() else {
            panic!("expected a Vector step")
        };
        assert_eq!(
            report.outcome,
            VectorStepOutcome::Saved {
                saved: 1,
                marked: vec![(VectorSubjectId::Memory(bad), VectorMark::NotComparable)],
            }
        );
        assert_eq!(run(), VectorStep::Idle);
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn rejects_invalid_utf8_and_accepts_a_leading_bom() {
        let mut invalid = Canned::json(200, "");
        invalid.body = INVALID_UTF8_RESPONSE.to_vec();
        let bom = Canned::json(200, "\u{feff}{\"data\":[{\"index\":0,\"embedding\":[1]}]}");
        let server = TestServer::start(vec![invalid, bom]);
        let embedder = embedder(&server, 1);
        assert_eq!(
            embedder.embed(&["text"], &Cancel::new()),
            Err(ApiError::new(ApiErrorKind::InvalidResponse)),
        );
        assert_eq!(
            embedder.embed(&["text"], &Cancel::new()).unwrap(),
            vec![vec![1.0]]
        );
    }

    #[test]
    fn target_id_hashes_kind_url_model_dimensions_and_max_chars() {
        let id_for_kind = |kind| {
            TargetId::from_bytes(
                FieldHasher::new("http-embedding-target")
                    .text(kind)
                    .text("https://example.test/v1/embeddings")
                    .text("model")
                    .int(2)
                    .int(100)
                    .finish(),
            )
        };
        let target = |url, model, dimensions, max_chars, api_key, timeout| {
            let endpoint = HttpEndpoint::new(url, model, api_key, timeout).unwrap();
            HttpEmbedder::new(endpoint, dimensions, max_chars)
                .unwrap()
                .target()
        };
        let base = target(BASE_URL, "model", 2, 100, None, 5);
        assert_eq!(
            base,
            VectorTarget {
                id: id_for_kind("http_embedding"),
                dimensions: 2,
                max_chars: 100
            }
        );
        assert_eq!(base, target(BASE_URL, "model", 2, 100, None, 5));
        assert_eq!(
            base,
            target(
                "https://example.test/v1/embeddings/",
                "model",
                2,
                100,
                None,
                5
            )
        );
        assert_eq!(
            base,
            target(
                BASE_URL,
                "model",
                2,
                100,
                Some(ApiKey::new(TEST_KEY).unwrap()),
                5
            )
        );
        assert_eq!(base, target(BASE_URL, "model", 2, 100, None, 99));
        for id in [
            id_for_kind("other_embedding"),
            target("https://example.test/gateway", "model", 2, 100, None, 5).id,
            target(BASE_URL, "other-model", 2, 100, None, 5).id,
            target(BASE_URL, "model", 3, 100, None, 5).id,
            target(BASE_URL, "model", 2, 101, None, 5).id,
        ] {
            assert_ne!(base.id, id);
        }
    }

    #[test]
    fn probe_sends_one_memnive_text_and_returns_dimensions() {
        let response = Canned::json(200, r#"{"data":[{"index":0,"embedding":[1,2,3]}]}"#);
        let server = TestServer::start(vec![response]);
        let endpoint = HttpEndpoint::new(server.url(), "model", None, 5).unwrap();
        assert_eq!(HttpEmbedder::probe(&endpoint, &Cancel::new()).unwrap(), 3);

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].path, "/v1/embeddings");
        let body: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(
            body,
            json!({"model": "model", "input": ["memnive"], "encoding_format": "float"})
        );
    }

    #[test]
    fn probe_rejects_a_zero_vector() {
        let response = Canned::json(200, r#"{"data":[{"index":0,"embedding":[0,-0.0]}]}"#);
        let server = TestServer::start(vec![response]);
        let endpoint = HttpEndpoint::new(server.url(), "model", None, 5).unwrap();
        assert_eq!(
            HttpEmbedder::probe(&endpoint, &Cancel::new()),
            Err(ApiError::new(ApiErrorKind::InvalidResponse)),
        );
    }

    #[test]
    fn probe_enforces_dimension_bounds_and_validates_the_response() {
        let response = |length| {
            Canned::json(
                200,
                &json!({"data": [{"index": 0, "embedding": vec![1; length]}]}).to_string(),
            )
        };
        let server = TestServer::start(vec![
            response(1),
            response(8192),
            response(0),
            response(8193),
            Canned::json(200, r#"{"data":[{"index":0,"embedding":[3.5e38]}]}"#),
            Canned::json(200, r#"{"data":[{"index":1,"embedding":[1]}]}"#),
        ]);
        let endpoint = HttpEndpoint::new(server.url(), "model", None, 5).unwrap();
        let probe = || HttpEmbedder::probe(&endpoint, &Cancel::new());
        assert_eq!(probe().unwrap(), 1);
        assert_eq!(probe().unwrap(), 8192);
        for case in [
            "empty vector",
            "too many dimensions",
            "f32 overflow",
            "wrong index",
        ] {
            assert_eq!(
                probe(),
                Err(ApiError::new(ApiErrorKind::InvalidResponse)),
                "{case}"
            );
        }
    }

    #[test]
    fn new_enforces_dimensions_and_max_chars_bounds() {
        let endpoint = HttpEndpoint::new(BASE_URL, "model", None, 5).unwrap();
        for dimensions in [1, 8192] {
            let embedder = HttpEmbedder::new(endpoint.clone(), dimensions, 1).unwrap();
            assert_eq!(embedder.target().dimensions, dimensions);
            assert_eq!(embedder.target().max_chars, 1);
        }
        for (dimensions, max_chars, field) in [
            (0, 1, "dimensions"),
            (8193, 1, "dimensions"),
            (1, 0, "max_chars"),
        ] {
            let Err(Error::Invalid(invalid)) =
                HttpEmbedder::new(endpoint.clone(), dimensions, max_chars)
            else {
                panic!("accepted dimensions={dimensions} and max_chars={max_chars}");
            };
            assert_eq!(invalid, Invalid::new(field, InvalidReason::OutOfRange));
        }
    }
}
