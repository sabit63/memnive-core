CREATE TABLE memory_input (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    input_id BLOB NOT NULL UNIQUE CHECK (length(input_id) = 16),
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    speaker TEXT CHECK (speaker IS NULL OR (length(speaker) BETWEEN 1 AND 128
        AND instr(CAST(speaker AS BLOB), x'00') = 0)),
    body TEXT NOT NULL CHECK (length(body) BETWEEN 1 AND 1048576
        AND instr(CAST(body AS BLOB), x'00') = 0),
    occurred_at INTEGER CHECK (occurred_at IS NULL OR occurred_at >= 0),
    saved_at INTEGER NOT NULL CHECK (saved_at >= 0),
    saved_time_zone TEXT NOT NULL CHECK (length(saved_time_zone) BETWEEN 1 AND 64),
    source_tag TEXT CHECK (source_tag IS NULL OR (length(source_tag) BETWEEN 1 AND 500
        AND instr(CAST(source_tag AS BLOB), x'00') = 0)),
    conversation_id BLOB CHECK (conversation_id IS NULL OR length(conversation_id) = 16),
    dedupe_key BLOB CHECK (dedupe_key IS NULL OR length(dedupe_key) = 32),
    content_hash BLOB CHECK (content_hash IS NULL OR length(content_hash) = 32),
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
    PRIMARY KEY (target_id, input_row_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX memory_input_by_time
    ON memory_input(scope_id, coalesce(occurred_at, saved_at), row_id);
CREATE INDEX memory_input_by_conversation
    ON memory_input(scope_id, conversation_id, coalesce(occurred_at, saved_at), row_id);
CREATE INDEX memory_vector_by_input ON memory_vector(input_row_id);
CREATE INDEX vector_failure_by_input ON vector_failure(input_row_id);

CREATE TABLE scope (
    scope_id BLOB PRIMARY KEY CHECK (length(scope_id) = 16),
    kind TEXT NOT NULL CHECK (kind IN ('global', 'project')),
    name TEXT UNIQUE CHECK (name IS NULL OR length(name) BETWEEN 1 AND 64),
    created_at INTEGER NOT NULL CHECK (created_at >= 0)
) STRICT, WITHOUT ROWID;

CREATE UNIQUE INDEX scope_single_global ON scope(kind) WHERE kind = 'global';

CREATE TABLE scope_alias (
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    kind TEXT NOT NULL CHECK (kind IN
        ('project_path', 'git_remote', 'display_name', 'import_label')),
    value TEXT NOT NULL CHECK (length(value) BETWEEN 1 AND 4096),
    PRIMARY KEY (kind, value)
) STRICT, WITHOUT ROWID;

CREATE INDEX scope_alias_by_scope ON scope_alias(scope_id);

CREATE TABLE core_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    last_write_at INTEGER NOT NULL CHECK (last_write_at >= 0),
    restore_id BLOB NOT NULL CHECK (length(restore_id) = 16)
) STRICT;
INSERT INTO core_state VALUES (1, 0, randomblob(16));

CREATE TABLE llm_usage (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    call_id BLOB NOT NULL UNIQUE CHECK (length(call_id) = 16),
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    stage TEXT NOT NULL CHECK (stage IN ('plan', 'contents', 'entity', 'claim')),
    target_key BLOB NOT NULL CHECK (length(target_key) = 32),
    provider_id TEXT NOT NULL CHECK (length(provider_id) BETWEEN 1 AND 256),
    model_id TEXT NOT NULL CHECK (length(model_id) BETWEEN 1 AND 256),
    started_at INTEGER NOT NULL CHECK (started_at >= 0),
    duration_ms INTEGER NOT NULL CHECK (duration_ms >= 0),
    result TEXT NOT NULL CHECK (result IN ('completed', 'failed')),
    failure_reason TEXT CHECK (failure_reason IS NULL
        OR length(failure_reason) BETWEEN 1 AND 64),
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
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    claim_id BLOB NOT NULL UNIQUE CHECK (length(claim_id) = 16),
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    group_id BLOB NOT NULL CHECK (length(group_id) = 16),
    section_row_id INTEGER REFERENCES section(row_id),
    text TEXT NOT NULL CHECK (length(CAST(text AS BLOB)) BETWEEN 1 AND 16384),
    position TEXT CHECK (position IN ('asserted', 'proposed', 'planned',
        'approved', 'performed', 'withdrawn', 'unconfirmed')),
    known_from INTEGER CHECK (known_from IS NULL OR known_from >= 0),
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
    value TEXT,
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
    title TEXT NOT NULL CHECK (length(title) BETWEEN 1 AND 512),
    category TEXT NOT NULL CHECK (category IN ('episodic', 'semantic', 'procedural')),
    known_from INTEGER CHECK (known_from IS NULL OR known_from >= 0)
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
    name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 512),
    name_key TEXT NOT NULL,
    description TEXT CHECK (description IS NULL
        OR length(CAST(description AS BLOB)) BETWEEN 1 AND 16384),
    known_from INTEGER CHECK (known_from IS NULL OR known_from >= 0)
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
    stage TEXT NOT NULL CHECK (stage IN ('plan', 'contents', 'entity', 'claim')),
    prompt_fingerprint BLOB NOT NULL CHECK (length(prompt_fingerprint) = 32),
    generator_id BLOB NOT NULL CHECK (length(generator_id) = 32),
    UNIQUE (stage, prompt_fingerprint, generator_id)
) STRICT;

CREATE TABLE extraction_origin (
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    group_id BLOB NOT NULL CHECK (length(group_id) = 16),
    origin_row_id INTEGER NOT NULL REFERENCES llm_origin(row_id),
    PRIMARY KEY (scope_id, group_id, origin_row_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX extraction_origin_by_origin ON extraction_origin(origin_row_id, scope_id, group_id);

CREATE TABLE claim_judgment (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    source_claim_row_id INTEGER NOT NULL REFERENCES claim(row_id),
    candidate_claim_row_id INTEGER NOT NULL REFERENCES claim(row_id),
    decision TEXT NOT NULL CHECK (decision IN
        ('corrects', 'withdraws', 'outside', 'indeterminate')),
    origin_row_id INTEGER NOT NULL REFERENCES llm_origin(row_id),
    known_from INTEGER NOT NULL CHECK (known_from >= 0),
    known_to INTEGER CHECK (known_to IS NULL OR known_to >= known_from),
    CHECK (source_claim_row_id <> candidate_claim_row_id)
) STRICT;

CREATE UNIQUE INDEX claim_judgment_current
    ON claim_judgment(source_claim_row_id, candidate_claim_row_id) WHERE known_to IS NULL;
CREATE INDEX claim_judgment_by_source ON claim_judgment(source_claim_row_id);
CREATE INDEX claim_judgment_by_candidate ON claim_judgment(candidate_claim_row_id);
-- llm_origin rows are never deleted, so the origin_row_id foreign key needs no child index.

CREATE TABLE claim_candidate (
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    source_claim_row_id INTEGER NOT NULL REFERENCES claim(row_id),
    candidate_claim_row_id INTEGER NOT NULL REFERENCES claim(row_id),
    judged_mark BLOB CHECK (judged_mark IS NULL OR length(judged_mark) = 32),
    PRIMARY KEY (source_claim_row_id, candidate_claim_row_id),
    CHECK (source_claim_row_id <> candidate_claim_row_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX claim_candidate_by_candidate ON claim_candidate(candidate_claim_row_id);
CREATE INDEX claim_candidate_by_mark
    ON claim_candidate(scope_id, judged_mark, source_claim_row_id);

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
    name TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 512),
    name_key TEXT NOT NULL,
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

CREATE TABLE extraction_draft (
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    group_id BLOB NOT NULL CHECK (length(group_id) = 16),
    draft_id BLOB NOT NULL UNIQUE CHECK (length(draft_id) = 16),
    revision INTEGER NOT NULL CHECK (revision >= 1),
    max_input_row_id INTEGER NOT NULL CHECK (max_input_row_id >= 1),
    read_input_row_id INTEGER REFERENCES memory_input(row_id),
    read_char INTEGER CHECK (read_char >= 0),
    read_complete INTEGER NOT NULL CHECK (read_complete IN (0, 1)),
    organized_claim_row_id INTEGER REFERENCES claim(row_id),
    PRIMARY KEY (scope_id, group_id)
) STRICT, WITHOUT ROWID;

CREATE TABLE section_rebuild (
    section_row_id INTEGER PRIMARY KEY REFERENCES section(row_id)
) STRICT;

CREATE TABLE llm_failure (
    stage TEXT NOT NULL CHECK (stage IN ('plan', 'contents', 'entity', 'claim')),
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    target_key BLOB NOT NULL CHECK (length(target_key) = 32),
    PRIMARY KEY (stage, scope_id, target_key)
) STRICT, WITHOUT ROWID;

CREATE TABLE llm_judgment_round (
    scope_id BLOB NOT NULL REFERENCES scope(scope_id),
    stage TEXT NOT NULL CHECK (stage IN ('entity', 'claim')),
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
    PRIMARY KEY (target_id, claim_row_id)
) STRICT, WITHOUT ROWID;

CREATE TABLE entity_vector_failure (
    target_id BLOB NOT NULL REFERENCES vector_target(target_id),
    entity_row_id INTEGER NOT NULL REFERENCES entity(row_id),
    field TEXT NOT NULL CHECK (field IN ('name', 'description')),
    PRIMARY KEY (target_id, entity_row_id, field)
) STRICT, WITHOUT ROWID;

CREATE INDEX llm_failure_by_scope ON llm_failure(scope_id);
CREATE INDEX claim_vector_by_claim ON claim_vector(claim_row_id);
CREATE INDEX entity_vector_by_entity ON entity_vector(entity_row_id);
CREATE INDEX claim_vector_failure_by_claim ON claim_vector_failure(claim_row_id);
CREATE INDEX entity_vector_failure_by_entity ON entity_vector_failure(entity_row_id);

CREATE TABLE knowledge_text (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL CHECK (kind IN ('claim', 'topic_title', 'entity_name',
        'entity_description', 'profile_name')),
    record_row_id INTEGER NOT NULL,
    UNIQUE (kind, record_row_id)
) STRICT;

CREATE VIRTUAL TABLE knowledge_fts USING fts5(terms, tokenize = 'unicode61');
INSERT INTO knowledge_fts(knowledge_fts, rank) VALUES ('secure-delete', 1);
