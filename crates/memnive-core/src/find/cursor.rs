use super::FindInput;
use crate::cancel::Cancel;
use crate::error::Result;
use crate::hash::FieldHasher;

pub(super) type Cursor = crate::cursor::RecordCursor<true>;

pub(super) fn fingerprint(input: &FindInput, cancel: &Cancel) -> Result<[u8; 32]> {
    cancel.check()?;
    let mut hash = FieldHasher::new("find-v1");
    // The Scopes are a set: their order and repeats do not change the conditions.
    let mut scopes = input.scope_ids.clone();
    scopes.sort_unstable();
    scopes.dedup();
    hash.bytes(&(scopes.len() as u64).to_le_bytes());
    for scope in &scopes {
        cancel.check()?;
        hash.bytes(scope.as_bytes());
    }
    hash.optional(input.words.as_deref().map(str::as_bytes));
    hash.bytes(&[u8::from(input.period.is_some())]);
    if let Some(period) = input.period {
        hash.optional_int(period.from).optional_int(period.to);
    }
    hash.bytes(&[
        u8::from(input.targets.memory),
        u8::from(input.targets.claim),
        u8::from(input.targets.topic),
        u8::from(input.targets.entity),
    ]);
    hash.optional_int(input.known_at);
    // Keep cursors issued before source tags could be filtered.
    if let Some(tag) = &input.source_tag {
        hash.text(tag);
    }
    if let Some(ids) = &input.environment_ids {
        let mut ids = ids.clone();
        ids.sort_unstable();
        ids.dedup();
        hash.text("environment_ids")
            .bytes(&(ids.len() as u64).to_le_bytes());
        for id in ids {
            cancel.check()?;
            hash.bytes(id.as_bytes());
        }
    }
    Ok(hash.finish())
}
