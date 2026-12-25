use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use memnive_core::{ApiError, ApiErrorKind, Cancel, Embedder, VectorTarget};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

pub struct Cached<E> {
    inner: E,
    db: Mutex<Connection>,
}

impl<E: Embedder> Cached<E> {
    pub fn open(path: impl AsRef<Path>, inner: E) -> super::Result<Self> {
        let path = path.as_ref();
        let db = Connection::open(path)?;
        let has_other_tables: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name <> 'embeddings')",
            [],
            |row| row.get(0),
        )?;
        if has_other_tables {
            return Err(format!("{} is not an embedding cache database", path.display()).into());
        }
        // SQLite ignores incomplete WAL frames after interruption.
        db.execute_batch(
            "PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            CREATE TABLE IF NOT EXISTS embeddings(
                key BLOB PRIMARY KEY, vector BLOB NOT NULL, digest BLOB NOT NULL
            ) WITHOUT ROWID;",
        )?;
        Ok(Self {
            inner,
            db: Mutex::new(db),
        })
    }
}

fn cache_error(error: &rusqlite::Error) -> ApiError {
    eprintln!("embedding cache: {error}");
    ApiErrorKind::InvalidResponse.into()
}

impl<E: Embedder> Embedder for Cached<E> {
    fn target(&self) -> VectorTarget {
        self.inner.target()
    }

    fn embed(&self, texts: &[&str], cancel: &Cancel) -> Result<Vec<Vec<f32>>, ApiError> {
        // Serialize the local model, including lookup and commit, so concurrent
        // questions never send the same miss twice.
        let mut db = self.db.lock().unwrap();
        if cancel.is_cancelled() {
            return Err(ApiErrorKind::Cancelled.into());
        }
        let target = self.target();
        let mut vectors = HashMap::new();
        let mut missing = Vec::new();
        let mut keys = Vec::new();
        for &text in texts {
            if vectors.contains_key(text) || missing.contains(&text) {
                continue;
            }
            // HttpEmbedder's target ID covers URL, model, dimensions and max_chars.
            let key: [u8; 32] = Sha256::new()
                .chain_update(target.id.as_bytes())
                .chain_update(text.as_bytes())
                .finalize()
                .into();
            let row = db
                .query_row(
                    "SELECT vector,digest FROM embeddings WHERE key=?1",
                    [key],
                    |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, Vec<u8>>(1)?)),
                )
                .optional()
                .map_err(|e| cache_error(&e))?;
            if let Some((bytes, digest)) = row
                && bytes.len() == target.dimensions as usize * 4
                && Sha256::digest(&bytes)[..] == digest
            {
                vectors.insert(
                    text,
                    bytes
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|&b| f32::from_le_bytes(b))
                        .collect::<Vec<_>>(),
                );
            } else {
                missing.push(text);
                keys.push(key);
            }
        }
        if !missing.is_empty() {
            let fresh = self.inner.embed(&missing, cancel)?;
            if fresh.len() != missing.len() {
                return Err(ApiErrorKind::InvalidResponse.into());
            }
            let tx = db.transaction().map_err(|e| cache_error(&e))?;
            for ((text, key), vector) in missing.into_iter().zip(keys).zip(fresh) {
                let bytes: Vec<_> = vector.iter().flat_map(|v| v.to_le_bytes()).collect();
                let digest: [u8; 32] = Sha256::digest(&bytes).into();
                tx.execute(
                    "INSERT OR REPLACE INTO embeddings VALUES (?1,?2,?3)",
                    params![key, bytes, digest],
                )
                .map_err(|e| cache_error(&e))?;
                vectors.insert(text, vector);
            }
            tx.commit().map_err(|e| cache_error(&e))?;
        }
        Ok(texts.iter().map(|text| vectors[text].clone()).collect())
    }
}
