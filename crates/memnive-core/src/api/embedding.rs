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
mod tests;
