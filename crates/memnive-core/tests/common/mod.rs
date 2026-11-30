use memnive_core::{ApiError, Cancel, Embedder, VectorTarget};

pub struct FixedEmbedder(pub VectorTarget);

impl Embedder for FixedEmbedder {
    fn target(&self) -> VectorTarget {
        self.0
    }

    fn embed(&self, texts: &[&str], _: &Cancel) -> Result<Vec<Vec<f32>>, ApiError> {
        Ok(vec![vec![1.0; self.0.dimensions as usize]; texts.len()])
    }
}
