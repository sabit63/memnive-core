CREATE TABLE environment (
    environment_id BLOB PRIMARY KEY CHECK (length(environment_id) = 16),
    created_at INTEGER NOT NULL CHECK (created_at >= 0)
) STRICT, WITHOUT ROWID;

CREATE TABLE environment_info (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    environment_id BLOB NOT NULL REFERENCES environment(environment_id),
    name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 64
        AND instr(name, char(0)) = 0),
    os TEXT NOT NULL CHECK (length(os) BETWEEN 1 AND 64
        AND instr(os, char(0)) = 0),
    os_version TEXT NOT NULL CHECK (length(os_version) BETWEEN 1 AND 64
        AND instr(os_version, char(0)) = 0),
    known_from INTEGER NOT NULL CHECK (known_from >= 0)
) STRICT;

CREATE INDEX environment_info_by_environment
    ON environment_info(environment_id, known_from);

CREATE TABLE memory_input (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    input_id BLOB NOT NULL UNIQUE CHECK (length(input_id) = 16),
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    owner TEXT CHECK (owner IS NULL OR (length(owner) BETWEEN 1 AND 128
        AND instr(owner, char(0)) = 0)),
    occurred_at INTEGER CHECK (occurred_at IS NULL OR occurred_at >= 0),
    saved_at INTEGER NOT NULL CHECK (saved_at >= 0),
    saved_time_zone TEXT NOT NULL CHECK (length(saved_time_zone) BETWEEN 1 AND 64
        AND instr(saved_time_zone, char(0)) = 0),
    source_tag TEXT CHECK (source_tag IS NULL OR (length(source_tag) BETWEEN 1 AND 500
        AND instr(source_tag, char(0)) = 0)),
    conversation_id BLOB CHECK (conversation_id IS NULL OR length(conversation_id) = 16),
    dedupe_key BLOB CHECK (dedupe_key IS NULL OR length(dedupe_key) = 32),
    content_hash BLOB CHECK (content_hash IS NULL OR length(content_hash) = 32),
    environment_id BLOB NOT NULL REFERENCES environment(environment_id),
    -- Keep body last so reads of other columns never traverse its overflow pages.
    body TEXT NOT NULL CHECK (length(body) BETWEEN 1 AND 1048576
        AND instr(body, char(0)) = 0),
    UNIQUE (scope_id, dedupe_key),
    CHECK ((dedupe_key IS NULL) = (content_hash IS NULL))
) STRICT;

CREATE VIRTUAL TABLE memory_fts USING fts5(
    terms,
    tokenize = 'unicode61'
);
INSERT INTO memory_fts(memory_fts, rank) VALUES ('secure-delete', 1);

CREATE TABLE vector_target (
    target_id BLOB PRIMARY KEY CHECK (length(target_id) = 32),
    dimensions INTEGER NOT NULL CHECK (dimensions > 0),
    max_chars INTEGER NOT NULL CHECK (max_chars > 0)
) STRICT, WITHOUT ROWID;

CREATE TABLE memory_vector (
    target_id BLOB NOT NULL REFERENCES vector_target(target_id),
    input_row_id INTEGER NOT NULL REFERENCES memory_input(row_id),
    chunk_index INTEGER NOT NULL CHECK (chunk_index >= 0),
    start_char INTEGER NOT NULL CHECK (start_char >= 0),
    end_char INTEGER NOT NULL CHECK (end_char > start_char),
    embedding BLOB NOT NULL CHECK (length(embedding) > 0 AND length(embedding) % 4 = 0),
    PRIMARY KEY (target_id, input_row_id, chunk_index)
) STRICT;

CREATE TABLE vector_failure (
    target_id BLOB NOT NULL REFERENCES vector_target(target_id),
    input_row_id INTEGER NOT NULL REFERENCES memory_input(row_id),
    reason TEXT NOT NULL CHECK (reason IN ('VECTOR_REJECTED', 'VECTOR_INPUT_REJECTED')),
    PRIMARY KEY (target_id, input_row_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX memory_input_by_time
    ON memory_input(scope_id, coalesce(occurred_at, saved_at), row_id, environment_id);
CREATE INDEX memory_input_by_conversation
    ON memory_input(scope_id, conversation_id, coalesce(occurred_at, saved_at), row_id, environment_id);
CREATE INDEX memory_vector_by_input ON memory_vector(input_row_id);
CREATE INDEX vector_failure_by_input ON vector_failure(input_row_id);

CREATE TABLE scope (
    scope_id BLOB PRIMARY KEY CHECK (length(scope_id) = 16),
    name TEXT UNIQUE CHECK (name IS NULL OR (length(name) BETWEEN 1 AND 64
        AND instr(name, char(0)) = 0)),
    created_at INTEGER NOT NULL CHECK (created_at >= 0)
) STRICT, WITHOUT ROWID;


CREATE TABLE scope_path (
    environment_id BLOB NOT NULL REFERENCES environment(environment_id),
    path TEXT NOT NULL CHECK (length(path) BETWEEN 1 AND 4096
        AND instr(path, char(0)) = 0),
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    PRIMARY KEY (environment_id, path)
) STRICT, WITHOUT ROWID;

CREATE INDEX scope_path_by_scope ON scope_path(scope_id);

CREATE TABLE scope_alias (
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    kind TEXT NOT NULL CHECK (kind IN
        ('git_remote', 'display_name', 'import_label')),
    value TEXT NOT NULL CHECK (length(value) BETWEEN 1 AND 4096
        AND instr(value, char(0)) = 0),
    PRIMARY KEY (kind, value)
) STRICT, WITHOUT ROWID;

CREATE INDEX scope_alias_by_scope ON scope_alias(scope_id);

CREATE TABLE core_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    last_write_at INTEGER NOT NULL CHECK (last_write_at >= 0),
    rules_version INTEGER NOT NULL CHECK (rules_version >= 1),
    vector_deletions INTEGER NOT NULL DEFAULT 0 CHECK (vector_deletions >= 0),
    restore_id BLOB NOT NULL CHECK (length(restore_id) = 16)
) STRICT;

CREATE TABLE llm_usage (
    batch INTEGER NOT NULL CHECK (batch IN (0, 1)),
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    call_id BLOB NOT NULL UNIQUE CHECK (length(call_id) = 16),
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    stage TEXT NOT NULL CHECK (stage IN ('plan', 'contents', 'entity')),
    target_key BLOB NOT NULL CHECK (length(target_key) = 32),
    provider_id TEXT NOT NULL CHECK (length(provider_id) BETWEEN 1 AND 256
        AND instr(provider_id, char(0)) = 0),
    model_id TEXT NOT NULL CHECK (length(model_id) BETWEEN 1 AND 256
        AND instr(model_id, char(0)) = 0),
    started_at INTEGER NOT NULL CHECK (started_at >= 0),
    duration_ms INTEGER NOT NULL CHECK (duration_ms >= 0),
    result TEXT NOT NULL CHECK (result IN ('completed', 'failed')),
    failure_reason TEXT CHECK (failure_reason IS NULL OR (length(failure_reason) BETWEEN 1 AND 64
        AND instr(failure_reason, char(0)) = 0)),
    input_tokens INTEGER CHECK (input_tokens >= 0),
    output_tokens INTEGER CHECK (output_tokens >= 0),
    cached_input_tokens INTEGER CHECK (cached_input_tokens >= 0),
    reasoning_output_tokens INTEGER CHECK (reasoning_output_tokens >= 0),
    CHECK ((result = 'failed') = (failure_reason IS NOT NULL))
) STRICT;

CREATE INDEX llm_usage_by_scope ON llm_usage(scope_id, started_at);

CREATE TABLE section (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    group_id BLOB NOT NULL CHECK (length(group_id) = 16)
) STRICT;

CREATE INDEX section_by_group ON section(scope_id, group_id);

CREATE TABLE claim (
    chunk_index INTEGER CHECK(chunk_index >= 0),
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    claim_id BLOB NOT NULL UNIQUE CHECK (length(claim_id) = 16),
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    group_id BLOB NOT NULL CHECK (length(group_id) = 16),
    section_row_id INTEGER REFERENCES section(row_id),
    text TEXT NOT NULL CHECK (length(CAST(text AS BLOB)) BETWEEN 1 AND 16384
        AND instr(text, char(0)) = 0),
    position TEXT CHECK (position IN ('asserted', 'proposed', 'planned',
        'approved', 'performed', 'withdrawn', 'unconfirmed')),
    environment_id BLOB REFERENCES environment(environment_id),
    known_from INTEGER CHECK (known_from IS NULL OR known_from >= 0),
    CHECK ((known_from IS NULL) = (environment_id IS NULL)),
    CHECK (known_from IS NULL OR section_row_id IS NOT NULL)
) STRICT;

CREATE TABLE claim_evidence (
    claim_row_id INTEGER NOT NULL REFERENCES claim(row_id),
    position INTEGER NOT NULL CHECK (position >= 0),
    input_row_id INTEGER NOT NULL REFERENCES memory_input(row_id),
    start_char INTEGER NOT NULL CHECK (start_char >= 0),
    end_char INTEGER NOT NULL CHECK (end_char > start_char),
    PRIMARY KEY (claim_row_id, position)
) STRICT, WITHOUT ROWID;

CREATE INDEX claim_evidence_by_input ON claim_evidence(input_row_id);
CREATE INDEX claim_by_section ON claim(section_row_id);
CREATE INDEX claim_by_group ON claim(scope_id, group_id);

CREATE TABLE claim_time (
    claim_row_id INTEGER NOT NULL REFERENCES claim(row_id),
    axis TEXT NOT NULL CHECK (axis IN
        ('valid_from', 'valid_to', 'occurred_from', 'occurred_to')),
    kind TEXT NOT NULL CHECK (kind IN ('unknown', 'unbounded', 'absolute', 'relative')),
    value TEXT CHECK (value IS NULL OR (instr(value, char(0)) = 0)),
    basis_position INTEGER,
    offset_days INTEGER,
    resolved_at INTEGER,
    PRIMARY KEY (claim_row_id, axis),
    FOREIGN KEY (claim_row_id, basis_position)
        REFERENCES claim_evidence(claim_row_id, position),
    CHECK ((kind = 'absolute') = (value IS NOT NULL)),
    CHECK ((kind = 'relative') = (offset_days IS NOT NULL)),
    CHECK ((kind IN ('absolute', 'relative')) = (basis_position IS NOT NULL)),
    CHECK (kind IN ('absolute', 'relative') OR resolved_at IS NULL)
) STRICT, WITHOUT ROWID;

CREATE INDEX claim_time_by_basis ON claim_time(claim_row_id, basis_position);

CREATE TABLE topic (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    topic_id BLOB NOT NULL UNIQUE CHECK (length(topic_id) = 16),
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    section_row_id INTEGER NOT NULL REFERENCES section(row_id),
    title TEXT NOT NULL CHECK (length(title) BETWEEN 1 AND 512
        AND instr(title, char(0)) = 0),
    category TEXT NOT NULL CHECK (category IN ('episodic', 'semantic', 'procedural')),
    environment_id BLOB REFERENCES environment(environment_id),
    known_from INTEGER CHECK (known_from IS NULL OR known_from >= 0),
    CHECK ((known_from IS NULL) = (environment_id IS NULL))
) STRICT;

CREATE INDEX topic_by_section ON topic(section_row_id);
CREATE INDEX topic_by_scope ON topic(scope_id);

CREATE TABLE topic_member (
    topic_row_id INTEGER NOT NULL REFERENCES topic(row_id),
    claim_row_id INTEGER NOT NULL REFERENCES claim(row_id),
    PRIMARY KEY (topic_row_id, claim_row_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX topic_member_by_claim ON topic_member(claim_row_id);

CREATE TABLE entity (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    entity_id BLOB NOT NULL UNIQUE CHECK (length(entity_id) = 16),
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    section_row_id INTEGER NOT NULL REFERENCES section(row_id),
    name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 512
        AND instr(name, char(0)) = 0),
    name_key TEXT NOT NULL CHECK (instr(name_key, char(0)) = 0),
    description TEXT CHECK (description IS NULL OR (length(CAST(description AS BLOB)) BETWEEN 1 AND 16384
        AND instr(description, char(0)) = 0)),
    environment_id BLOB REFERENCES environment(environment_id),
    known_from INTEGER CHECK (known_from IS NULL OR known_from >= 0),
    CHECK ((known_from IS NULL) = (environment_id IS NULL))
) STRICT;

CREATE TABLE entity_alias (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    alias_id BLOB NOT NULL UNIQUE CHECK (length(alias_id) = 16),
    entity_row_id INTEGER NOT NULL REFERENCES entity(row_id),
    name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 512 AND instr(name, char(0)) = 0),
    name_key TEXT NOT NULL CHECK (instr(name_key, char(0)) = 0),
    UNIQUE (entity_row_id, name_key)
) STRICT;

CREATE TABLE entity_claim (
    entity_row_id INTEGER NOT NULL REFERENCES entity(row_id),
    claim_row_id INTEGER NOT NULL REFERENCES claim(row_id),
    is_target INTEGER NOT NULL CHECK (is_target IN (0, 1)),
    PRIMARY KEY (entity_row_id, claim_row_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX entity_claim_by_claim ON entity_claim(claim_row_id, entity_row_id);
CREATE INDEX entity_claim_by_target ON entity_claim(entity_row_id, is_target DESC, claim_row_id);
CREATE INDEX entity_by_section ON entity(section_row_id);
CREATE INDEX entity_by_scope ON entity(scope_id);
CREATE INDEX entity_by_name ON entity(name_key, scope_id, known_from);

CREATE TABLE entity_candidate (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    left_entity_row_id INTEGER NOT NULL REFERENCES entity(row_id),
    right_entity_row_id INTEGER NOT NULL REFERENCES entity(row_id),
    compared_mark BLOB CHECK (compared_mark IS NULL OR length(compared_mark) = 32),
    UNIQUE (left_entity_row_id, right_entity_row_id),
    CHECK (left_entity_row_id < right_entity_row_id)
) STRICT;

CREATE INDEX entity_candidate_by_right ON entity_candidate(right_entity_row_id, left_entity_row_id);
CREATE INDEX entity_candidate_by_mark
    ON entity_candidate(scope_id, compared_mark, right_entity_row_id);

CREATE TABLE llm_origin (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    stage TEXT NOT NULL CHECK (stage IN ('plan', 'contents')),
    prompt_fingerprint BLOB NOT NULL CHECK (length(prompt_fingerprint) = 32),
    generator_id BLOB NOT NULL CHECK (length(generator_id) = 32),
    UNIQUE (stage, prompt_fingerprint, generator_id)
) STRICT;

CREATE TABLE extraction_origin (
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    group_id BLOB NOT NULL CHECK (length(group_id) = 16),
    origin_row_id INTEGER NOT NULL REFERENCES llm_origin(row_id),
    draft_only INTEGER NOT NULL DEFAULT 0 CHECK (draft_only IN (0, 1)),
    PRIMARY KEY (scope_id, group_id, origin_row_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX extraction_origin_by_origin ON extraction_origin(origin_row_id, scope_id, group_id);

CREATE TABLE entity_profile (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    scope_id BLOB NOT NULL REFERENCES scope(scope_id)
) STRICT;

CREATE INDEX entity_profile_by_scope ON entity_profile(scope_id);

CREATE TABLE entity_profile_member (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    profile_row_id INTEGER NOT NULL REFERENCES entity_profile(row_id),
    entity_row_id INTEGER NOT NULL REFERENCES entity(row_id),
    known_from INTEGER NOT NULL CHECK (known_from >= 0),
    known_to INTEGER CHECK (known_to IS NULL OR known_to >= known_from)
) STRICT;

CREATE UNIQUE INDEX entity_profile_member_current
    ON entity_profile_member(entity_row_id) WHERE known_to IS NULL;
CREATE INDEX entity_profile_member_by_entity ON entity_profile_member(entity_row_id, known_from);
CREATE INDEX entity_profile_member_by_profile ON entity_profile_member(profile_row_id, entity_row_id);

CREATE TABLE entity_profile_name (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    profile_row_id INTEGER NOT NULL REFERENCES entity_profile(row_id),
    creator_entity_row_id INTEGER NOT NULL REFERENCES entity(row_id),
    name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 512
        AND instr(name, char(0)) = 0),
    name_key TEXT NOT NULL CHECK (instr(name_key, char(0)) = 0),
    known_from INTEGER NOT NULL CHECK (known_from >= 0),
    known_to INTEGER CHECK (known_to IS NULL OR known_to >= known_from)
) STRICT;

CREATE UNIQUE INDEX entity_profile_name_current
    ON entity_profile_name(profile_row_id) WHERE known_to IS NULL;
CREATE INDEX entity_profile_name_by_profile ON entity_profile_name(profile_row_id, known_from);
CREATE INDEX entity_profile_name_by_creator ON entity_profile_name(creator_entity_row_id);
CREATE INDEX entity_profile_name_by_key ON entity_profile_name(name_key) WHERE known_to IS NULL;

CREATE TABLE extraction_done (
    input_row_id INTEGER PRIMARY KEY REFERENCES memory_input(row_id)
) STRICT;

-- extraction_draft.input_limit_bytes is the Markdown capacity used for the last
-- split or fit check, excluding instructions and response schema (minimum 1).
-- Legacy drafts stored the total input limit, as llm_request still does.
CREATE TABLE extraction_draft (
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    group_id BLOB NOT NULL CHECK (length(group_id) = 16),
    max_input_row_id INTEGER NOT NULL CHECK (max_input_row_id >= 1),
    phase TEXT NOT NULL CHECK (phase IN ('plan', 'contents')),
    input_limit_bytes INTEGER NOT NULL CHECK (input_limit_bytes > 0),
    PRIMARY KEY (scope_id, group_id)
) STRICT, WITHOUT ROWID;

CREATE TABLE extraction_chunk (
    chunk_row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    group_id BLOB NOT NULL CHECK (length(group_id) = 16),
    stage TEXT NOT NULL CHECK (stage IN ('plan', 'contents')),
    chunk_index INTEGER NOT NULL CHECK (chunk_index >= 0),
    status TEXT NOT NULL CHECK (status IN ('pending', 'done')),
    FOREIGN KEY (scope_id, group_id) REFERENCES extraction_draft(scope_id, group_id) ON DELETE CASCADE,
    UNIQUE (scope_id, group_id, stage, chunk_index)
) STRICT;

CREATE TABLE extraction_chunk_memory (
    chunk_row_id INTEGER NOT NULL REFERENCES extraction_chunk(chunk_row_id) ON DELETE CASCADE,
    position INTEGER NOT NULL CHECK (position >= 0),
    input_row_id INTEGER NOT NULL REFERENCES memory_input(row_id),
    start_char INTEGER NOT NULL CHECK (start_char >= 0),
    end_char INTEGER NOT NULL CHECK (end_char > start_char),
    PRIMARY KEY(chunk_row_id,position)
) STRICT, WITHOUT ROWID;
CREATE INDEX extraction_chunk_by_memory ON extraction_chunk_memory(input_row_id);

CREATE TABLE extraction_chunk_claim (
    chunk_row_id INTEGER NOT NULL REFERENCES extraction_chunk(chunk_row_id) ON DELETE CASCADE,
    position INTEGER NOT NULL CHECK (position >= 0),
    claim_row_id INTEGER NOT NULL REFERENCES claim(row_id),
    short_id_number INTEGER NOT NULL CHECK (short_id_number >= 1),
    PRIMARY KEY(chunk_row_id,position)
) STRICT, WITHOUT ROWID;

CREATE INDEX extraction_chunk_by_claim ON extraction_chunk_claim(claim_row_id);

CREATE TABLE llm_batch (
    submission_id BLOB PRIMARY KEY CHECK (length(submission_id) = 16),
    provider_id TEXT NOT NULL CHECK (length(provider_id) BETWEEN 1 AND 256
        AND instr(provider_id, char(0)) = 0),
    model_id TEXT NOT NULL CHECK (length(model_id) BETWEEN 1 AND 256
        AND instr(model_id, char(0)) = 0),
    state TEXT NOT NULL CHECK (state IN ('unknown', 'submitted', 'deleting')),
    cancel_requested INTEGER NOT NULL CHECK (cancel_requested IN (0, 1)),
    receipt BLOB,
    started_at INTEGER NOT NULL CHECK (started_at >= 0),
    ended_at INTEGER CHECK (ended_at IS NULL OR ended_at >= 0),
    expires_at INTEGER NOT NULL CHECK (expires_at >= started_at),
    CHECK ((state = 'unknown') = (receipt IS NULL))
) STRICT, WITHOUT ROWID;

CREATE TABLE llm_request (
    request_id BLOB PRIMARY KEY CHECK (length(request_id) = 16),
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    stage TEXT NOT NULL CHECK (stage IN ('plan', 'contents', 'entity')),
    target_key BLOB NOT NULL CHECK (length(target_key) = 32),
    chunk_index INTEGER NOT NULL CHECK (chunk_index >= 0),
    chunk_row_id INTEGER REFERENCES extraction_chunk(chunk_row_id) ON DELETE SET NULL,
    batch INTEGER NOT NULL CHECK (batch IN (0, 1)),
    submission_id BLOB REFERENCES llm_batch(submission_id) ON DELETE CASCADE,
    call_id BLOB NOT NULL UNIQUE CHECK (length(call_id) = 16),
    status TEXT NOT NULL CHECK (status IN ('active', 'abandoned', 'processed')),
    prompt_fingerprint BLOB NOT NULL CHECK (length(prompt_fingerprint) = 32),
    input_format_revision INTEGER NOT NULL CHECK (input_format_revision >= 1),
    input_limit_bytes INTEGER NOT NULL CHECK (input_limit_bytes > 0),
    generator_id BLOB NOT NULL CHECK (length(generator_id) = 32),
    work_hash BLOB NOT NULL CHECK (length(work_hash) = 32),
    created_at INTEGER NOT NULL CHECK (created_at >= 0),
    expires_at INTEGER NOT NULL CHECK (expires_at >= created_at),
    CHECK (batch = 1 OR submission_id IS NULL),
    CHECK (status = 'active' OR (submission_id IS NOT NULL AND chunk_row_id IS NULL))
) STRICT, WITHOUT ROWID;

CREATE UNIQUE INDEX llm_request_active_target
    ON llm_request(stage, scope_id, target_key, chunk_index)
    WHERE status = 'active';
CREATE INDEX llm_request_by_batch ON llm_request(submission_id) WHERE submission_id IS NOT NULL;
CREATE INDEX llm_request_by_scope ON llm_request(scope_id);
CREATE INDEX llm_request_by_chunk ON llm_request(chunk_row_id) WHERE chunk_row_id IS NOT NULL;
CREATE INDEX llm_request_by_expiry ON llm_request(expires_at) WHERE status = 'active';

CREATE TABLE llm_retry_count (
    stage TEXT NOT NULL CHECK (stage IN ('plan', 'contents', 'entity')),
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    target_key BLOB NOT NULL CHECK (length(target_key) = 32),
    chunk_index INTEGER NOT NULL CHECK (chunk_index >= 0),
    work_hash BLOB NOT NULL CHECK (length(work_hash) = 32),
    generator_id BLOB NOT NULL CHECK (length(generator_id) = 32),
    failures INTEGER NOT NULL CHECK (failures >= 1),
    PRIMARY KEY (stage, scope_id, target_key, chunk_index)
) STRICT, WITHOUT ROWID;

CREATE INDEX llm_retry_count_by_scope ON llm_retry_count(scope_id, target_key);

CREATE TABLE llm_request_input (
    request_id BLOB PRIMARY KEY REFERENCES llm_request(request_id) ON DELETE CASCADE,
    fingerprint BLOB NOT NULL CHECK(length(fingerprint)=32),
    entity_comparison BLOB
) STRICT, WITHOUT ROWID;

-- Ordered record IDs used in a section rebuild or judgment. Removing a source,
-- candidate or displayed member invalidates exactly the requests referring to it.
CREATE TABLE llm_request_reference (
    request_id BLOB NOT NULL REFERENCES llm_request_input(request_id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK(kind IN ('claim','entity')),
    position INTEGER NOT NULL CHECK(position >= 0),
    record_row_id INTEGER NOT NULL,
    PRIMARY KEY (request_id,kind,position)
) STRICT, WITHOUT ROWID;
CREATE INDEX llm_request_by_reference ON llm_request_reference(kind,record_row_id);

CREATE TABLE llm_retry_reference (
    stage TEXT NOT NULL CHECK (instr(stage, char(0)) = 0),
    scope_id BLOB NOT NULL, target_key BLOB NOT NULL, chunk_index INTEGER NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('claim', 'entity')), record_row_id INTEGER NOT NULL,
    PRIMARY KEY (stage,scope_id,target_key,chunk_index,kind,record_row_id),
    FOREIGN KEY (stage,scope_id,target_key,chunk_index)
        REFERENCES llm_retry_count(stage,scope_id,target_key,chunk_index) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;
CREATE INDEX llm_retry_by_reference ON llm_retry_reference(kind,record_row_id);

CREATE TABLE section_rebuild (
    section_row_id INTEGER PRIMARY KEY REFERENCES section(row_id)
) STRICT;

CREATE TABLE llm_failure (
    stage TEXT NOT NULL CHECK (stage IN ('plan', 'contents', 'entity')),
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    target_key BLOB NOT NULL CHECK (length(target_key) = 32),
    reason TEXT NOT NULL CHECK (reason IN ('INPUT_TOO_LARGE', 'INVALID_RESPONSE', 'INPUT_REJECTED')),
    PRIMARY KEY (stage, scope_id, target_key)
) STRICT, WITHOUT ROWID;

CREATE TABLE llm_judgment_round (
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    stage TEXT NOT NULL CHECK (stage = 'entity'),
    round INTEGER NOT NULL CHECK (round >= 1),
    PRIMARY KEY (scope_id, stage)
) STRICT, WITHOUT ROWID;

CREATE TABLE claim_vector (
    target_id BLOB NOT NULL REFERENCES vector_target(target_id),
    claim_row_id INTEGER NOT NULL REFERENCES claim(row_id),
    chunk_index INTEGER NOT NULL CHECK (chunk_index >= 0),
    start_char INTEGER NOT NULL CHECK (start_char >= 0),
    end_char INTEGER NOT NULL CHECK (end_char > start_char),
    embedding BLOB NOT NULL CHECK (length(embedding) > 0 AND length(embedding) % 4 = 0),
    PRIMARY KEY (target_id, claim_row_id, chunk_index)
) STRICT;

CREATE TABLE entity_alias_vector (
    target_id BLOB NOT NULL REFERENCES vector_target(target_id),
    alias_row_id INTEGER NOT NULL REFERENCES entity_alias(row_id),
    chunk_index INTEGER NOT NULL CHECK (chunk_index >= 0),
    start_char INTEGER NOT NULL CHECK (start_char >= 0),
    end_char INTEGER NOT NULL CHECK (end_char > start_char),
    embedding BLOB NOT NULL CHECK (length(embedding) > 0 AND length(embedding) % 4 = 0),
    PRIMARY KEY (target_id, alias_row_id, chunk_index)
) STRICT;

CREATE TABLE entity_vector (
    target_id BLOB NOT NULL REFERENCES vector_target(target_id),
    entity_row_id INTEGER NOT NULL REFERENCES entity(row_id),
    field TEXT NOT NULL CHECK (field IN ('name', 'description')),
    chunk_index INTEGER NOT NULL CHECK (chunk_index >= 0),
    start_char INTEGER NOT NULL CHECK (start_char >= 0),
    end_char INTEGER NOT NULL CHECK (end_char > start_char),
    embedding BLOB NOT NULL CHECK (length(embedding) > 0 AND length(embedding) % 4 = 0),
    PRIMARY KEY (target_id, entity_row_id, field, chunk_index)
) STRICT;

CREATE TABLE claim_vector_failure (
    target_id BLOB NOT NULL REFERENCES vector_target(target_id),
    claim_row_id INTEGER NOT NULL REFERENCES claim(row_id),
    reason TEXT NOT NULL CHECK (reason IN ('VECTOR_REJECTED', 'VECTOR_INPUT_REJECTED')),
    PRIMARY KEY (target_id, claim_row_id)
) STRICT, WITHOUT ROWID;

CREATE TABLE entity_alias_vector_failure (
    target_id BLOB NOT NULL REFERENCES vector_target(target_id),
    alias_row_id INTEGER NOT NULL REFERENCES entity_alias(row_id),
    reason TEXT NOT NULL CHECK (reason IN ('VECTOR_REJECTED', 'VECTOR_INPUT_REJECTED')),
    PRIMARY KEY (target_id, alias_row_id)
) STRICT, WITHOUT ROWID;

CREATE TABLE entity_vector_failure (
    target_id BLOB NOT NULL REFERENCES vector_target(target_id),
    entity_row_id INTEGER NOT NULL REFERENCES entity(row_id),
    field TEXT NOT NULL CHECK (field IN ('name', 'description')),
    reason TEXT NOT NULL CHECK (reason IN ('VECTOR_REJECTED', 'VECTOR_INPUT_REJECTED')),
    PRIMARY KEY (target_id, entity_row_id, field)
) STRICT, WITHOUT ROWID;

CREATE INDEX llm_failure_by_scope ON llm_failure(scope_id);
CREATE INDEX claim_vector_by_claim ON claim_vector(claim_row_id);
CREATE INDEX entity_vector_by_entity ON entity_vector(entity_row_id);
CREATE INDEX claim_vector_failure_by_claim ON claim_vector_failure(claim_row_id);
CREATE INDEX entity_vector_failure_by_entity ON entity_vector_failure(entity_row_id);
CREATE INDEX entity_alias_vector_by_alias ON entity_alias_vector(alias_row_id);
CREATE INDEX entity_alias_vector_failure_by_alias ON entity_alias_vector_failure(alias_row_id);

CREATE TABLE knowledge_text (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL CHECK (kind IN ('claim', 'topic_title', 'entity_name',
        'entity_description', 'entity_alias', 'profile_name')),
    record_row_id INTEGER NOT NULL,
    UNIQUE (kind, record_row_id)
) STRICT;

CREATE VIRTUAL TABLE knowledge_fts USING fts5(terms, tokenize = 'unicode61');
INSERT INTO knowledge_fts(knowledge_fts, rank) VALUES ('secure-delete', 1);

CREATE TRIGGER llm_request_release_input AFTER UPDATE OF status ON llm_request
WHEN NEW.status <> 'active' BEGIN
    DELETE FROM llm_request_input WHERE request_id=NEW.request_id;
END;
