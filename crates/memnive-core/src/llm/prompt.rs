//! Model instructions and response schemas bundled with each stage.

use crate::hash::FieldHasher;
use crate::types::Stage;

pub(super) struct Prompt {
    pub(super) instructions: &'static str,
    pub(super) response_schema: &'static str,
}

pub(super) fn for_stage(stage: Stage) -> Prompt {
    let (instructions, response_schema) = match stage {
        Stage::Plan => (
            include_str!("prompts/plan.txt"),
            include_str!("prompts/plan.schema.json"),
        ),
        Stage::Contents => (
            include_str!("prompts/contents.txt"),
            include_str!("prompts/contents.schema.json"),
        ),
        Stage::Entity => (
            include_str!("prompts/entity.txt"),
            include_str!("prompts/entity.schema.json"),
        ),
        Stage::Profile => (
            include_str!("prompts/profile.txt"),
            include_str!("prompts/profile.schema.json"),
        ),
        Stage::Claim => (
            include_str!("prompts/claim.txt"),
            include_str!("prompts/claim.schema.json"),
        ),
    };
    Prompt {
        instructions,
        response_schema,
    }
}

impl Prompt {
    pub(super) fn byte_len(&self) -> usize {
        self.instructions.len() + self.response_schema.len()
    }

    pub(super) fn fingerprint(&self) -> [u8; 32] {
        FieldHasher::new("llm-prompt")
            .text(self.instructions)
            .text(self.response_schema)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::Prompt;

    #[test]
    fn fingerprint_includes_both_fields_and_their_boundaries() {
        let fingerprint = |instructions, response_schema| {
            Prompt {
                instructions,
                response_schema,
            }
            .fingerprint()
        };
        let original = fingerprint("ab", "cd");
        assert_ne!(original, fingerprint("AB", "cd"));
        assert_ne!(original, fingerprint("ab", "CD"));
        assert_ne!(original, fingerprint("a", "bcd"));
    }
}
