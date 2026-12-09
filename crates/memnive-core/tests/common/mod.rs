use memnive_core::{ApiError, Cancel, Embedder, VectorTarget};

pub const ENVIRONMENT: memnive_core::EnvironmentId =
    memnive_core::EnvironmentId::from_bytes([1; 16]);

pub fn register_environment(core: &memnive_core::Core) {
    core.register_environment(
        ENVIRONMENT,
        &memnive_core::EnvironmentInfo {
            name: "fixture".into(),
            os: "test".into(),
            os_version: "1".into(),
        },
        &Cancel::new(),
    )
    .unwrap();
}

pub struct FixedEmbedder(pub VectorTarget);

impl Embedder for FixedEmbedder {
    fn target(&self) -> VectorTarget {
        self.0
    }

    fn embed(&self, texts: &[&str], _: &Cancel) -> Result<Vec<Vec<f32>>, ApiError> {
        Ok(vec![vec![1.0; self.0.dimensions as usize]; texts.len()])
    }
}
