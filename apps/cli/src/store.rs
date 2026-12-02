//! The local metrics store: one `SQLite` database, on by default, holding
//! request metadata and nothing else.
//!
//! Created on first start, written on every exchange, and — the
//! part that matters — **structurally unable to hold content**: every column
//! is drawn from `token-station-metrics`' `RequestRecord`, whose fields are
//! numbers, closed enums, or operator-configured names. There is no column a
//! prompt could go into. The integration tests dump the raw database file and
//! assert a canary that was present in the request body never reached disk.
//!
//! This is also the ledger the reconciliation command (C3#1) diffs against
//! platform bills, which is why writes happen even for failed exchanges: an
//! upstream that billed a request the client thinks failed is exactly the
//! discrepancy worth finding.

use std::path::Path;
use std::sync::Mutex;

use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Row, Transaction, named_params, types::Type,
};
use token_station_metrics::{
    AttemptRecord, ClassifierInputDiagnostic, ClassifierInputHandling, ClassifierInputReason,
    ClassifierKind, ConversionOutcome, ConversionReasonCode, ConversionReasonDetail,
    ConversionRecord, ConversionStage, CostKind, DecisionRecord, ProviderCallEngine,
    QuotaDecisionSnapshot, ReceiptView, RecordedDecidedBy, Recorder, RequestPathKind,
    RequestRecord, RoutingRecord, SCHEMA_VERSION, UsageSemantics,
};
use token_station_protocol::{ErrorCode, HintKind, StreamOutcome, Usage};
use token_station_router_core::RequestFeatures;

/// One forward, idempotent step from schema `to - 1` to schema `to`.
struct Migration {
    to: u32,
    sql: &'static str,
}

/// Read-only compatibility result used by recovery surfaces before the data
/// plane is allowed to open or migrate the metrics store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SchemaCompatibility {
    Missing,
    Current { version: u32 },
    Older { found: u32, supported: u32 },
    Newer { found: u32, supported: u32 },
}

/// Inspects only `PRAGMA user_version` through a read-only `SQLite` connection.
/// It never creates or migrates the store.
///
/// # Errors
///
/// Returns an error when an existing store cannot be opened read-only or its
/// schema version cannot be read.
pub fn inspect_schema(path: &Path) -> Result<SchemaCompatibility, String> {
    if !path.exists() {
        return Ok(SchemaCompatibility::Missing);
    }
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("metrics store `{}`: {error}", path.display()))?;
    let found: u32 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|error| format!("metrics store version: {error}"))?;
    Ok(match found.cmp(&SCHEMA_VERSION) {
        std::cmp::Ordering::Less => SchemaCompatibility::Older {
            found,
            supported: SCHEMA_VERSION,
        },
        std::cmp::Ordering::Equal => SchemaCompatibility::Current { version: found },
        std::cmp::Ordering::Greater => SchemaCompatibility::Newer {
            found,
            supported: SCHEMA_VERSION,
        },
    })
}

/// Creates a consistent `SQLite` snapshot without interpreting or migrating the
/// source schema. This remains usable for a database written by a newer build.
///
/// # Errors
///
/// Returns an error when the source cannot be opened read-only or `SQLite`'s
/// online backup cannot write the destination.
pub fn snapshot_database(source: &Path, destination: &Path) -> Result<(), String> {
    let connection = Connection::open_with_flags(
        source,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("metrics store `{}`: {error}", source.display()))?;
    // Protect the empty destination before SQLite writes the first private byte.
    token_station_private_fs::create_private_file(destination, b"").map_err(|error| {
        format!(
            "private metrics snapshot `{}`: {error}",
            destination.display()
        )
    })?;
    connection
        .backup(rusqlite::MAIN_DB, destination, None)
        .map_err(|error| {
            format!(
                "metrics snapshot `{}` -> `{}`: {error}",
                source.display(),
                destination.display()
            )
        })
}

/// The ordered migration registry. An older store is brought up to
/// [`SCHEMA_VERSION`] by applying every migration whose `to` it has not yet
/// reached — never by re-creating the whole store and losing rows. Each step
/// runs in its own transaction and stamps `user_version` only on commit, so an
/// interrupted additive or table-rebuild migration resumes from the prior
/// version rather than observing a partial schema.
const MIGRATIONS: &[Migration] = &[
    Migration {
        // v1 → v2: the stable accounting id (see B-6). Existing rows keep the
        // empty default, which the partial unique index exempts.
        to: 2,
        sql: "
            ALTER TABLE requests ADD COLUMN request_id TEXT NOT NULL DEFAULT '';
            CREATE UNIQUE INDEX IF NOT EXISTS requests_request_id
                ON requests (request_id) WHERE request_id <> '';
        ",
    },
    Migration {
        // v2 → v3: the price table version a cost was computed under. NULL on
        // existing rows means their cost predates versioned pricing.
        to: 3,
        sql: "ALTER TABLE requests ADD COLUMN price_version INTEGER;",
    },
    Migration {
        // v3 -> v4: the normalized request receipt. Existing flat rows remain
        // readable and deliberately receive no invented child events.
        to: 4,
        sql: "
            ALTER TABLE requests ADD COLUMN agent_id TEXT;
            ALTER TABLE requests ADD COLUMN running_revision INTEGER;
            ALTER TABLE requests ADD COLUMN cost_kind TEXT NOT NULL DEFAULT 'unknown'
                CHECK (cost_kind IN ('actual', 'estimated', 'unknown'));

            UPDATE requests
               SET cost_micros = NULL, price_version = NULL, cost_kind = 'unknown'
             WHERE cost_micros IS NULL OR cost_micros < 0 OR price_version IS NULL;
            UPDATE requests
               SET cost_kind = 'estimated'
             WHERE cost_micros >= 0 AND price_version IS NOT NULL;

            CREATE TABLE decisions (
                request_id TEXT PRIMARY KEY,
                upstream TEXT NOT NULL,
                model TEXT NOT NULL,
                pool TEXT NOT NULL,
                decision_kind TEXT NOT NULL
                    CHECK (decision_kind IN ('rule', 'hint', 'heuristic', 'default', 'exact_model')),
                rule_id TEXT,
                hint_kind TEXT,
                hint_value TEXT,
                heuristic_score INTEGER,
                heuristic_threshold INTEGER,
                fallbacks INTEGER NOT NULL,
                est_input_tokens INTEGER NOT NULL,
                message_count INTEGER NOT NULL,
                tool_count INTEGER NOT NULL,
                has_images INTEGER NOT NULL,
                requires_json_schema INTEGER NOT NULL,
                code_block_count INTEGER NOT NULL,
                requested_max_output_tokens INTEGER,
                hint_count INTEGER NOT NULL,
                reasoning_marker_count INTEGER NOT NULL,
                technical_term_count INTEGER NOT NULL,
                simple_indicator_count INTEGER NOT NULL,
                code_keyword_count INTEGER NOT NULL,
                math_term_count INTEGER NOT NULL,
                creative_term_count INTEGER NOT NULL,
                multi_step_signal INTEGER NOT NULL,
                question_count INTEGER NOT NULL,
                system_format_hint INTEGER NOT NULL
            );

            CREATE TABLE attempts (
                request_id TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                upstream TEXT NOT NULL,
                model TEXT NOT NULL,
                latency_ms INTEGER NOT NULL,
                http_status INTEGER,
                error_code TEXT,
                stream_outcome TEXT CHECK (
                    stream_outcome IS NULL OR stream_outcome IN (
                        'complete', 'failed_after_partial', 'failed_before_output', 'client_cancelled'
                    )
                ),
                fallback_allowed INTEGER NOT NULL,
                PRIMARY KEY (request_id, ordinal)
            );

            CREATE TABLE conversion_reports (
                request_id TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                stage TEXT NOT NULL CHECK (stage IN (
                    'inbound_normalize', 'provider_request', 'provider_response',
                    'outbound_render', 'stream_translate'
                )),
                source_protocol TEXT NOT NULL,
                target_protocol TEXT NOT NULL,
                succeeded INTEGER NOT NULL,
                error_code TEXT,
                PRIMARY KEY (request_id, ordinal)
            );
        ",
    },
    Migration {
        // v4 -> v5: difficulty tokens that exclude the system prompt, split out
        // from the whole-request est_input_tokens so scoring reflects the user's
        // turn, not the agent's harness. Legacy rows default to 0 (no split
        // recorded); their est_input_tokens still stands as the whole-request
        // figure.
        to: 5,
        sql: "ALTER TABLE decisions ADD COLUMN conversation_tokens INTEGER NOT NULL DEFAULT 0;",
    },
    Migration {
        // v5 -> v6: admit the `quota` decision kind. A CHECK constraint cannot be
        // altered in place, so the table is rebuilt with the widened check and
        // its rows copied over. The copy names every column explicitly (not
        // `SELECT *`): `conversation_tokens` was appended by an `ALTER` in v5, so
        // in a database migrated up it is the last column, not the middle one the
        // fresh schema declares — a positional copy would shift every column.
        to: 6,
        sql: "
            DROP TABLE IF EXISTS decisions_v6;
            CREATE TABLE decisions_v6 (
                request_id TEXT PRIMARY KEY,
                upstream TEXT NOT NULL,
                model TEXT NOT NULL,
                pool TEXT NOT NULL,
                decision_kind TEXT NOT NULL
                    CHECK (decision_kind IN ('rule', 'hint', 'heuristic', 'default', 'exact_model', 'quota')),
                rule_id TEXT,
                hint_kind TEXT,
                hint_value TEXT,
                heuristic_score INTEGER,
                heuristic_threshold INTEGER,
                fallbacks INTEGER NOT NULL,
                est_input_tokens INTEGER NOT NULL,
                conversation_tokens INTEGER NOT NULL DEFAULT 0,
                message_count INTEGER NOT NULL,
                tool_count INTEGER NOT NULL,
                has_images INTEGER NOT NULL,
                requires_json_schema INTEGER NOT NULL,
                code_block_count INTEGER NOT NULL,
                requested_max_output_tokens INTEGER,
                hint_count INTEGER NOT NULL,
                reasoning_marker_count INTEGER NOT NULL,
                technical_term_count INTEGER NOT NULL,
                simple_indicator_count INTEGER NOT NULL,
                code_keyword_count INTEGER NOT NULL,
                math_term_count INTEGER NOT NULL,
                creative_term_count INTEGER NOT NULL,
                multi_step_signal INTEGER NOT NULL,
                question_count INTEGER NOT NULL,
                system_format_hint INTEGER NOT NULL
            );
            INSERT INTO decisions_v6 (
                request_id, upstream, model, pool, decision_kind, rule_id, hint_kind,
                hint_value, heuristic_score, heuristic_threshold, fallbacks,
                est_input_tokens, conversation_tokens, message_count, tool_count, has_images,
                requires_json_schema, code_block_count, requested_max_output_tokens, hint_count,
                reasoning_marker_count, technical_term_count, simple_indicator_count,
                code_keyword_count, math_term_count, creative_term_count, multi_step_signal,
                question_count, system_format_hint
            )
            SELECT
                request_id, upstream, model, pool, decision_kind, rule_id, hint_kind,
                hint_value, heuristic_score, heuristic_threshold, fallbacks,
                est_input_tokens, conversation_tokens, message_count, tool_count, has_images,
                requires_json_schema, code_block_count, requested_max_output_tokens, hint_count,
                reasoning_marker_count, technical_term_count, simple_indicator_count,
                code_keyword_count, math_term_count, creative_term_count, multi_step_signal,
                question_count, system_format_hint
            FROM decisions;
            DROP TABLE decisions;
            ALTER TABLE decisions_v6 RENAME TO decisions;
        ",
    },
    Migration {
        to: 7,
        // The quota-first decision snapshot: five nullable columns, so an
        // ALTER (no table rebuild) is enough. NULL on every existing row and on
        // tiered routes.
        sql: "
            ALTER TABLE decisions ADD COLUMN quota_reset_ms INTEGER;
            ALTER TABLE decisions ADD COLUMN quota_remaining_permille INTEGER;
            ALTER TABLE decisions ADD COLUMN quota_headroom_permille INTEGER;
            ALTER TABLE decisions ADD COLUMN quota_pressured INTEGER;
            ALTER TABLE decisions ADD COLUMN quota_exhausted INTEGER;
        ",
    },
    Migration {
        to: 8,
        // Content-free request diagnostics and conversion cancellation/reason
        // semantics. Existing rows retain unknown transport metadata, and
        // legacy conversion rows derive their outcome from `succeeded`.
        sql: "
            ALTER TABLE requests ADD COLUMN request_method TEXT;
            ALTER TABLE requests ADD COLUMN path_kind TEXT NOT NULL DEFAULT 'unknown'
                CHECK (path_kind IN (
                    'chat_completions', 'responses', 'messages',
                    'gemini_generate_content', 'models', 'embeddings', 'admin',
                    'unknown_agent_endpoint', 'unknown'
                ));
            ALTER TABLE conversion_reports ADD COLUMN outcome TEXT NOT NULL DEFAULT 'unknown'
                CHECK (outcome IN ('succeeded', 'failed', 'cancelled', 'unknown'));
            ALTER TABLE conversion_reports ADD COLUMN reason_code TEXT
                CHECK (reason_code IS NULL OR reason_code IN (
                    'unsupported_tool_type', 'provider_tool_unsupported',
                    'stateful_chaining', 'structured_output', 'reasoning_item',
                    'unsupported_media', 'invalid_json', 'invalid_protocol_shape',
                    'adapter_failure'
                ));
            ALTER TABLE conversion_reports ADD COLUMN reason_detail TEXT
                CHECK (reason_detail IS NULL OR reason_detail IN (
                    'local_shell', 'web_search', 'function_tool',
                    'previous_response_id', 'json_schema', 'reasoning', 'image',
                    'request_body', 'other_tool_type'
                ));
            UPDATE conversion_reports
               SET outcome = CASE WHEN succeeded THEN 'succeeded' ELSE 'failed' END
             WHERE outcome = 'unknown';
        ",
    },
    Migration {
        // v8 -> v9: the actual engine for each attempt. Existing rows predate
        // the distinction and remain explicitly unknown rather than guessed.
        to: 9,
        sql: "ALTER TABLE attempts ADD COLUMN provider_call_engine TEXT NOT NULL DEFAULT 'unknown'
                CHECK (provider_call_engine IN ('legacy', 'south_v1_buffered', 'unknown'));",
    },
    Migration {
        // v9 -> v10: widen the closed engine set. SQLite cannot alter a CHECK
        // constraint in place, so preserve every attempt through a named copy.
        to: 10,
        sql: "
            CREATE TABLE attempts_v10 (
                request_id TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                upstream TEXT NOT NULL,
                model TEXT NOT NULL,
                latency_ms INTEGER NOT NULL,
                http_status INTEGER,
                error_code TEXT,
                stream_outcome TEXT CHECK (
                    stream_outcome IS NULL OR stream_outcome IN (
                        'complete', 'failed_after_partial', 'failed_before_output', 'client_cancelled'
                    )
                ),
                provider_call_engine TEXT NOT NULL DEFAULT 'unknown'
                    CHECK (provider_call_engine IN (
                        'legacy', 'south_v1_buffered', 'south_v1_streaming', 'unknown'
                    )),
                fallback_allowed INTEGER NOT NULL,
                PRIMARY KEY (request_id, ordinal)
            );
            INSERT INTO attempts_v10 (
                request_id, ordinal, upstream, model, latency_ms, http_status,
                error_code, stream_outcome, provider_call_engine, fallback_allowed
            )
            SELECT
                request_id, ordinal, upstream, model, latency_ms, http_status,
                error_code, stream_outcome, provider_call_engine, fallback_allowed
            FROM attempts;
            DROP TABLE attempts;
            ALTER TABLE attempts_v10 RENAME TO attempts;
        ",
    },
    Migration {
        // v10 -> v11: why a South-eligible attempt ran on legacy. Existing
        // rows predate the South default and stay NULL rather than guessed.
        to: 11,
        sql: "ALTER TABLE attempts ADD COLUMN south_fallback_reason TEXT
                CHECK (south_fallback_reason IS NULL OR south_fallback_reason IN (
                    'configured_legacy', 'buffered_mode_cannot_stream', 'unauthenticated_upstream',
                    'no_provider_runtime', 'credential_resolver', 'provider_dialect',
                    'provider_package_unapproved', 'api_dialect', 'egress', 'streaming', 'method',
                    'auth', 'body', 'secret_source', 'response_metadata', 'headers'
                ));",
    },
    Migration {
        // v11 -> v12: `native` joins the engine catalogue. The check is a
        // closed set, so an attempt reporting an engine it does not list fails
        // the insert — and because the parent row shares that transaction, the
        // whole request disappears from metrics rather than losing one column.
        to: 12,
        sql: "
            CREATE TABLE attempts_v12 (
                request_id TEXT NOT NULL,
                ordinal INTEGER NOT NULL,
                upstream TEXT NOT NULL,
                model TEXT NOT NULL,
                latency_ms INTEGER NOT NULL,
                http_status INTEGER,
                error_code TEXT,
                stream_outcome TEXT CHECK (
                    stream_outcome IS NULL OR stream_outcome IN (
                        'complete', 'failed_after_partial', 'failed_before_output', 'client_cancelled'
                    )
                ),
                provider_call_engine TEXT NOT NULL DEFAULT 'unknown'
                    CHECK (provider_call_engine IN (
                        'legacy', 'south_v1_buffered', 'south_v1_streaming', 'native', 'unknown'
                    )),
                south_fallback_reason TEXT
                    CHECK (south_fallback_reason IS NULL OR south_fallback_reason IN (
                        'configured_legacy', 'buffered_mode_cannot_stream', 'unauthenticated_upstream',
                        'no_provider_runtime', 'credential_resolver', 'provider_dialect',
                        'provider_package_unapproved', 'api_dialect', 'egress', 'streaming', 'method',
                        'auth', 'body', 'secret_source', 'response_metadata', 'headers'
                    )),
                fallback_allowed INTEGER NOT NULL,
                PRIMARY KEY (request_id, ordinal)
            );
            INSERT INTO attempts_v12 (
                request_id, ordinal, upstream, model, latency_ms, http_status,
                error_code, stream_outcome, provider_call_engine, south_fallback_reason,
                fallback_allowed
            )
            SELECT
                request_id, ordinal, upstream, model, latency_ms, http_status,
                error_code, stream_outcome, provider_call_engine, south_fallback_reason,
                fallback_allowed
            FROM attempts;
            DROP TABLE attempts;
            ALTER TABLE attempts_v12 RENAME TO attempts;
        ",
    },
    Migration {
        // v12 -> v13: input-token meaning changed at the provider boundary.
        // Existing rows keep their bytes and are marked ambiguous instead of
        // being guessed into the new canonical inclusive contract.
        to: 13,
        sql: "ALTER TABLE requests ADD COLUMN usage_semantics TEXT NOT NULL
                DEFAULT 'provider_reported_v1'
                CHECK (usage_semantics IN ('provider_reported_v1', 'canonical_total_v2'));",
    },
    Migration {
        to: 14,
        sql: "ALTER TABLE requests ADD COLUMN usage_observation TEXT;",
    },
    Migration {
        // v14 -> v15: admit the classifier reason. Preserve every feature and
        // quota column through a named copy while widening the closed check.
        to: 15,
        sql: "
            DROP TABLE IF EXISTS decisions_v15;
            CREATE TABLE decisions_v15 (
                request_id TEXT PRIMARY KEY,
                upstream TEXT NOT NULL,
                model TEXT NOT NULL,
                pool TEXT NOT NULL,
                decision_kind TEXT NOT NULL
                    CHECK (decision_kind IN ('rule', 'hint', 'classifier', 'heuristic', 'default', 'exact_model', 'quota')),
                rule_id TEXT,
                hint_kind TEXT,
                hint_value TEXT,
                heuristic_score INTEGER,
                heuristic_threshold INTEGER,
                fallbacks INTEGER NOT NULL,
                est_input_tokens INTEGER NOT NULL,
                conversation_tokens INTEGER NOT NULL DEFAULT 0,
                message_count INTEGER NOT NULL,
                tool_count INTEGER NOT NULL,
                has_images INTEGER NOT NULL,
                requires_json_schema INTEGER NOT NULL,
                code_block_count INTEGER NOT NULL,
                requested_max_output_tokens INTEGER,
                hint_count INTEGER NOT NULL,
                reasoning_marker_count INTEGER NOT NULL,
                technical_term_count INTEGER NOT NULL,
                simple_indicator_count INTEGER NOT NULL,
                code_keyword_count INTEGER NOT NULL,
                math_term_count INTEGER NOT NULL,
                creative_term_count INTEGER NOT NULL,
                multi_step_signal INTEGER NOT NULL,
                question_count INTEGER NOT NULL,
                system_format_hint INTEGER NOT NULL,
                quota_reset_ms INTEGER,
                quota_remaining_permille INTEGER,
                quota_headroom_permille INTEGER,
                quota_pressured INTEGER,
                quota_exhausted INTEGER
            );
            INSERT INTO decisions_v15 (
                request_id, upstream, model, pool, decision_kind, rule_id, hint_kind,
                hint_value, heuristic_score, heuristic_threshold, fallbacks,
                est_input_tokens, conversation_tokens, message_count, tool_count, has_images,
                requires_json_schema, code_block_count, requested_max_output_tokens, hint_count,
                reasoning_marker_count, technical_term_count, simple_indicator_count,
                code_keyword_count, math_term_count, creative_term_count, multi_step_signal,
                question_count, system_format_hint, quota_reset_ms, quota_remaining_permille,
                quota_headroom_permille, quota_pressured, quota_exhausted
            )
            SELECT
                request_id, upstream, model, pool, decision_kind, rule_id, hint_kind,
                hint_value, heuristic_score, heuristic_threshold, fallbacks,
                est_input_tokens, conversation_tokens, message_count, tool_count, has_images,
                requires_json_schema, code_block_count, requested_max_output_tokens, hint_count,
                reasoning_marker_count, technical_term_count, simple_indicator_count,
                code_keyword_count, math_term_count, creative_term_count, multi_step_signal,
                question_count, system_format_hint, quota_reset_ms, quota_remaining_permille,
                quota_headroom_permille, quota_pressured, quota_exhausted
            FROM decisions;
            DROP TABLE decisions;
            ALTER TABLE decisions_v15 RENAME TO decisions;
        ",
    },
    Migration {
        // v15 -> v16: one optional content-free input diagnostic per request.
        // Historical requests have no row. Their input handling stays unknown.
        to: 16,
        sql: "CREATE TABLE classifier_inputs (
            request_id TEXT PRIMARY KEY,
            classifier TEXT NOT NULL CHECK (classifier IN ('scx', 'jev')),
            handling TEXT NOT NULL CHECK (handling IN ('full', 'reduced', 'skipped')),
            reason TEXT CHECK (reason IS NULL OR reason IN ('byte_limit', 'token_limit'))
        );",
    },
    Migration {
        to: 17,
        sql: "ALTER TABLE decisions ADD COLUMN task_tokens INTEGER;
              ALTER TABLE decisions ADD COLUMN task_code_block_count INTEGER;
              ALTER TABLE decisions ADD COLUMN task_message_count INTEGER;",
    },
    Migration {
        to: 18,
        sql: "ALTER TABLE requests ADD COLUMN subscription_billing INTEGER NOT NULL DEFAULT 0
                CHECK (subscription_billing IN (0, 1));",
    },
    Migration {
        // v18 -> v19: preserve all attempts while admitting one explicit RPC transport reason.
        to: 19,
        sql: "
CREATE TABLE attempts_v19 (
    request_id TEXT NOT NULL,
    ordinal INTEGER NOT NULL,
    upstream TEXT NOT NULL,
    model TEXT NOT NULL,
    latency_ms INTEGER NOT NULL,
    http_status INTEGER,
    error_code TEXT,
    stream_outcome TEXT CHECK (
        stream_outcome IS NULL OR stream_outcome IN (
            'complete', 'failed_after_partial', 'failed_before_output', 'client_cancelled'
        )
    ),
    provider_call_engine TEXT NOT NULL DEFAULT 'unknown'
        CHECK (provider_call_engine IN (
            'legacy', 'south_v1_buffered', 'south_v1_streaming', 'native', 'unknown'
        )),
    south_fallback_reason TEXT
        CHECK (south_fallback_reason IS NULL OR south_fallback_reason IN (
            'configured_legacy', 'buffered_mode_cannot_stream', 'unauthenticated_upstream',
            'no_provider_runtime', 'credential_resolver', 'provider_dialect',
            'provider_package_unapproved', 'api_dialect', 'egress', 'streaming', 'method',
            'auth', 'body', 'secret_source', 'response_metadata', 'headers', 'root_rpc_path'
        )),
    fallback_allowed INTEGER NOT NULL,
    PRIMARY KEY (request_id, ordinal)
);
            INSERT INTO attempts_v19 SELECT * FROM attempts;
            DROP TABLE attempts;
            ALTER TABLE attempts_v19 RENAME TO attempts;
        ",
    },

];

// Optional, additive metadata. A v19 reader or writer can keep using the
// receipt schema. A dashboard also accepts existing stores without this table.
const CLAUDE_CORRELATION_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS claude_message_correlation (
    request_id TEXT PRIMARY KEY,
    message_digest TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS claude_message_digest
    ON claude_message_correlation (message_digest);
";

/// One row per exchange, flattened from `RequestRecord`.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS requests (
    id                  INTEGER PRIMARY KEY,
    request_id          TEXT    NOT NULL DEFAULT '',
    agent_id            TEXT,
    running_revision    INTEGER,
    started_at_ms       INTEGER NOT NULL,
    latency_ms          INTEGER NOT NULL,
    protocol            TEXT    NOT NULL,
    requested_model     TEXT    NOT NULL,
    stream              INTEGER NOT NULL,
    status              INTEGER NOT NULL,
    error_code          TEXT,
    attempts            INTEGER NOT NULL,
    -- routing (NULL row-wise when the request failed before a decision)
    upstream            TEXT,
    model               TEXT,
    pool                TEXT,
    tier                TEXT,
    rule_id             TEXT,
    hint_kind           TEXT,
    hint_value          TEXT,
    heuristic_score     INTEGER,
    heuristic_threshold INTEGER,
    fallbacks           INTEGER,
    -- features (isomorphic to router-core's RequestFeatures)
    est_input_tokens    INTEGER,
    message_count       INTEGER,
    tool_count          INTEGER,
    has_images          INTEGER,
    requires_json_schema INTEGER,
    code_block_count    INTEGER,
    requested_max_output_tokens INTEGER,
    hint_count          INTEGER,
    -- usage (the protocol::Usage vocabulary; NULL means unreported, not zero)
    input_tokens        INTEGER,
    output_tokens       INTEGER,
    cache_read_tokens   INTEGER,
    cache_write_tokens  INTEGER,
    reasoning_tokens    INTEGER,
    usage_observation   TEXT,
    usage_semantics     TEXT NOT NULL DEFAULT 'canonical_total_v2'
        CHECK (usage_semantics IN ('provider_reported_v1', 'canonical_total_v2')),
    subscription_billing INTEGER NOT NULL DEFAULT 0 CHECK (subscription_billing IN (0, 1)),
    -- micro-units; NULL when the model has no price (unknown, not zero)
    cost_micros         INTEGER,
    -- actual/estimated/unknown; unknown never carries a numeric cost
    cost_kind           TEXT NOT NULL DEFAULT 'unknown'
        CHECK (cost_kind IN ('actual', 'estimated', 'unknown')),
    -- the price table version cost_micros was computed under (NULL if unpriced)
    price_version       INTEGER,
    request_method      TEXT,
    path_kind           TEXT NOT NULL DEFAULT 'unknown'
        CHECK (path_kind IN (
            'chat_completions', 'responses', 'messages',
            'gemini_generate_content', 'models', 'embeddings', 'admin',
            'unknown_agent_endpoint', 'unknown'
        ))
);
CREATE INDEX IF NOT EXISTS requests_started_at ON requests (started_at_ms);
-- A stable accounting id is unique: writing the same request twice (a derived
-- table rebuild) is idempotent. Empty ids (legacy rows) are exempt.
CREATE UNIQUE INDEX IF NOT EXISTS requests_request_id
    ON requests (request_id) WHERE request_id <> '';

CREATE TABLE IF NOT EXISTS classifier_inputs (
    request_id TEXT PRIMARY KEY,
    classifier TEXT NOT NULL CHECK (classifier IN ('scx', 'jev')),
    handling TEXT NOT NULL CHECK (handling IN ('full', 'reduced', 'skipped')),
    reason TEXT CHECK (reason IS NULL OR reason IN ('byte_limit', 'token_limit'))
);

CREATE TABLE IF NOT EXISTS decisions (
    request_id TEXT PRIMARY KEY,
    upstream TEXT NOT NULL,
    model TEXT NOT NULL,
    pool TEXT NOT NULL,
    decision_kind TEXT NOT NULL
        CHECK (decision_kind IN ('rule', 'hint', 'classifier', 'heuristic', 'default', 'exact_model', 'quota')),
    rule_id TEXT,
    hint_kind TEXT,
    hint_value TEXT,
    heuristic_score INTEGER,
    heuristic_threshold INTEGER,
    fallbacks INTEGER NOT NULL,
    est_input_tokens INTEGER NOT NULL,
    conversation_tokens INTEGER NOT NULL DEFAULT 0,
    task_tokens INTEGER,
    task_code_block_count INTEGER,
    task_message_count INTEGER,
    message_count INTEGER NOT NULL,
    tool_count INTEGER NOT NULL,
    has_images INTEGER NOT NULL,
    requires_json_schema INTEGER NOT NULL,
    code_block_count INTEGER NOT NULL,
    requested_max_output_tokens INTEGER,
    hint_count INTEGER NOT NULL,
    reasoning_marker_count INTEGER NOT NULL,
    technical_term_count INTEGER NOT NULL,
    simple_indicator_count INTEGER NOT NULL,
    code_keyword_count INTEGER NOT NULL,
    math_term_count INTEGER NOT NULL,
    creative_term_count INTEGER NOT NULL,
    multi_step_signal INTEGER NOT NULL,
    question_count INTEGER NOT NULL,
    system_format_hint INTEGER NOT NULL,
    -- quota-first decision snapshot (NULL for tiered routes)
    quota_reset_ms INTEGER,
    quota_remaining_permille INTEGER,
    quota_headroom_permille INTEGER,
    quota_pressured INTEGER,
    quota_exhausted INTEGER
);

CREATE TABLE IF NOT EXISTS attempts (
    request_id TEXT NOT NULL,
    ordinal INTEGER NOT NULL,
    upstream TEXT NOT NULL,
    model TEXT NOT NULL,
    latency_ms INTEGER NOT NULL,
    http_status INTEGER,
    error_code TEXT,
    stream_outcome TEXT CHECK (
        stream_outcome IS NULL OR stream_outcome IN (
            'complete', 'failed_after_partial', 'failed_before_output', 'client_cancelled'
        )
    ),
    provider_call_engine TEXT NOT NULL DEFAULT 'unknown'
        CHECK (provider_call_engine IN (
            'legacy', 'south_v1_buffered', 'south_v1_streaming', 'native', 'unknown'
        )),
    south_fallback_reason TEXT
        CHECK (south_fallback_reason IS NULL OR south_fallback_reason IN (
            'configured_legacy', 'buffered_mode_cannot_stream', 'unauthenticated_upstream',
            'no_provider_runtime', 'credential_resolver', 'provider_dialect',
            'provider_package_unapproved', 'api_dialect', 'egress', 'streaming', 'method',
            'auth', 'body', 'secret_source', 'response_metadata', 'headers', 'root_rpc_path'
        )),
    fallback_allowed INTEGER NOT NULL,
    PRIMARY KEY (request_id, ordinal)
);

CREATE TABLE IF NOT EXISTS conversion_reports (
    request_id TEXT NOT NULL,
    ordinal INTEGER NOT NULL,
    stage TEXT NOT NULL CHECK (stage IN (
        'inbound_normalize', 'provider_request', 'provider_response',
        'outbound_render', 'stream_translate'
    )),
    source_protocol TEXT NOT NULL,
    target_protocol TEXT NOT NULL,
    succeeded INTEGER NOT NULL,
    error_code TEXT,
    outcome TEXT NOT NULL DEFAULT 'unknown'
        CHECK (outcome IN ('succeeded', 'failed', 'cancelled', 'unknown')),
    reason_code TEXT CHECK (reason_code IS NULL OR reason_code IN (
        'unsupported_tool_type', 'provider_tool_unsupported',
        'stateful_chaining', 'structured_output', 'reasoning_item',
        'unsupported_media', 'invalid_json', 'invalid_protocol_shape',
        'adapter_failure'
    )),
    reason_detail TEXT CHECK (reason_detail IS NULL OR reason_detail IN (
        'local_shell', 'web_search', 'function_tool',
        'previous_response_id', 'json_schema', 'reasoning', 'image',
        'request_body', 'other_tool_type'
    )),
    PRIMARY KEY (request_id, ordinal)
);
";

/// The SQLite-backed [`Recorder`].
pub struct SqliteStore {
    connection: Mutex<Connection>,
    // Drop the connection before releasing the cross-process lifecycle lease.
    _lifecycle: MetricsLifecycleLease,
}

pub(crate) struct MetricsLifecycleLease(std::fs::File);

impl Drop for MetricsLifecycleLease {
    fn drop(&mut self) {
        // A child between fork and exec can still hold a duplicate descriptor.
        // Release the lock now instead of waiting for all descriptors to close.
        let _ = self.0.unlock();
    }
}

/// Coordinates every CLI and desktop metrics writer with offline restore.
/// The stable sidecar must never be removed, including after the lock is released.
pub(crate) fn metrics_lifecycle_lock(
    path: &Path,
    exclusive: bool,
) -> Result<MetricsLifecycleLease, String> {
    let canonical = canonical_metrics_path(path, 0)
        .map_err(|error| format!("metrics database path `{}`: {error}", path.display()))?;
    let mut name = canonical
        .file_name()
        .ok_or("Metrics database path has no filename.")?
        .to_os_string();
    name.push(".lifecycle.lock");
    let lock_path = canonical.with_file_name(name);
    token_station_private_fs::create_private_file(&lock_path, b"")
        .map_err(|error| format!("metrics lifecycle lock: {error}"))?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|error| format!("metrics lifecycle lock: {error}"))?;
    let result = if exclusive {
        file.try_lock()
    } else {
        file.try_lock_shared()
    };
    result.map_err(|error| format!("Metrics database is in use or cannot be locked: {error}. Stop the running service before restore."))?;
    let lease = MetricsLifecycleLease(file);
    if canonical.exists() {
        token_station_private_fs::verify_single_link_file(&canonical)
            .map_err(|error| format!("Metrics database requires a single file path: {error}."))?;
    }
    Ok(lease)
}

fn canonical_metrics_path(path: &Path, links: usize) -> std::io::Result<std::path::PathBuf> {
    if links >= 40 {
        return Err(std::io::Error::other(
            "Metrics database path contains too many symbolic links.",
        ));
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            // Resolve even a dangling file link before SQLite creates its target.
            let target = std::fs::read_link(path)?;
            canonical_metrics_path(&parent.join(target), links + 1)
        }
        Ok(_) => std::fs::canonicalize(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if !parent.exists() {
                crate::private_fs::ensure_private_dir(parent)?;
            }
            Ok(std::fs::canonicalize(parent)?.join(
                path.file_name().ok_or_else(|| {
                    std::io::Error::other("Metrics database path has no filename.")
                })?,
            ))
        }
        Err(error) => Err(error),
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReceiptQuery {
    pub since_ms: Option<u64>,
    pub agent_id: Option<String>,
    pub upstream: Option<String>,
    pub model: Option<String>,
    /// `success`, `error`, or absent.
    pub status: Option<String>,
}

#[derive(Debug)]
pub struct ReceiptPage {
    pub items: Vec<ReceiptView>,
    pub total: u64,
}

fn wide(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn hint_kind_name(kind: HintKind) -> &'static str {
    match kind {
        HintKind::StepType => "step_type",
        HintKind::TaskType => "task_type",
        HintKind::Preference => "preference",
        HintKind::Capability => "capability",
    }
}

fn stream_outcome_name(outcome: StreamOutcome) -> &'static str {
    match outcome {
        StreamOutcome::Complete => "complete",
        StreamOutcome::FailedAfterPartial => "failed_after_partial",
        StreamOutcome::FailedBeforeOutput => "failed_before_output",
        StreamOutcome::ClientCancelled => "client_cancelled",
    }
}

/// Storage columns for the closed [`RecordedDecidedBy`] vocabulary. Values are either
/// configured identifiers or bounded numeric facts; no generic detail string
/// is introduced.
struct DecisionColumns {
    kind: &'static str,
    rule_id: Option<String>,
    hint_kind: Option<String>,
    hint_value: Option<String>,
    score: Option<u32>,
    threshold: Option<u32>,
}

fn decision_columns(decided_by: &RecordedDecidedBy) -> DecisionColumns {
    match decided_by {
        RecordedDecidedBy::Rule { rule } => DecisionColumns {
            kind: "rule",
            rule_id: Some(rule.clone()),
            hint_kind: None,
            hint_value: None,
            score: None,
            threshold: None,
        },
        RecordedDecidedBy::Hint { kind, value } => DecisionColumns {
            kind: "hint",
            rule_id: None,
            hint_kind: Some(hint_kind_name(*kind).to_owned()),
            hint_value: Some(value.clone()),
            score: None,
            threshold: None,
        },
        RecordedDecidedBy::Classifier => DecisionColumns {
            kind: "classifier",
            rule_id: None,
            hint_kind: None,
            hint_value: None,
            score: None,
            threshold: None,
        },
        RecordedDecidedBy::Heuristic {
            score,
            matched_band_at_least,
        } => DecisionColumns {
            kind: "heuristic",
            rule_id: None,
            hint_kind: None,
            hint_value: None,
            score: Some(*score),
            threshold: Some(*matched_band_at_least),
        },
        RecordedDecidedBy::Default => DecisionColumns {
            kind: "default",
            rule_id: None,
            hint_kind: None,
            hint_value: None,
            score: None,
            threshold: None,
        },
        RecordedDecidedBy::ExactModel { model } => DecisionColumns {
            kind: "exact_model",
            rule_id: Some(model.clone()),
            hint_kind: None,
            hint_value: None,
            score: None,
            threshold: None,
        },
        // Quota-first mode. The chosen account lives in the decision's own
        // columns; there is no tier-like sub-field to record. The `decisions`
        // table's `decision_kind` CHECK is widened to admit 'quota' in the
        // schema migration that ships with quota-first host wiring.
        RecordedDecidedBy::Quota => DecisionColumns {
            kind: "quota",
            rule_id: None,
            hint_kind: None,
            hint_value: None,
            score: None,
            threshold: None,
        },
    }
}

fn normalized_cost(record: &RequestRecord) -> (CostKind, Option<i64>, Option<u32>) {
    if record.subscription_billing {
        return (CostKind::Unknown, None, None);
    }
    match (record.cost_kind, record.cost_micros) {
        (CostKind::Actual, Some(cost)) if cost >= 0 => {
            (CostKind::Actual, Some(cost), record.price_version)
        }
        (CostKind::Estimated, Some(cost)) if cost >= 0 && record.price_version.is_some() => {
            (CostKind::Estimated, Some(cost), record.price_version)
        }
        _ => (CostKind::Unknown, None, None),
    }
}

impl SqliteStore {
    /// Reads one filtered page from the complete metadata-only Receipt ledger.
    ///
    /// # Errors
    ///
    /// Returns an operator-facing message when the query cannot be validated,
    /// opened, or decoded.
    pub fn receipt_page(
        path: &Path,
        query: &ReceiptQuery,
        limit: usize,
        offset: usize,
    ) -> Result<ReceiptPage, String> {
        if !matches!(query.status.as_deref(), None | Some("success" | "error")) {
            return Err("request receipt status must be `success` or `error`".to_owned());
        }
        if !path.exists() {
            return Ok(ReceiptPage {
                items: Vec::new(),
                total: 0,
            });
        }
        let store = Self::open(path)?;
        let connection = store
            .connection
            .lock()
            .map_err(|_| "request receipt store lock is poisoned".to_owned())?;
        let since_ms = query
            .since_ms
            .map(|value| i64::try_from(value).unwrap_or(i64::MAX));
        let where_sql = "
             WHERE (?1 IS NULL OR started_at_ms >= ?1)
               AND (?2 IS NULL OR agent_id = ?2)
               AND (?3 IS NULL OR upstream = ?3)
               AND (?4 IS NULL OR model = ?4)
               AND (
                    ?5 IS NULL
                    OR (?5 = 'success' AND status >= 200 AND status < 400 AND error_code IS NULL)
                    OR (?5 = 'error' AND status <> 499
                        AND (status < 200 OR status >= 400 OR error_code IS NOT NULL))
               )";
        let total = connection
            .query_row(
                &format!("SELECT COUNT(*) FROM requests {where_sql}"),
                rusqlite::params![
                    since_ms,
                    query.agent_id.as_deref(),
                    query.upstream.as_deref(),
                    query.model.as_deref(),
                    query.status.as_deref(),
                ],
                |row| row.get::<_, i64>(0),
            )
            .map(narrow)
            .map_err(|error| format!("request receipt count: {error}"))?;
        let bounded_limit = limit.clamp(1, 50);
        let mut statement = connection
            .prepare(&format!(
                "SELECT id, request_id, started_at_ms, latency_ms, protocol, requested_model,
                        stream, status, error_code, agent_id, running_revision,
                        upstream, model, pool, tier, rule_id, hint_kind, hint_value,
                        heuristic_score, heuristic_threshold, fallbacks,
                        est_input_tokens, message_count, tool_count, has_images,
                        requires_json_schema, code_block_count, requested_max_output_tokens,
                        hint_count, input_tokens, output_tokens, cache_read_tokens,
                        cache_write_tokens, reasoning_tokens, cost_kind, cost_micros, price_version,
                        attempts, request_method, path_kind, usage_semantics, usage_observation
                   FROM requests
                  {where_sql}
                  ORDER BY started_at_ms DESC, request_id DESC, id DESC
                  LIMIT ?6 OFFSET ?7"
            ))
            .map_err(|error| format!("request receipt page query: {error}"))?;
        let mut seeds = statement
            .query_map(
                rusqlite::params![
                    since_ms,
                    query.agent_id.as_deref(),
                    query.upstream.as_deref(),
                    query.model.as_deref(),
                    query.status.as_deref(),
                    i64::try_from(bounded_limit).unwrap_or(50),
                    i64::try_from(offset).unwrap_or(i64::MAX),
                ],
                receipt_seed,
            )
            .and_then(Iterator::collect::<Result<Vec<_>, _>>)
            .map_err(|error| format!("request receipt page decode: {error}"))?;
        drop(statement);
        for seed in &mut seeds {
            if seed.persisted_request_id.is_empty() {
                continue;
            }
            seed.view.classifier_input =
                read_classifier_input(&connection, &seed.persisted_request_id)
                    .map_err(|error| format!("request classifier input decode: {error}"))?;
            seed.view.decision = read_decision(&connection, &seed.persisted_request_id)
                .map_err(|error| format!("request decision decode: {error}"))?;
            seed.view.attempt_records = read_attempts(&connection, &seed.persisted_request_id)
                .map_err(|error| format!("request attempts decode: {error}"))?;
            seed.view.conversion_reports =
                read_conversions(&connection, &seed.persisted_request_id)
                    .map_err(|error| format!("request conversions decode: {error}"))?;
        }
        Ok(ReceiptPage {
            items: seeds.into_iter().map(|seed| seed.view).collect(),
            total,
        })
    }

    /// Applies the current price table only to historical rows that never had
    /// a cost. Existing actual or estimated values remain immutable.
    ///
    /// # Errors
    ///
    /// Returns an operator-facing message when the ledger cannot be opened,
    /// queried, or updated.
    pub fn backfill_unknown_costs(
        path: &Path,
        pricing: &crate::pricing::PriceTable,
    ) -> Result<usize, String> {
        const BATCH_SIZE: usize = 500;
        if !path.exists() {
            return Ok(0);
        }
        let store = Self::open(path)?;
        if pricing.models.is_empty() {
            return Ok(0);
        }
        let mut connection = store
            .connection
            .lock()
            .map_err(|_| "cost backfill store lock is poisoned".to_owned())?;
        let mut updated = 0usize;
        let mut last_id = 0i64;
        loop {
            let transaction = connection
                .transaction()
                .map_err(|error| format!("cost backfill transaction: {error}"))?;
            let candidates = {
                let mut statement = transaction
                    .prepare(
                        "SELECT id, upstream, model,
                                input_tokens, output_tokens,
                                COALESCE(cache_read_tokens, 0), COALESCE(cache_write_tokens, 0),
                                COALESCE(reasoning_tokens, 0), usage_observation
                           FROM requests
                          WHERE id > ?1
                            AND cost_kind = 'unknown'
                            AND subscription_billing = 0
                            AND usage_semantics = 'canonical_total_v2'
                            AND model IS NOT NULL
                            AND input_tokens IS NOT NULL
                            AND output_tokens IS NOT NULL
                          ORDER BY id
                          LIMIT ?2",
                    )
                    .map_err(|error| format!("cost backfill query: {error}"))?;
                statement
                    .query_map(
                        rusqlite::params![last_id, i64::try_from(BATCH_SIZE).unwrap_or(i64::MAX)],
                        |row| {
                            Ok((
                                row.get::<_, i64>(0)?,
                                row.get::<_, Option<String>>(1)?,
                                row.get::<_, String>(2)?,
                                Usage {
                                    input_tokens: narrow(row.get::<_, i64>(3)?),
                                    output_tokens: narrow(row.get::<_, i64>(4)?),
                                    cache_read_tokens: narrow(row.get::<_, i64>(5)?),
                                    cache_write_tokens: narrow(row.get::<_, i64>(6)?),
                                    reasoning_tokens: narrow(row.get::<_, i64>(7)?),
                                    ..Usage::default()
                                },
                                read_usage_observation(row, 8)?,
                            ))
                        },
                    )
                    .and_then(Iterator::collect::<Result<Vec<_>, _>>)
                    .map_err(|error| format!("cost backfill decode: {error}"))?
            };
            let batch_len = candidates.len();
            for (id, upstream, model, mut usage, observation) in candidates {
                last_id = id;
                if observation.is_some_and(|value| value.cost_requires_attempt_pricing)
                    || !crate::accounting::can_estimate(&usage, observation)
                {
                    continue;
                }
                if let Some(observation) = observation {
                    observation.apply(&mut usage);
                }
                let priced = upstream.as_deref().map_or_else(
                    || pricing.price(&model, &usage),
                    |upstream| pricing.price_for_upstream(upstream, &model, &usage),
                );
                let Some((cost, version)) = priced else {
                    continue;
                };
                updated += transaction
                    .execute(
                        "UPDATE requests
                            SET cost_kind = 'estimated', cost_micros = ?1, price_version = ?2
                          WHERE id = ?3 AND cost_kind = 'unknown' AND subscription_billing = 0",
                        rusqlite::params![cost, version, id],
                    )
                    .map_err(|error| format!("cost backfill update: {error}"))?;
            }
            transaction
                .commit()
                .map_err(|error| format!("cost backfill commit: {error}"))?;
            if batch_len < BATCH_SIZE {
                break;
            }
        }
        Ok(updated)
    }

    /// Opens (or creates) the database and brings the schema up.
    ///
    /// # Errors
    ///
    /// A message for the operator: the store failing to open is a startup
    /// error, unlike a single record failing to write.
    pub fn open(path: &Path) -> Result<Self, String> {
        let lifecycle = metrics_lifecycle_lock(path, false)?;
        let mut connection = Connection::open(path)
            .map_err(|error| format!("metrics store `{}`: {error}", path.display()))?;

        let version: u32 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(|error| format!("metrics store version: {error}"))?;
        match version {
            0 => {
                connection
                    .execute_batch(SCHEMA)
                    .map_err(|error| format!("metrics schema: {error}"))?;
                connection
                    .pragma_update(None, "user_version", SCHEMA_VERSION)
                    .map_err(|error| format!("metrics schema version: {error}"))?;
            }
            SCHEMA_VERSION => {}
            older if older < SCHEMA_VERSION => {
                // An older store: migrate it forward instead of bricking it.
                Self::migrate(path, &mut connection, older)?;
            }
            newer => {
                // A newer client wrote here. Refusing beats silently writing
                // rows a future schema no longer means the same thing by.
                return Err(format!(
                    "metrics store `{}` has schema version {newer}, this build knows {SCHEMA_VERSION}",
                    path.display()
                ));
            }
        }

        connection
            .execute_batch(CLAUDE_CORRELATION_SCHEMA)
            .map_err(|error| format!("metrics correlation schema: {error}"))?;
        Ok(Self {
            connection: Mutex::new(connection),
            _lifecycle: lifecycle,
        })
    }

    /// Brings an older store up to [`SCHEMA_VERSION`], applying each pending
    /// migration in order and stamping `user_version` as each lands. A copy of
    /// the database is taken first, so a failed or unwanted upgrade can be
    /// rolled back to exactly the bytes that were there before.
    fn migrate(path: &Path, connection: &mut Connection, from: u32) -> Result<(), String> {
        let backup = path.with_extension(format!("v{from}.bak"));
        std::fs::copy(path, &backup).map_err(|error| {
            format!(
                "metrics backup `{}` before migrating: {error}",
                backup.display()
            )
        })?;

        for migration in MIGRATIONS
            .iter()
            .filter(|migration| migration.to > from && migration.to <= SCHEMA_VERSION)
        {
            let transaction = connection.transaction().map_err(|error| {
                format!("metrics migration transaction v{}: {error}", migration.to)
            })?;
            transaction
                .execute_batch(migration.sql)
                .map_err(|error| format!("metrics migration to v{}: {error}", migration.to))?;
            transaction
                .pragma_update(None, "user_version", migration.to)
                .map_err(|error| format!("metrics migration version v{}: {error}", migration.to))?;
            transaction
                .commit()
                .map_err(|error| format!("metrics migration commit v{}: {error}", migration.to))?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)] // one atomic parent + four child-table write
    fn insert(&self, record: &RequestRecord) -> Result<(), rusqlite::Error> {
        let routing = record.routing.as_ref();
        let features = routing.map(|routing| routing.features);
        let route_decision = routing.map_or_else(
            || DecisionColumns {
                kind: "",
                rule_id: None,
                hint_kind: None,
                hint_value: None,
                score: None,
                threshold: None,
            },
            |routing| decision_columns(&routing.decided_by),
        );
        let (cost_kind, cost_micros, price_version) = normalized_cost(record);
        let mut connection = self.connection.lock().expect("store lock");
        let transaction = connection.transaction()?;
        let inserted = transaction.execute(
            // OR IGNORE makes a re-write of the same accounting id a no-op: the
            // unique index dedups it rather than double-counting. Child rows are
            // inserted only when this statement actually inserted the parent.
            "INSERT OR IGNORE INTO requests (
                request_id, agent_id, running_revision, request_method, path_kind,
                started_at_ms, latency_ms, protocol, requested_model, stream, status,
                error_code, attempts,
                upstream, model, pool, tier, rule_id, hint_kind, hint_value,
                heuristic_score, heuristic_threshold, fallbacks,
                est_input_tokens, message_count, tool_count, has_images,
                requires_json_schema, code_block_count, requested_max_output_tokens, hint_count,
                input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                reasoning_tokens, usage_semantics, cost_micros, cost_kind, price_version, usage_observation, subscription_billing
            ) VALUES (
                :request_id, :agent_id, :running_revision, :request_method, :path_kind,
                :started_at_ms, :latency_ms, :protocol, :requested_model, :stream, :status,
                :error_code, :attempts,
                :upstream, :model, :pool, :tier, :rule_id, :hint_kind, :hint_value,
                :heuristic_score, :heuristic_threshold, :fallbacks,
                :est_input_tokens, :message_count, :tool_count, :has_images,
                :requires_json_schema, :code_block_count, :requested_max_output_tokens, :hint_count,
                :input_tokens, :output_tokens, :cache_read_tokens, :cache_write_tokens,
                :reasoning_tokens, 'canonical_total_v2', :cost_micros, :cost_kind, :price_version, :usage_observation, :subscription_billing
            )",
            named_params! {
                ":request_id": record.request_id,
                ":agent_id": record.agent_id,
                ":running_revision": record.running_revision.map(wide),
                ":request_method": record.request_method,
                ":path_kind": record.path_kind.as_str(),
                ":started_at_ms": wide(record.started_at_ms),
                ":latency_ms": wide(record.latency_ms),
                ":protocol": record.protocol,
                ":requested_model": record.requested_model,
                ":stream": record.stream,
                ":status": record.status,
                ":error_code": record.error_code.map(ErrorCode::as_str),
                ":attempts": record.attempts,
                ":upstream": routing.map(|value| value.upstream.as_str()),
                ":model": routing.map(|value| value.model.as_str()),
                ":pool": routing.map(|value| value.pool.as_str()),
                ":tier": routing.map(|_| route_decision.kind),
                ":rule_id": route_decision.rule_id,
                ":hint_kind": route_decision.hint_kind,
                ":hint_value": route_decision.hint_value,
                ":heuristic_score": route_decision.score,
                ":heuristic_threshold": route_decision.threshold,
                ":fallbacks": routing.map(|value| value.fallbacks),
                ":est_input_tokens": features.map(|value| value.estimated_input_tokens),
                ":message_count": features.map(|value| value.message_count),
                ":tool_count": features.map(|value| value.tool_count),
                ":has_images": features.map(|value| value.has_images),
                ":requires_json_schema": features.map(|value| value.requires_json_schema),
                ":code_block_count": features.map(|value| value.code_block_count),
                ":requested_max_output_tokens": features.and_then(|value| value.requested_max_output_tokens),
                ":hint_count": features.map(|value| value.hint_count),
                ":input_tokens": record.usage.map(|value| wide(value.input_tokens)),
                ":output_tokens": record.usage.map(|value| wide(value.output_tokens)),
                ":cache_read_tokens": record.usage.map(|value| wide(value.cache_read_tokens)),
                ":cache_write_tokens": record.usage.map(|value| wide(value.cache_write_tokens)),
                ":reasoning_tokens": record.usage.map(|value| wide(value.reasoning_tokens)),
                ":usage_observation": record.usage_observation.map(|value| serde_json::to_string(&value).expect("numeric usage observation")),
                ":cost_micros": cost_micros,
                ":subscription_billing": record.subscription_billing,
                ":cost_kind": cost_kind.as_str(),
                ":price_version": price_version,
            },
        )?;
        if inserted == 0 {
            transaction.commit()?;
            return Ok(());
        }
        if let Some(digest) = &record.claude_message_digest {
            transaction.execute(
                "INSERT INTO claude_message_correlation (request_id, message_digest) VALUES (?1, ?2)",
                rusqlite::params![record.request_id, digest],
            )?;
        }

        if let Some(diagnostic) = record.classifier_input {
            let classifier = match diagnostic.classifier {
                ClassifierKind::Scx => "scx",
                ClassifierKind::Jev => "jev",
            };
            let handling = match diagnostic.handling {
                ClassifierInputHandling::Full => "full",
                ClassifierInputHandling::Reduced => "reduced",
                ClassifierInputHandling::Skipped => "skipped",
            };
            let reason = diagnostic.reason.map(|reason| match reason {
                ClassifierInputReason::ByteLimit => "byte_limit",
                ClassifierInputReason::TokenLimit => "token_limit",
            });
            transaction.execute(
                "INSERT INTO classifier_inputs (request_id, classifier, handling, reason) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![record.request_id, classifier, handling, reason],
            )?;
        }

        if let Some(decision) = &record.decision {
            insert_decision(&transaction, &record.request_id, decision)?;
        }
        for attempt in &record.attempt_records {
            transaction.execute(
                "INSERT INTO attempts (
                    request_id, ordinal, upstream, model, latency_ms, http_status,
                    error_code, stream_outcome, provider_call_engine, fallback_allowed,
                    south_fallback_reason
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                rusqlite::params![
                    record.request_id,
                    attempt.ordinal,
                    attempt.upstream,
                    attempt.model,
                    wide(attempt.latency_ms),
                    attempt.http_status,
                    attempt.error_code.map(ErrorCode::as_str),
                    attempt.stream_outcome.map(stream_outcome_name),
                    attempt.provider_call_engine.as_str(),
                    attempt.fallback_allowed,
                    attempt
                        .south_fallback_reason
                        .map(token_station_metrics::SouthFallbackReason::as_str),
                ],
            )?;
        }
        for conversion in &record.conversion_reports {
            transaction.execute(
                "INSERT INTO conversion_reports (
                    request_id, ordinal, stage, source_protocol, target_protocol,
                    succeeded, error_code, outcome, reason_code, reason_detail
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                rusqlite::params![
                    record.request_id,
                    conversion.ordinal,
                    conversion.stage.as_str(),
                    conversion.source_protocol,
                    conversion.target_protocol,
                    conversion.succeeded,
                    conversion.error_code.map(ErrorCode::as_str),
                    conversion.outcome.as_str(),
                    conversion.reason_code.map(ConversionReasonCode::as_str),
                    conversion.reason_detail.map(ConversionReasonDetail::as_str),
                ],
            )?;
        }

        transaction.commit()?;
        Ok(())
    }
}

fn insert_decision(
    transaction: &Transaction<'_>,
    request_id: &str,
    decision: &DecisionRecord,
) -> Result<(), rusqlite::Error> {
    let columns = decision_columns(&decision.decided_by);
    let features = decision.features;
    let quota = decision.quota.as_ref();
    transaction.execute(
        "INSERT INTO decisions (
            request_id, upstream, model, pool, decision_kind, rule_id, hint_kind,
            hint_value, heuristic_score, heuristic_threshold, fallbacks,
            task_tokens, task_code_block_count, task_message_count,
            est_input_tokens, conversation_tokens, message_count, tool_count, has_images,
            requires_json_schema, code_block_count, requested_max_output_tokens, hint_count,
            reasoning_marker_count, technical_term_count, simple_indicator_count,
            code_keyword_count, math_term_count, creative_term_count, multi_step_signal,
            question_count, system_format_hint,
            quota_reset_ms, quota_remaining_permille, quota_headroom_permille,
            quota_pressured, quota_exhausted
         ) VALUES (
            :request_id, :upstream, :model, :pool, :decision_kind, :rule_id, :hint_kind,
            :hint_value, :heuristic_score, :heuristic_threshold, :fallbacks,
            :task_tokens, :task_code_block_count, :task_message_count,
            :est_input_tokens, :conversation_tokens, :message_count, :tool_count, :has_images,
            :requires_json_schema, :code_block_count, :requested_max_output_tokens, :hint_count,
            :reasoning_marker_count, :technical_term_count, :simple_indicator_count,
            :code_keyword_count, :math_term_count, :creative_term_count, :multi_step_signal,
            :question_count, :system_format_hint,
            :quota_reset_ms, :quota_remaining_permille, :quota_headroom_permille,
            :quota_pressured, :quota_exhausted
         )",
        named_params! {
            ":request_id": request_id,
            ":upstream": decision.upstream,
            ":model": decision.model,
            ":pool": decision.pool,
            ":decision_kind": columns.kind,
            ":rule_id": columns.rule_id,
            ":hint_kind": columns.hint_kind,
            ":hint_value": columns.hint_value,
            ":heuristic_score": columns.score,
            ":heuristic_threshold": columns.threshold,
            ":fallbacks": decision.fallbacks,
            ":est_input_tokens": features.estimated_input_tokens,
            ":conversation_tokens": features.conversation_tokens,
            ":task_tokens": features.task_tokens,
            ":task_code_block_count": features.task_code_block_count,
            ":task_message_count": features.task_message_count,
            ":message_count": features.message_count,
            ":tool_count": features.tool_count,
            ":has_images": features.has_images,
            ":requires_json_schema": features.requires_json_schema,
            ":code_block_count": features.code_block_count,
            ":requested_max_output_tokens": features.requested_max_output_tokens,
            ":hint_count": features.hint_count,
            ":reasoning_marker_count": features.reasoning_marker_count,
            ":technical_term_count": features.technical_term_count,
            ":simple_indicator_count": features.simple_indicator_count,
            ":code_keyword_count": features.code_keyword_count,
            ":math_term_count": features.math_term_count,
            ":creative_term_count": features.creative_term_count,
            ":multi_step_signal": features.multi_step_signal,
            ":question_count": features.question_count,
            ":system_format_hint": features.system_format_hint,
            ":quota_reset_ms": quota
                .and_then(|q| q.reset_ms)
                .map(|ms| i64::try_from(ms).unwrap_or(i64::MAX)),
            ":quota_remaining_permille": quota.and_then(|q| q.remaining_permille),
            ":quota_headroom_permille": quota.map(|q| q.headroom_permille),
            ":quota_pressured": quota.map(|q| q.pressured),
            ":quota_exhausted": quota.map(|q| q.exhausted),
        },
    )?;
    Ok(())
}

fn invalid_enum(column: usize, kind: &str, value: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        column,
        Type::Text,
        Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("unknown {kind} `{value}`"),
        )),
    )
}

fn error_code(column: usize, value: &str) -> Result<ErrorCode, rusqlite::Error> {
    match value {
        "invalid_request" => Ok(ErrorCode::InvalidRequest),
        "auth" => Ok(ErrorCode::Auth),
        "payment_required" => Ok(ErrorCode::PaymentRequired),
        "rate_limit" => Ok(ErrorCode::RateLimit),
        "capacity" => Ok(ErrorCode::Capacity),
        "capability" => Ok(ErrorCode::Capability),
        "content_policy" => Ok(ErrorCode::ContentPolicy),
        "upstream_unavailable" => Ok(ErrorCode::UpstreamUnavailable),
        "transport_truncated" => Ok(ErrorCode::TransportTruncated),
        "context_length" => Ok(ErrorCode::ContextLength),
        "provider_protocol_error" => Ok(ErrorCode::ProviderProtocolError),
        "timeout" => Ok(ErrorCode::Timeout),
        "internal" => Ok(ErrorCode::Internal),
        other => Err(invalid_enum(column, "error code", other)),
    }
}

fn optional_error_code(
    column: usize,
    value: Option<&str>,
) -> Result<Option<ErrorCode>, rusqlite::Error> {
    value.map(|value| error_code(column, value)).transpose()
}

fn hint_kind(column: usize, value: &str) -> Result<HintKind, rusqlite::Error> {
    match value {
        "step_type" => Ok(HintKind::StepType),
        "task_type" => Ok(HintKind::TaskType),
        "preference" => Ok(HintKind::Preference),
        "capability" => Ok(HintKind::Capability),
        other => Err(invalid_enum(column, "hint kind", other)),
    }
}

fn decided_by(
    column: usize,
    kind: &str,
    rule_id: Option<String>,
    hint_kind_value: Option<&str>,
    hint_value: Option<String>,
    score: Option<u32>,
    threshold: Option<u32>,
) -> Result<RecordedDecidedBy, rusqlite::Error> {
    match kind {
        "rule" => Ok(RecordedDecidedBy::Rule {
            rule: rule_id.unwrap_or_default(),
        }),
        "hint" => Ok(RecordedDecidedBy::Hint {
            kind: hint_kind(column, hint_kind_value.unwrap_or(""))?,
            value: hint_value.unwrap_or_default(),
        }),
        "classifier" => Ok(RecordedDecidedBy::Classifier),
        "heuristic" => Ok(RecordedDecidedBy::Heuristic {
            score: score.unwrap_or(0),
            matched_band_at_least: threshold.unwrap_or(0),
        }),
        "default" | "" => Ok(RecordedDecidedBy::Default),
        "exact_model" => Ok(RecordedDecidedBy::ExactModel {
            model: rule_id.unwrap_or_default(),
        }),
        "quota" => Ok(RecordedDecidedBy::Quota),
        other => Err(invalid_enum(column, "decision kind", other)),
    }
}

fn cost_kind(column: usize, value: &str) -> Result<CostKind, rusqlite::Error> {
    match value {
        "actual" => Ok(CostKind::Actual),
        "estimated" => Ok(CostKind::Estimated),
        "unknown" => Ok(CostKind::Unknown),
        other => Err(invalid_enum(column, "cost kind", other)),
    }
}

fn usage_semantics(column: usize, value: &str) -> Result<UsageSemantics, rusqlite::Error> {
    match value {
        "provider_reported_v1" => Ok(UsageSemantics::ProviderReportedV1),
        "canonical_total_v2" => Ok(UsageSemantics::CanonicalTotalV2),
        other => Err(invalid_enum(column, "usage semantics", other)),
    }
}

fn stream_outcome(column: usize, value: &str) -> Result<StreamOutcome, rusqlite::Error> {
    match value {
        "complete" => Ok(StreamOutcome::Complete),
        "failed_after_partial" => Ok(StreamOutcome::FailedAfterPartial),
        "failed_before_output" => Ok(StreamOutcome::FailedBeforeOutput),
        "client_cancelled" => Ok(StreamOutcome::ClientCancelled),
        other => Err(invalid_enum(column, "stream outcome", other)),
    }
}

fn provider_call_engine(column: usize, value: &str) -> Result<ProviderCallEngine, rusqlite::Error> {
    match value {
        "legacy" => Ok(ProviderCallEngine::Legacy),
        "south_v1_buffered" => Ok(ProviderCallEngine::SouthV1Buffered),
        "south_v1_streaming" => Ok(ProviderCallEngine::SouthV1Streaming),
        "unknown" => Ok(ProviderCallEngine::Unknown),
        other => Err(invalid_enum(column, "provider call engine", other)),
    }
}

fn south_fallback_reason(
    column: usize,
    value: &str,
) -> Result<token_station_metrics::SouthFallbackReason, rusqlite::Error> {
    token_station_metrics::SouthFallbackReason::parse(value)
        .ok_or_else(|| invalid_enum(column, "south fallback reason", value))
}

fn conversion_stage(column: usize, value: &str) -> Result<ConversionStage, rusqlite::Error> {
    match value {
        "inbound_normalize" => Ok(ConversionStage::InboundNormalize),
        "provider_request" => Ok(ConversionStage::ProviderRequest),
        "provider_response" => Ok(ConversionStage::ProviderResponse),
        "outbound_render" => Ok(ConversionStage::OutboundRender),
        "stream_translate" => Ok(ConversionStage::StreamTranslate),
        other => Err(invalid_enum(column, "conversion stage", other)),
    }
}

fn conversion_outcome(column: usize, value: &str) -> Result<ConversionOutcome, rusqlite::Error> {
    match value {
        "succeeded" => Ok(ConversionOutcome::Succeeded),
        "failed" => Ok(ConversionOutcome::Failed),
        "cancelled" => Ok(ConversionOutcome::Cancelled),
        "unknown" => Ok(ConversionOutcome::Unknown),
        other => Err(invalid_enum(column, "conversion outcome", other)),
    }
}

fn conversion_reason_code(
    column: usize,
    value: &str,
) -> Result<ConversionReasonCode, rusqlite::Error> {
    match value {
        "unsupported_tool_type" => Ok(ConversionReasonCode::UnsupportedToolType),
        "provider_tool_unsupported" => Ok(ConversionReasonCode::ProviderToolUnsupported),
        "stateful_chaining" => Ok(ConversionReasonCode::StatefulChaining),
        "structured_output" => Ok(ConversionReasonCode::StructuredOutput),
        "reasoning_item" => Ok(ConversionReasonCode::ReasoningItem),
        "unsupported_media" => Ok(ConversionReasonCode::UnsupportedMedia),
        "invalid_json" => Ok(ConversionReasonCode::InvalidJson),
        "invalid_protocol_shape" => Ok(ConversionReasonCode::InvalidProtocolShape),
        "adapter_failure" => Ok(ConversionReasonCode::AdapterFailure),
        other => Err(invalid_enum(column, "conversion reason code", other)),
    }
}

fn conversion_reason_detail(
    column: usize,
    value: &str,
) -> Result<ConversionReasonDetail, rusqlite::Error> {
    match value {
        "local_shell" => Ok(ConversionReasonDetail::LocalShell),
        "web_search" => Ok(ConversionReasonDetail::WebSearch),
        "function_tool" => Ok(ConversionReasonDetail::FunctionTool),
        "previous_response_id" => Ok(ConversionReasonDetail::PreviousResponseId),
        "json_schema" => Ok(ConversionReasonDetail::JsonSchema),
        "reasoning" => Ok(ConversionReasonDetail::Reasoning),
        "image" => Ok(ConversionReasonDetail::Image),
        "request_body" => Ok(ConversionReasonDetail::RequestBody),
        "other_tool_type" => Ok(ConversionReasonDetail::OtherToolType),
        other => Err(invalid_enum(column, "conversion reason detail", other)),
    }
}

fn request_path_kind(column: usize, value: &str) -> Result<RequestPathKind, rusqlite::Error> {
    match value {
        "chat_completions" => Ok(RequestPathKind::ChatCompletions),
        "responses" => Ok(RequestPathKind::Responses),
        "messages" => Ok(RequestPathKind::Messages),
        "gemini_generate_content" => Ok(RequestPathKind::GeminiGenerateContent),
        "models" => Ok(RequestPathKind::Models),
        "embeddings" => Ok(RequestPathKind::Embeddings),
        "admin" => Ok(RequestPathKind::Admin),
        "unknown_agent_endpoint" => Ok(RequestPathKind::UnknownAgentEndpoint),
        "unknown" => Ok(RequestPathKind::Unknown),
        other => Err(invalid_enum(column, "request path kind", other)),
    }
}

fn narrow(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

struct ReceiptSeed {
    persisted_request_id: String,
    view: ReceiptView,
}

/// Reads at most five recent request receipts. A missing store is the normal
/// empty state; an older store is backed up and migrated before it is read so
/// historical flat rows remain visible with empty child timelines.
///
/// # Errors
///
/// Returns an operator-facing message when the database cannot be opened,
/// migrated, queried, or decoded under the current closed enum vocabulary.
pub fn recent_receipts(path: &Path, limit: usize) -> Result<Vec<ReceiptView>, String> {
    SqliteStore::recent_receipts(path, limit)
}

impl SqliteStore {
    /// Associated form used by the admin surfaces; kept alongside the free
    /// function so callers can choose the module-style API without divergence.
    ///
    /// # Errors
    ///
    /// Returns an operator-facing message when the database cannot be opened,
    /// migrated, queried, or decoded under the current closed enum vocabulary.
    pub fn recent_receipts(path: &Path, limit: usize) -> Result<Vec<ReceiptView>, String> {
        let limit = limit.min(5);
        if limit == 0 || !path.exists() {
            return Ok(Vec::new());
        }
        let store = SqliteStore::open(path)?;
        store.read_recent(limit)
    }

    fn read_recent(&self, limit: usize) -> Result<Vec<ReceiptView>, String> {
        let connection = self.connection.lock().expect("store lock");
        let mut statement = connection
            .prepare(
                "SELECT id, request_id, started_at_ms, latency_ms, protocol, requested_model,
                        stream, status, error_code, agent_id, running_revision,
                        upstream, model, pool, tier, rule_id, hint_kind, hint_value,
                        heuristic_score, heuristic_threshold, fallbacks,
                        est_input_tokens, message_count, tool_count, has_images,
                        requires_json_schema, code_block_count, requested_max_output_tokens,
                        hint_count, input_tokens, output_tokens, cache_read_tokens,
                        cache_write_tokens, reasoning_tokens, cost_kind, cost_micros, price_version,
                        attempts, request_method, path_kind, usage_semantics, usage_observation
                   FROM requests
                  ORDER BY started_at_ms DESC, request_id DESC, id DESC
                  LIMIT ?1",
            )
            .map_err(|error| format!("request receipts query: {error}"))?;
        let mut seeds = statement
            .query_map([i64::try_from(limit).unwrap_or(5)], receipt_seed)
            .and_then(Iterator::collect::<Result<Vec<_>, _>>)
            .map_err(|error| format!("request receipts decode: {error}"))?;
        drop(statement);

        for seed in &mut seeds {
            if seed.persisted_request_id.is_empty() {
                continue;
            }
            seed.view.classifier_input =
                read_classifier_input(&connection, &seed.persisted_request_id)
                    .map_err(|error| format!("request classifier input decode: {error}"))?;
            seed.view.decision = read_decision(&connection, &seed.persisted_request_id)
                .map_err(|error| format!("request decision decode: {error}"))?;
            seed.view.attempt_records = read_attempts(&connection, &seed.persisted_request_id)
                .map_err(|error| format!("request attempts decode: {error}"))?;
            seed.view.conversion_reports =
                read_conversions(&connection, &seed.persisted_request_id)
                    .map_err(|error| format!("request conversions decode: {error}"))?;
        }
        Ok(seeds.into_iter().map(|seed| seed.view).collect())
    }
}

pub(crate) fn read_usage_observation(
    row: &Row<'_>,
    column: usize,
) -> Result<Option<token_station_metrics::UsageObservation>, rusqlite::Error> {
    row.get::<_, Option<String>>(column)?
        .map(|raw| {
            serde_json::from_str(&raw).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    column,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })
        })
        .transpose()
}

#[allow(clippy::too_many_lines)] // The fixed read model follows the query column order.
fn receipt_seed(row: &Row<'_>) -> Result<ReceiptSeed, rusqlite::Error> {
    let database_id = row.get::<_, i64>(0)?;
    let persisted_request_id = row.get::<_, String>(1)?;
    let raw_error_code = row.get::<_, Option<String>>(8)?;
    let error_code = optional_error_code(8, raw_error_code.as_deref())?;
    let route_upstream = row.get::<_, Option<String>>(11)?;
    let route_model = row.get::<_, Option<String>>(12)?;
    let route_pool = row.get::<_, Option<String>>(13)?;
    let route_kind = row.get::<_, Option<String>>(14)?;
    let route_rule_id = row.get::<_, Option<String>>(15)?;
    let route_hint_kind = row.get::<_, Option<String>>(16)?;
    let route_hint_value = row.get::<_, Option<String>>(17)?;
    let routing = match (route_upstream, route_model, route_pool) {
        (Some(upstream), Some(model), Some(pool)) => Some(RoutingRecord {
            upstream,
            model,
            pool,
            decided_by: decided_by(
                14,
                route_kind.as_deref().unwrap_or(""),
                route_rule_id,
                route_hint_kind.as_deref(),
                route_hint_value,
                row.get(18)?,
                row.get(19)?,
            )?,
            fallbacks: row.get::<_, Option<u32>>(20)?.unwrap_or(0),
            features: RequestFeatures {
                estimated_input_tokens: row.get::<_, Option<u32>>(21)?.unwrap_or(0),
                message_count: row.get::<_, Option<u32>>(22)?.unwrap_or(0),
                tool_count: row.get::<_, Option<u32>>(23)?.unwrap_or(0),
                has_images: row.get::<_, Option<bool>>(24)?.unwrap_or(false),
                requires_json_schema: row.get::<_, Option<bool>>(25)?.unwrap_or(false),
                code_block_count: row.get::<_, Option<u32>>(26)?.unwrap_or(0),
                requested_max_output_tokens: row.get(27)?,
                hint_count: row.get::<_, Option<u32>>(28)?.unwrap_or(0),
                ..RequestFeatures::default()
            },
        }),
        _ => None,
    };
    let input_tokens = row.get::<_, Option<i64>>(29)?.map(narrow);
    let output_tokens = row.get::<_, Option<i64>>(30)?.map(narrow);
    let cache_read_tokens = row.get::<_, Option<i64>>(31)?.map(narrow);
    let cache_write_tokens = row.get::<_, Option<i64>>(32)?.map(narrow);
    let reasoning_tokens = row.get::<_, Option<i64>>(33)?.map(narrow);
    let usage_observation = read_usage_observation(row, 41)?;
    let mut usage = (input_tokens.is_some()
        || output_tokens.is_some()
        || cache_read_tokens.is_some()
        || cache_write_tokens.is_some()
        || reasoning_tokens.is_some())
    .then_some(Usage {
        input_tokens: input_tokens.unwrap_or(0),
        output_tokens: output_tokens.unwrap_or(0),
        cache_read_tokens: cache_read_tokens.unwrap_or(0),
        cache_write_tokens: cache_write_tokens.unwrap_or(0),
        reasoning_tokens: reasoning_tokens.unwrap_or(0),
        ..Usage::default()
    });
    if let (Some(observation), Some(usage)) = (usage_observation, usage.as_mut()) {
        observation.apply(usage);
    }
    let cost_kind = cost_kind(34, &row.get::<_, String>(34)?)?;
    let (cost_micros, price_version) = match cost_kind {
        CostKind::Unknown => (None, None),
        CostKind::Actual | CostKind::Estimated => (row.get(35)?, row.get(36)?),
    };
    let request_id = if persisted_request_id.is_empty() {
        format!("legacy-{database_id}")
    } else {
        persisted_request_id.clone()
    };

    Ok(ReceiptSeed {
        persisted_request_id,
        view: ReceiptView {
            request_id,
            started_at_ms: narrow(row.get(2)?),
            latency_ms: narrow(row.get(3)?),
            protocol: row.get(4)?,
            agent_id: row.get(9)?,
            running_revision: row.get::<_, Option<i64>>(10)?.map(narrow),
            request_method: row.get(38)?,
            path_kind: request_path_kind(39, &row.get::<_, String>(39)?)?,
            requested_model: row.get(5)?,
            stream: row.get(6)?,
            status: row.get(7)?,
            error_code,
            attempts: row.get(37)?,
            routing,
            usage,
            usage_semantics: usage_semantics(40, &row.get::<_, String>(40)?)?,
            usage_observation,
            cost_kind,
            cost_micros,
            price_version,
            decision: None,
            attempt_records: Vec::new(),
            conversion_reports: Vec::new(),
            classifier_input: None,
        },
    })
}

fn read_classifier_input(
    connection: &Connection,
    request_id: &str,
) -> Result<Option<ClassifierInputDiagnostic>, rusqlite::Error> {
    connection
        .query_row(
            "SELECT classifier, handling, reason FROM classifier_inputs WHERE request_id = ?1",
            [request_id],
            |row| {
                let classifier = match row.get::<_, String>(0)?.as_str() {
                    "scx" => ClassifierKind::Scx,
                    "jev" => ClassifierKind::Jev,
                    other => return Err(invalid_enum(0, "classifier", other)),
                };
                let handling = match row.get::<_, String>(1)?.as_str() {
                    "full" => ClassifierInputHandling::Full,
                    "reduced" => ClassifierInputHandling::Reduced,
                    "skipped" => ClassifierInputHandling::Skipped,
                    other => return Err(invalid_enum(1, "classifier input handling", other)),
                };
                let reason = match row.get::<_, Option<String>>(2)?.as_deref() {
                    None => None,
                    Some("byte_limit") => Some(ClassifierInputReason::ByteLimit),
                    Some("token_limit") => Some(ClassifierInputReason::TokenLimit),
                    Some(other) => return Err(invalid_enum(2, "classifier input reason", other)),
                };
                Ok(ClassifierInputDiagnostic {
                    classifier,
                    handling,
                    reason,
                })
            },
        )
        .optional()
}

fn read_decision(
    connection: &Connection,
    request_id: &str,
) -> Result<Option<DecisionRecord>, rusqlite::Error> {
    connection
        .query_row(
            "SELECT upstream, model, pool, decision_kind, rule_id, hint_kind, hint_value,
                    heuristic_score, heuristic_threshold, fallbacks,
                    est_input_tokens, conversation_tokens, message_count, tool_count, has_images,
                    requires_json_schema, code_block_count, requested_max_output_tokens, hint_count,
                    reasoning_marker_count, technical_term_count, simple_indicator_count,
                    code_keyword_count, math_term_count, creative_term_count, multi_step_signal,
                    question_count, system_format_hint,
                    quota_reset_ms, quota_remaining_permille, quota_headroom_permille,
                    quota_pressured, quota_exhausted,
                    task_tokens, task_code_block_count, task_message_count
               FROM decisions WHERE request_id = ?1",
            [request_id],
            |row| {
                let kind = row.get::<_, String>(3)?;
                let hint_kind_value = row.get::<_, Option<String>>(5)?;
                // Quota snapshot (all NULL for tiered routes). Headroom is always
                // present on a quota route, so it gates whether we build one.
                let quota_reset: Option<i64> = row.get(28)?;
                let quota_remaining: Option<u16> = row.get(29)?;
                let quota_headroom: Option<u16> = row.get(30)?;
                let quota_pressured: Option<bool> = row.get(31)?;
                let quota_exhausted: Option<bool> = row.get(32)?;
                let quota = quota_headroom.map(|headroom| QuotaDecisionSnapshot {
                    reset_ms: quota_reset.map(|ms| u64::try_from(ms).unwrap_or(0)),
                    remaining_permille: quota_remaining,
                    headroom_permille: headroom,
                    pressured: quota_pressured.unwrap_or(false),
                    exhausted: quota_exhausted.unwrap_or(false),
                });
                Ok(DecisionRecord {
                    upstream: row.get(0)?,
                    model: row.get(1)?,
                    pool: row.get(2)?,
                    decided_by: decided_by(
                        3,
                        &kind,
                        row.get(4)?,
                        hint_kind_value.as_deref(),
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                    )?,
                    fallbacks: row.get(9)?,
                    features: RequestFeatures {
                        estimated_input_tokens: row.get(10)?,
                        conversation_tokens: row.get(11)?,
                        task_tokens: row.get(33)?,
                        task_code_block_count: row.get(34)?,
                        task_message_count: row.get(35)?,
                        message_count: row.get(12)?,
                        tool_count: row.get(13)?,
                        has_images: row.get(14)?,
                        requires_json_schema: row.get(15)?,
                        code_block_count: row.get(16)?,
                        requested_max_output_tokens: row.get(17)?,
                        hint_count: row.get(18)?,
                        reasoning_marker_count: row.get(19)?,
                        technical_term_count: row.get(20)?,
                        simple_indicator_count: row.get(21)?,
                        code_keyword_count: row.get(22)?,
                        math_term_count: row.get(23)?,
                        creative_term_count: row.get(24)?,
                        multi_step_signal: row.get(25)?,
                        question_count: row.get(26)?,
                        system_format_hint: row.get(27)?,
                    },
                    quota,
                })
            },
        )
        .optional()
}

fn read_attempts(
    connection: &Connection,
    request_id: &str,
) -> Result<Vec<AttemptRecord>, rusqlite::Error> {
    let mut statement = connection.prepare(
        "SELECT ordinal, upstream, model, latency_ms, http_status, error_code,
                stream_outcome, fallback_allowed, provider_call_engine, south_fallback_reason
           FROM attempts WHERE request_id = ?1 ORDER BY ordinal",
    )?;
    statement
        .query_map([request_id], |row| {
            let outcome = row
                .get::<_, Option<String>>(6)?
                .as_deref()
                .map(|value| stream_outcome(6, value))
                .transpose()?;
            let raw_error_code = row.get::<_, Option<String>>(5)?;
            let fallback_reason = row
                .get::<_, Option<String>>(9)?
                .as_deref()
                .map(|value| south_fallback_reason(9, value))
                .transpose()?;
            Ok(AttemptRecord {
                ordinal: row.get(0)?,
                upstream: row.get(1)?,
                model: row.get(2)?,
                latency_ms: narrow(row.get(3)?),
                http_status: row.get(4)?,
                error_code: optional_error_code(5, raw_error_code.as_deref())?,
                stream_outcome: outcome,
                provider_call_engine: provider_call_engine(8, &row.get::<_, String>(8)?)?,
                south_fallback_reason: fallback_reason,
                fallback_allowed: row.get(7)?,
            })
        })?
        .collect()
}

fn read_conversions(
    connection: &Connection,
    request_id: &str,
) -> Result<Vec<ConversionRecord>, rusqlite::Error> {
    let mut statement = connection.prepare(
        "SELECT ordinal, stage, source_protocol, target_protocol, succeeded, error_code,
                outcome, reason_code, reason_detail
           FROM conversion_reports WHERE request_id = ?1 ORDER BY ordinal",
    )?;
    statement
        .query_map([request_id], |row| {
            let raw_error_code = row.get::<_, Option<String>>(5)?;
            let raw_reason_code = row.get::<_, Option<String>>(7)?;
            let raw_reason_detail = row.get::<_, Option<String>>(8)?;
            Ok(ConversionRecord {
                ordinal: row.get(0)?,
                stage: conversion_stage(1, &row.get::<_, String>(1)?)?,
                source_protocol: row.get(2)?,
                target_protocol: row.get(3)?,
                succeeded: row.get(4)?,
                outcome: conversion_outcome(6, &row.get::<_, String>(6)?)?,
                error_code: optional_error_code(5, raw_error_code.as_deref())?,
                reason_code: raw_reason_code
                    .as_deref()
                    .map(|value| conversion_reason_code(7, value))
                    .transpose()?,
                reason_detail: raw_reason_detail
                    .as_deref()
                    .map(|value| conversion_reason_detail(8, value))
                    .transpose()?,
            })
        })?
        .collect()
}

impl Recorder for SqliteStore {
    fn record(&self, record: &RequestRecord) {
        // Observability never fails a request. The operator learns from
        // stderr; the exchange already succeeded or failed on its own terms.
        if let Err(error) = self.insert(record) {
            eprintln!("metrics store write failed: {error}");
        }
    }
}

#[cfg(test)]
mod fallback_reason_catalogue_tests {
    use super::SCHEMA;
    use token_station_metrics::SouthFallbackReason;

    /// Pull the token list out of a `CHECK (... IN ('a', 'b'))` clause.
    fn check_tokens(sql: &str, column: &str) -> Vec<String> {
        let start = sql
            .find(&format!("{column} TEXT"))
            .unwrap_or_else(|| panic!("`{column}` is declared in the schema"));
        let open = sql[start..]
            .find("IN (")
            .expect("the column carries a CHECK ... IN (...) clause")
            + start
            + "IN (".len();
        let close = sql[open..].find(')').expect("the IN list closes") + open;
        sql[open..close]
            .split(',')
            .map(|token| token.trim().trim_matches('\'').to_owned())
            .filter(|token| !token.is_empty())
            .collect()
    }

    /// The SQL check and the enum must name the same set, in both directions.
    ///
    /// Nothing pinned this, and it drifted: shrinking the enum to the reasons
    /// v1.3.0 can produce left the schema listing three more. That silence was
    /// the dangerous part — the schema was right and the enum was wrong, but
    /// with no test to say so the mismatch read as harmless duplication.
    #[test]
    fn the_schema_check_names_exactly_the_reasons_the_enum_can_parse() {
        let mut in_sql = check_tokens(SCHEMA, "south_fallback_reason");
        in_sql.sort();
        let mut in_enum: Vec<String> = SouthFallbackReason::ALL
            .iter()
            .map(|reason| reason.as_str().to_owned())
            .collect();
        in_enum.sort();
        assert_eq!(
            in_sql, in_enum,
            "the attempts CHECK and SouthFallbackReason::ALL must agree"
        );
    }

    /// The retired reasons are readable, and nothing may produce one.
    ///
    /// Keeping them parseable is what lets a v1.2.4 database load, but it also
    /// puts three tokens back within reach of a careless `match` arm. The
    /// completion criterion for the cutover says the host must no longer
    /// contain `ProviderPackageUnapproved`; the honest form of that is that no
    /// host code may name it. `ProviderPackageEligibilityV1`, the type that
    /// used to decide it, is gone outright.
    #[test]
    fn no_host_code_can_produce_a_retired_fallback_reason() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        // The variant names come from `Debug`, not from literals. Writing them
        // out would put the very identifiers this test forbids into the file
        // it scans — which is exactly how the first version failed, reporting
        // itself as the offender.
        let retired: Vec<String> = token_station_metrics::SouthFallbackReason::RETIRED
            .iter()
            .map(|reason| format!("{reason:?}"))
            .collect();

        let mut offenders = Vec::new();
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("host sources are readable") {
                let path = entry.expect("directory entry").path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().is_none_or(|extension| extension != "rs") {
                    continue;
                }
                let source = std::fs::read_to_string(&path).expect("source reads");
                for name in &retired {
                    // `SouthFallbackReason::` qualifies it; a bare match arm
                    // would be `Self::` inside the enum's own crate, which is
                    // not this one.
                    if source.contains(&format!("SouthFallbackReason::{name}")) {
                        offenders.push(format!("{}: {name}", path.display()));
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "these reasons are retired and no host code may emit one: {offenders:?}"
        );
    }

    /// A reason v1.2.4 wrote must still read back.
    ///
    /// This is the failure the catalogue drift caused: `parse` returned `None`
    /// for a retired token, the row read errored, and `stats` broke for anyone
    /// upgrading with history. `origin/main` produces all three in eleven
    /// places, so real databases carry them.
    #[test]
    fn every_retired_reason_a_v1_2_4_database_may_hold_still_parses() {
        for retired in SouthFallbackReason::RETIRED {
            let token = retired.as_str();
            assert_eq!(
                SouthFallbackReason::parse(token),
                Some(retired),
                "`{token}` appears in v1.2.4 databases and must stay readable"
            );
            assert!(
                SouthFallbackReason::ALL.contains(&retired),
                "`{token}` must be in ALL so the schema check accepts it"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn dropping_writer_lease_unlocks_an_inherited_handle() {
        let path = scratch("inherited-lifecycle-lease");
        let writer = super::metrics_lifecycle_lock(&path, false).unwrap();
        // A child between fork and exec still holds the same file description.
        let inherited = writer.0.try_clone().unwrap();
        assert!(super::metrics_lifecycle_lock(&path, true).is_err());
        drop(writer);
        let restore = super::metrics_lifecycle_lock(&path, true);
        drop(inherited);
        drop(restore.expect("a released writer must not block offline restore"));
        std::fs::remove_file(path.with_extension("sqlite.lifecycle.lock")).unwrap();
    }

    #[test]
    fn classifier_input_round_trips_per_request_and_duplicate_writes_do_not_replace_it() {
        use token_station_metrics::{
            ClassifierInputDiagnostic, ClassifierInputHandling, ClassifierInputReason,
            ClassifierKind,
        };
        let path = scratch("classifier-input");
        std::fs::remove_file(&path).ok();
        let diagnostics = [
            ClassifierInputDiagnostic {
                classifier: ClassifierKind::Scx,
                handling: ClassifierInputHandling::Full,
                reason: None,
            },
            ClassifierInputDiagnostic {
                classifier: ClassifierKind::Jev,
                handling: ClassifierInputHandling::Reduced,
                reason: Some(ClassifierInputReason::ByteLimit),
            },
            ClassifierInputDiagnostic {
                classifier: ClassifierKind::Scx,
                handling: ClassifierInputHandling::Skipped,
                reason: Some(ClassifierInputReason::TokenLimit),
            },
        ];
        {
            let store = SqliteStore::open(&path).unwrap();
            for (index, diagnostic) in diagnostics.iter().enumerate() {
                let mut record = receipt(&format!("diagnostic-{index}"), index as u64);
                record.classifier_input = Some(*diagnostic);
                if index == 2 {
                    record.status = 503;
                    record.error_code = Some(ErrorCode::UpstreamUnavailable);
                    record.decision = None;
                    record.routing = None;
                    record.attempts = 0;
                    record.attempt_records.clear();
                }
                store.insert(&record).unwrap();
                record.classifier_input = Some(diagnostics[(index + 1) % diagnostics.len()]);
                store.insert(&record).unwrap();
            }
            let connection = store.connection.lock().unwrap();
            for (column, value) in [
                ("classifier", "private-canary"),
                ("handling", "private-canary"),
                ("reason", "private-canary"),
            ] {
                assert!(
                    connection
                        .execute(
                            &format!("UPDATE classifier_inputs SET {column} = ?1"),
                            [value]
                        )
                        .is_err()
                );
            }
        }
        let recent = SqliteStore::recent_receipts(&path, 5).unwrap();
        assert_eq!(recent.len(), 3);
        for row in &recent {
            assert_eq!(
                row.classifier_input,
                Some(diagnostics[usize::try_from(row.started_at_ms).unwrap()])
            );
        }
        let page = SqliteStore::receipt_page(&path, &ReceiptQuery::default(), 10, 0).unwrap();
        assert_eq!(page.items, recent);
        assert!(
            !String::from_utf8_lossy(&std::fs::read(&path).unwrap()).contains("private-canary")
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn v15_classifier_input_migration_preserves_unknown_history_and_is_idempotent() {
        let path = scratch("migrate-v15-classifier-input");
        std::fs::remove_file(&path).ok();
        {
            let connection = rusqlite::Connection::open(&path).unwrap();
            connection.execute_batch(V3_SCHEMA).unwrap();
            for migration in super::MIGRATIONS
                .iter()
                .filter(|migration| (4..=15).contains(&migration.to))
            {
                connection.execute_batch(migration.sql).unwrap();
            }
            connection.pragma_update(None, "user_version", 15).unwrap();
            connection.execute("INSERT INTO requests (request_id,started_at_ms,latency_ms,protocol,requested_model,stream,status,attempts) VALUES ('legacy-input',1,2,'openai','auto',0,200,0)", []).unwrap();
        }
        for _ in 0..2 {
            let rows = SqliteStore::recent_receipts(&path, 5).unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].classifier_input, None);
            assert_eq!(rows[0].request_id, "legacy-input");
            assert_eq!(rows[0].latency_ms, 2);
            let json = serde_json::to_value(&rows[0]).unwrap();
            let old_view: token_station_metrics::ReceiptView =
                serde_json::from_value(json).unwrap();
            assert_eq!(old_view.classifier_input, None);
        }
        let backup = path.with_extension("v15.bak");
        let connection = rusqlite::Connection::open(&backup).unwrap();
        let version: u32 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 15);
        let table_count: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'classifier_inputs'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(table_count, 0);
        drop(connection);
        std::fs::remove_file(path).ok();
        std::fs::remove_file(backup).ok();
    }

    use super::{ReceiptQuery, SqliteStore, recent_receipts};
    use token_station_metrics::{
        AttemptRecord, ConversionOutcome, ConversionRecord, ConversionStage, CostKind,
        DecisionRecord, ProviderCallEngine, QuotaDecisionSnapshot, RecordedDecidedBy, Recorder,
        RequestRecord, RoutingRecord,
    };
    use token_station_protocol::{ErrorCode, StreamOutcome, Usage};
    use token_station_router_core::RequestFeatures;

    const V3_SCHEMA: &str = "
        CREATE TABLE requests (
            id INTEGER PRIMARY KEY,
            request_id TEXT NOT NULL DEFAULT '',
            started_at_ms INTEGER NOT NULL,
            latency_ms INTEGER NOT NULL,
            protocol TEXT NOT NULL,
            requested_model TEXT NOT NULL,
            stream INTEGER NOT NULL,
            status INTEGER NOT NULL,
            error_code TEXT,
            attempts INTEGER NOT NULL,
            upstream TEXT,
            model TEXT,
            pool TEXT,
            tier TEXT,
            rule_id TEXT,
            hint_kind TEXT,
            hint_value TEXT,
            heuristic_score INTEGER,
            heuristic_threshold INTEGER,
            fallbacks INTEGER,
            est_input_tokens INTEGER,
            message_count INTEGER,
            tool_count INTEGER,
            has_images INTEGER,
            requires_json_schema INTEGER,
            code_block_count INTEGER,
            requested_max_output_tokens INTEGER,
            hint_count INTEGER,
            input_tokens INTEGER,
            output_tokens INTEGER,
            cache_read_tokens INTEGER,
            cache_write_tokens INTEGER,
            reasoning_tokens INTEGER,
            cost_micros INTEGER,
            price_version INTEGER
        );
        CREATE UNIQUE INDEX requests_request_id
            ON requests (request_id) WHERE request_id <> '';
        PRAGMA user_version = 3;
    ";

    #[test]
    fn v13_migration_preserves_unknown_presence_and_new_receipts_keep_ttl_detail() {
        let path = scratch("migrate-v13-observation");
        std::fs::remove_file(&path).ok();
        {
            let connection = rusqlite::Connection::open(&path).unwrap();
            connection.execute_batch(V3_SCHEMA).unwrap();
            for migration in super::MIGRATIONS
                .iter()
                .filter(|migration| (4..=13).contains(&migration.to))
            {
                connection.execute_batch(migration.sql).unwrap();
            }
            connection.execute("INSERT INTO requests (request_id,started_at_ms,latency_ms,protocol,requested_model,stream,status,attempts,input_tokens,output_tokens,cache_write_tokens) VALUES ('old',1,1,'openai','m',0,200,1,10,2,0)", []).unwrap();
            connection.pragma_update(None, "user_version", 13).unwrap();
        }
        let store = SqliteStore::open(&path).unwrap();
        let mut value = receipt("new", 2);
        value.usage_observation = Some(token_station_metrics::UsageObservation {
            input_tokens: Some(40),
            output_tokens: Some(2),
            cache_write_tokens: Some(30),
            cache_write_5m_tokens: Some(10),
            cache_write_1h_tokens: Some(20),
            ..token_station_metrics::UsageObservation::default()
        });
        value
            .usage_observation
            .unwrap()
            .apply(value.usage.as_mut().unwrap());
        store.record(&value);
        let receipts = store.read_recent(5).unwrap();
        assert_eq!(receipts[0].usage_observation, value.usage_observation);
        assert_eq!(receipts[0].usage.unwrap().cache_write_1h_tokens, 20);
        assert_eq!(receipts[1].usage_observation, None);
        assert_eq!(receipts[1].usage.unwrap().cache_write_tokens, 0);
        drop(store);
        std::fs::remove_file(path.with_extension("v13.bak")).ok();
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn task_scope_survives_storage_and_v16_rows_keep_unknown_scope() {
        let path = scratch("task-scope-v17");
        std::fs::remove_file(&path).ok();
        {
            let store = SqliteStore::open(&path).unwrap();
            let old = receipt("old-task", 1);
            store.record(&old);
            let connection = store.connection.lock().unwrap();
            connection
                .execute_batch(
                    "ALTER TABLE decisions DROP COLUMN task_tokens;
                ALTER TABLE decisions DROP COLUMN task_code_block_count;
                ALTER TABLE decisions DROP COLUMN task_message_count;
                ALTER TABLE requests DROP COLUMN subscription_billing;
                PRAGMA user_version = 16;",
                )
                .unwrap();
        }
        let store = SqliteStore::open(&path).unwrap();
        let old = store.read_recent(5).unwrap();
        assert_eq!(old[0].decision.as_ref().unwrap().features.task_tokens, None);
        let mut current = receipt("new-task", 2);
        let features = &mut current.decision.as_mut().unwrap().features;
        features.task_tokens = Some(7);
        features.task_code_block_count = Some(0);
        features.task_message_count = Some(1);
        store.record(&current);
        let rows = store.read_recent(5).unwrap();
        assert_eq!(rows[0].decision, current.decision);
        assert!(path.with_extension("v16.bak").exists());
        drop(store);
        std::fs::remove_file(path.with_extension("v16.bak")).ok();
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn v18_receipts_survive_root_rpc_reason_migration() {
        let path = scratch("root-rpc-v19");
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("v18.bak")).ok();
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(include_str!("../tests/fixtures/metrics-v18.sql"))
            .unwrap();
        connection.execute_batch("INSERT INTO requests (request_id,started_at_ms,latency_ms,protocol,requested_model,stream,status,attempts) VALUES ('old-rpc-history',1,12,'openai-chat-completions','auto',0,200,1);
            INSERT INTO attempts (request_id,ordinal,upstream,model,latency_ms,http_status,stream_outcome,provider_call_engine,south_fallback_reason,fallback_allowed) VALUES ('old-rpc-history',1,'historical-upstream','historical-model',12,200,'complete','legacy','headers',0);").unwrap();
        let before = super::read_attempts(&connection, "old-rpc-history").unwrap();
        drop(connection);
        let store = SqliteStore::open(&path).unwrap();
        let old_rows = store.read_recent(5).unwrap();
        assert_eq!(old_rows.len(), 1);
        assert_eq!(old_rows[0].attempt_records, before);
        let mut new = receipt("new-rpc-history", 2);
        new.attempt_records[0].south_fallback_reason =
            Some(token_station_metrics::SouthFallbackReason::RootRpcPath);
        store.record(&new);
        let rows = store.read_recent(5).unwrap();
        assert_eq!(
            rows.len(),
            2,
            "the new reason must not discard the whole request transaction"
        );
        assert_eq!(
            rows[0].attempt_records[0].south_fallback_reason,
            Some(token_station_metrics::SouthFallbackReason::RootRpcPath)
        );
        assert_eq!(&rows[1..], old_rows.as_slice());
        assert!(path.with_extension("v18.bak").exists());
        assert!(
            store
                .connection
                .lock()
                .unwrap()
                .execute(
                    "UPDATE attempts SET south_fallback_reason='unknown-new-reason'",
                    []
                )
                .is_err()
        );
        drop(store);
        std::fs::remove_file(path.with_extension("v18.bak")).unwrap();
        std::fs::remove_file(path).unwrap();
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("ts-store-{}-{name}.sqlite", std::process::id()))
    }

    fn receipt(request_id: &str, started_at_ms: u64) -> RequestRecord {
        let features = RequestFeatures {
            estimated_input_tokens: 42,
            conversation_tokens: 30,
            tool_count: 1,
            technical_term_count: 3,
            ..RequestFeatures::default()
        };
        let original = DecisionRecord {
            upstream: "primary".to_owned(),
            model: "model-a".to_owned(),
            pool: "main".to_owned(),
            decided_by: RecordedDecidedBy::Default,
            fallbacks: 1,
            features,
            quota: None,
        };
        let mut record = RequestRecord::begin(started_at_ms, "openai-chat-completions");
        record.request_id = request_id.to_owned();
        record.agent_id = Some("codex".to_owned());
        record.running_revision = Some(7);
        record.requested_model = "auto".to_owned();
        record.status = 200;
        record.attempts = 2;
        record.routing = Some(RoutingRecord {
            upstream: "fallback".to_owned(),
            model: "model-b".to_owned(),
            pool: "main".to_owned(),
            decided_by: RecordedDecidedBy::Default,
            fallbacks: 1,
            features,
        });
        record.decision = Some(original);
        record.attempt_records = vec![
            AttemptRecord {
                ordinal: 1,
                upstream: "primary".to_owned(),
                model: "model-a".to_owned(),
                latency_ms: 12,
                http_status: Some(503),
                error_code: Some(ErrorCode::UpstreamUnavailable),
                stream_outcome: Some(StreamOutcome::FailedBeforeOutput),
                provider_call_engine: ProviderCallEngine::Legacy,
                south_fallback_reason: None,
                fallback_allowed: true,
            },
            AttemptRecord {
                ordinal: 2,
                upstream: "fallback".to_owned(),
                model: "model-b".to_owned(),
                latency_ms: 24,
                http_status: Some(200),
                error_code: None,
                stream_outcome: Some(StreamOutcome::Complete),
                provider_call_engine: ProviderCallEngine::SouthV1Buffered,
                south_fallback_reason: None,
                fallback_allowed: false,
            },
        ];
        record.conversion_reports = vec![
            ConversionRecord {
                ordinal: 1,
                stage: ConversionStage::InboundNormalize,
                source_protocol: "openai-chat-completions".to_owned(),
                target_protocol: "token-station-chat".to_owned(),
                succeeded: true,
                outcome: ConversionOutcome::Succeeded,
                error_code: None,
                reason_code: None,
                reason_detail: None,
            },
            ConversionRecord {
                ordinal: 2,
                stage: ConversionStage::ProviderResponse,
                source_protocol: "openai-compatible".to_owned(),
                target_protocol: "token-station-chat".to_owned(),
                succeeded: true,
                outcome: ConversionOutcome::Succeeded,
                error_code: None,
                reason_code: None,
                reason_detail: None,
            },
        ];
        record.usage = Some(Usage {
            input_tokens: 8,
            output_tokens: 3,
            ..Usage::default()
        });
        record.cost_kind = CostKind::Estimated;
        record.cost_micros = Some(11);
        record.price_version = Some(2);
        record
    }

    #[test]
    fn first_start_creates_the_schema_and_records_survive_reopen() {
        let path = scratch("create");
        std::fs::remove_file(&path).ok();

        {
            let store = SqliteStore::open(&path).expect("creates");
            let mut record = RequestRecord::begin(1_752_000_000_000, "openai-chat-completions");
            record.requested_model = "auto".to_owned();
            record.status = 200;
            record.attempts = 1;
            store.record(&record);
        }

        let store = SqliteStore::open(&path).expect("reopens at the same version");
        let count: i64 = store
            .connection
            .lock()
            .expect("lock")
            .query_row("SELECT count(*) FROM requests", [], |row| row.get(0))
            .expect("counts");
        assert_eq!(count, 1);

        std::fs::remove_file(path).ok();
    }

    #[test]
    fn classifier_decisions_round_trip_without_diagnostic_payloads() {
        let path = scratch("classifier-decision");
        std::fs::remove_file(&path).ok();
        let mut record = receipt("classifier-new", 10);
        record.decision.as_mut().unwrap().decided_by = RecordedDecidedBy::Classifier;
        record.routing.as_mut().unwrap().decided_by = RecordedDecidedBy::Classifier;
        {
            let store = SqliteStore::open(&path).expect("creates");
            store.record(&record);
            let connection = store.connection.lock().expect("lock");
            let details: (String, i64) = connection
                .query_row(
                    "SELECT decision_kind,
                    (rule_id IS NULL AND hint_kind IS NULL AND hint_value IS NULL
                     AND heuristic_score IS NULL AND heuristic_threshold IS NULL)
                 FROM decisions WHERE request_id = 'classifier-new'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .expect("classifier decision persists");
            assert_eq!(details, ("classifier".to_owned(), 1));
            let flat_reason: String = connection
                .query_row(
                    "SELECT tier FROM requests WHERE request_id = 'classifier-new'",
                    [],
                    |row| row.get(0),
                )
                .expect("flat routing reason persists");
            assert_eq!(flat_reason, "classifier");
        }
        let receipts = recent_receipts(&path, 10).expect("reads after reopening");
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].decision, record.decision);
        std::fs::remove_file(path).ok();
    }

    #[test]
    #[allow(
        clippy::too_many_lines,
        reason = "Keep the historical schema fixture and preservation assertions together."
    )]
    fn v14_classifier_migration_preserves_complete_existing_receipts() {
        let path = scratch("migrate-v14-classifier");
        std::fs::remove_file(&path).ok();
        let old_receipts = {
            let connection = rusqlite::Connection::open(&path).expect("opens");
            connection.execute_batch(V3_SCHEMA).expect("v3 schema");
            for migration in super::MIGRATIONS
                .iter()
                .filter(|migration| (4..=14).contains(&migration.to))
            {
                connection
                    .execute_batch(migration.sql)
                    .expect("migrates to v14");
            }
            connection
                .pragma_update(None, "user_version", 14)
                .expect("stamps v14");
            // Temporarily provide new writer columns, then remove them before
            // migration. The on-disk fixture remains an exact v14 schema.
            connection
                .execute_batch(
                    "ALTER TABLE decisions ADD COLUMN task_tokens INTEGER;
                ALTER TABLE decisions ADD COLUMN task_code_block_count INTEGER;
                ALTER TABLE decisions ADD COLUMN task_message_count INTEGER;
                ALTER TABLE requests ADD COLUMN subscription_billing INTEGER NOT NULL DEFAULT 0;",
                )
                .unwrap();
            let store = SqliteStore {
                connection: std::sync::Mutex::new(connection),
                _lifecycle: super::metrics_lifecycle_lock(&path, false).unwrap(),
            };
            let mut old = receipt("old-quota", 1);
            let decision = old.decision.as_mut().unwrap();
            decision.decided_by = RecordedDecidedBy::Quota;
            decision.quota = Some(QuotaDecisionSnapshot {
                reset_ms: Some(123_456),
                remaining_permille: Some(456),
                headroom_permille: 789,
                pressured: true,
                exhausted: false,
            });
            store.record(&old);
            let mut heuristic = receipt("old-heuristic", 2);
            heuristic.decision.as_mut().unwrap().decided_by = RecordedDecidedBy::Heuristic {
                score: 55,
                matched_band_at_least: 22,
            };
            store.record(&heuristic);
            store
                .connection
                .lock()
                .unwrap()
                .execute_batch(
                    "ALTER TABLE decisions DROP COLUMN task_tokens;
                 ALTER TABLE decisions DROP COLUMN task_code_block_count;
                 ALTER TABLE decisions DROP COLUMN task_message_count;
                 ALTER TABLE requests DROP COLUMN subscription_billing;",
                )
                .unwrap();
            // The current reader requires the new diagnostic table. Build its
            // expected view separately while leaving the v14 fixture untouched.
            let reference_path = scratch("migrate-v14-reference");
            std::fs::remove_file(&reference_path).ok();
            let reference = SqliteStore::open(&reference_path).expect("reference store");
            reference.record(&old);
            reference.record(&heuristic);
            let expected = reference.read_recent(10).expect("reference receipts read");
            drop(reference);
            std::fs::remove_file(reference_path).ok();
            expected
        };
        assert_eq!(old_receipts.len(), 2);
        {
            let store = SqliteStore::open(&path).expect("v14 migrates");
            assert_eq!(
                store.read_recent(10).expect("migrated receipts read"),
                old_receipts
            );
            let mut new = receipt("new-classifier", 3);
            new.decision.as_mut().unwrap().decided_by = RecordedDecidedBy::Classifier;
            store.record(&new);
            let receipts = store.read_recent(10).expect("all receipts read");
            assert_eq!(receipts.len(), 3);
            assert_eq!(receipts[0].decision, new.decision);
            assert_eq!(&receipts[1..], old_receipts.as_slice());
            let connection = store.connection.lock().expect("lock");
            let version: u32 = connection
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .unwrap();
            assert_eq!(version, super::SCHEMA_VERSION);
            assert!(connection.execute(
                "UPDATE decisions SET decision_kind = 'unrecognized' WHERE request_id = 'new-classifier'", []
            ).is_err(), "the widened enum remains closed");
        }
        let backup = path.with_extension("v14.bak");
        let backup_connection = rusqlite::Connection::open(&backup).expect("backup exists");
        let old_version: u32 = backup_connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(old_version, 14);
        drop(backup_connection);
        let store = SqliteStore::open(&path).expect("reopens without another migration");
        assert_eq!(store.read_recent(10).unwrap().len(), 3);
        drop(store);
        std::fs::remove_file(path).ok();
        std::fs::remove_file(backup).ok();
    }

    #[test]
    fn a_quota_decision_snapshot_round_trips_through_the_store() {
        let path = scratch("quota-decision");
        std::fs::remove_file(&path).ok();

        {
            let store = SqliteStore::open(&path).expect("creates");
            let mut record = RequestRecord::begin(1_752_000_000_000, "openai-chat-completions");
            record.request_id = "req_1752000000000_9".to_owned();
            record.requested_model = "auto".to_owned();
            record.status = 200;
            record.attempts = 1;
            record.decision = Some(DecisionRecord {
                upstream: "claude_pro".to_owned(),
                model: "claude".to_owned(),
                pool: "quota".to_owned(),
                decided_by: RecordedDecidedBy::Quota,
                fallbacks: 1,
                features: RequestFeatures::default(),
                quota: Some(QuotaDecisionSnapshot {
                    reset_ms: Some(1_200_000),
                    remaining_permille: Some(640),
                    headroom_permille: 900,
                    pressured: false,
                    exhausted: false,
                }),
            });
            store.record(&record);
        }

        let receipts = recent_receipts(&path, 10).expect("reads");
        assert_eq!(receipts.len(), 1);
        let quota = receipts[0]
            .decision
            .as_ref()
            .and_then(|decision| decision.quota.as_ref())
            .expect("the quota snapshot survives write + read");
        assert_eq!(quota.reset_ms, Some(1_200_000));
        assert_eq!(quota.remaining_permille, Some(640));
        assert_eq!(quota.headroom_permille, 900);
        assert!(!quota.pressured);
        assert!(!quota.exhausted);

        std::fs::remove_file(path).ok();
    }

    #[test]
    fn the_same_accounting_id_written_twice_is_one_row() {
        let path = scratch("dedup");
        std::fs::remove_file(&path).ok();

        let store = SqliteStore::open(&path).expect("creates");
        let record = receipt("req_1752000000000_7", 1_752_000_000_000);
        // A rebuild of a derived table replays the same record.
        store.record(&record);
        let mut replay = record.clone();
        replay.attempt_records.push(AttemptRecord {
            ordinal: 3,
            upstream: "must_not_land".to_owned(),
            model: "must_not_land".to_owned(),
            latency_ms: 1,
            http_status: None,
            error_code: Some(ErrorCode::Internal),
            stream_outcome: None,
            provider_call_engine: ProviderCallEngine::Legacy,
            south_fallback_reason: None,
            fallback_allowed: false,
        });
        store.record(&replay);

        let connection = store.connection.lock().expect("lock");
        for (table, expected) in [
            ("requests", 1_i64),
            ("decisions", 1),
            ("attempts", 2),
            ("conversion_reports", 2),
        ] {
            let count: i64 = connection
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("counts");
            assert_eq!(count, expected, "{table} is idempotent");
        }

        std::fs::remove_file(path).ok();
    }

    #[test]
    fn a_v3_store_is_migrated_with_a_backup_and_legacy_rows_stay_readable() {
        let path = scratch("migrate");
        std::fs::remove_file(&path).ok();

        {
            let connection = rusqlite::Connection::open(&path).expect("opens");
            connection.execute_batch(V3_SCHEMA).expect("v3 schema");
            connection
                .execute(
                    "INSERT INTO requests (
                    request_id, started_at_ms, latency_ms, protocol, requested_model,
                    stream, status, attempts, upstream, model, pool, tier, fallbacks,
                    input_tokens, output_tokens, cost_micros, price_version
                 ) VALUES ('', 10, 9, 'legacy', 'auto', 0, 200, 3,
                           'old', 'old-model', 'main', 'default', 1, 4, 2, 0, 1)",
                    [],
                )
                .expect("legacy row");
            connection
                .execute(
                    "INSERT INTO requests (
                    request_id, started_at_ms, latency_ms, protocol, requested_model,
                    stream, status, attempts, cost_micros, price_version
                 ) VALUES ('old-priced', 11, 8, 'legacy', 'auto', 0, 200, 1, 25, 3)",
                    [],
                )
                .expect("priced legacy row");
        }

        let store = SqliteStore::open(&path).expect("migrates");
        {
            let connection = store.connection.lock().expect("lock");
            let version: u32 = connection
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .expect("version");
            assert_eq!(version, super::SCHEMA_VERSION, "brought up to current");
            for table in [
                "requests",
                "decisions",
                "attempts",
                "conversion_reports",
                "classifier_inputs",
            ] {
                let exists: i64 = connection
                    .query_row(
                        "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?1",
                        [table],
                        |row| row.get(0),
                    )
                    .expect("schema query");
                assert_eq!(exists, 1, "{table} exists");
            }
        }

        let backup = path.with_extension("v3.bak");
        assert!(
            backup.exists(),
            "the pre-migration database was backed up first"
        );

        drop(store);
        let recent = recent_receipts(&path, 99).expect("legacy receipts read");
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].request_id, "old-priced");
        assert_eq!(recent[0].cost_kind, CostKind::Estimated);
        assert_eq!(recent[0].cost_micros, Some(25));
        assert!(recent[0].attempt_records.is_empty());
        assert!(recent[0].conversion_reports.is_empty());
        assert_eq!(recent[1].attempts, 3);
        assert_eq!(recent[1].cost_kind, CostKind::Estimated);
        assert_eq!(recent[1].cost_micros, Some(0));
        assert_eq!(recent[1].price_version, Some(1));
        assert!(recent[1].request_id.starts_with("legacy-"));
        let legacy_json = serde_json::to_value(&recent[1]).expect("receipt serializes");
        assert!(legacy_json["decision"].is_null());
        assert_eq!(legacy_json["attempt_records"], serde_json::json!([]));
        assert_eq!(legacy_json["conversion_reports"], serde_json::json!([]));

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(&backup).ok();
    }

    #[test]
    fn a_v8_attempt_migrates_to_an_explicit_unknown_provider_call_engine() {
        let path = scratch("migrate-v8-engine");
        std::fs::remove_file(&path).ok();
        {
            let connection = rusqlite::Connection::open(&path).expect("opens");
            connection.execute_batch(V3_SCHEMA).expect("v3 schema");
            for migration in super::MIGRATIONS
                .iter()
                .filter(|migration| (4..=8).contains(&migration.to))
            {
                connection
                    .execute_batch(migration.sql)
                    .expect("migrates to v8");
            }
            connection
                .execute(
                    "INSERT INTO attempts (
                        request_id, ordinal, upstream, model, latency_ms, fallback_allowed
                     ) VALUES ('legacy-attempt', 1, 'old', 'old-model', 7, 0)",
                    [],
                )
                .expect("v8 attempt inserts");
            connection
                .pragma_update(None, "user_version", 8)
                .expect("stamps v8");
        }

        let store = SqliteStore::open(&path).expect("v8 migrates");
        let engine: String = store
            .connection
            .lock()
            .expect("lock")
            .query_row(
                "SELECT provider_call_engine FROM attempts WHERE request_id='legacy-attempt'",
                [],
                |row| row.get(0),
            )
            .expect("engine reads");
        assert_eq!(engine, "unknown");

        drop(store);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("v8.bak")).ok();
    }

    #[test]
    fn a_v9_store_preserves_existing_engines_and_admits_south_streaming() {
        let path = scratch("migrate-v9-streaming-engine");
        std::fs::remove_file(&path).ok();
        {
            let connection = rusqlite::Connection::open(&path).expect("opens");
            connection.execute_batch(V3_SCHEMA).expect("v3 schema");
            for migration in super::MIGRATIONS
                .iter()
                .filter(|migration| (4..=9).contains(&migration.to))
            {
                connection
                    .execute_batch(migration.sql)
                    .expect("migrates to v9");
            }
            connection
                .execute(
                    "INSERT INTO attempts (
                        request_id, ordinal, upstream, model, latency_ms,
                        provider_call_engine, fallback_allowed
                     ) VALUES
                        ('legacy-attempt', 1, 'old', 'old-model', 7, 'legacy', 0),
                        ('buffered-attempt', 1, 'old', 'old-model', 8, 'south_v1_buffered', 0)",
                    [],
                )
                .expect("v9 attempts insert");
            connection
                .pragma_update(None, "user_version", 9)
                .expect("stamps v9");
        }

        let store = SqliteStore::open(&path).expect("v9 migrates");
        {
            let connection = store.connection.lock().expect("lock");
            let version: u32 = connection
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .expect("version");
            assert_eq!(version, super::SCHEMA_VERSION);
            let mut engines = connection
                .prepare("SELECT provider_call_engine FROM attempts ORDER BY request_id")
                .expect("query prepares")
                .query_map([], |row| row.get::<_, String>(0))
                .expect("query runs")
                .collect::<Result<Vec<_>, _>>()
                .expect("engines read");
            engines.sort();
            assert_eq!(engines, ["legacy", "south_v1_buffered"]);
            connection
                .execute(
                    "INSERT INTO attempts (
                        request_id, ordinal, upstream, model, latency_ms,
                        provider_call_engine, fallback_allowed
                     ) VALUES ('streaming-attempt', 1, 'new', 'new-model', 9,
                               'south_v1_streaming', 0)",
                    [],
                )
                .expect("v10 admits South streaming engine");
        }

        drop(store);
        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("v9.bak")).ok();
    }

    #[test]
    #[allow(clippy::too_many_lines)] // the released schema fixture is intentionally complete
    fn v12_history_keeps_provider_reported_semantics_and_is_not_repriced() {
        use std::collections::BTreeMap;

        use crate::pricing::{ModelPrice, PriceTable};

        let path = scratch("migrate-v12-usage-semantics");
        std::fs::remove_file(&path).ok();
        {
            let connection = rusqlite::Connection::open(&path).expect("opens");
            connection.execute_batch(V3_SCHEMA).expect("v3 schema");
            for migration in super::MIGRATIONS
                .iter()
                .filter(|migration| (4..=12).contains(&migration.to))
            {
                connection
                    .execute_batch(migration.sql)
                    .expect("migrates to v12");
            }
            connection
                .execute(
                    "INSERT INTO requests (
                        request_id, started_at_ms, latency_ms, protocol, requested_model,
                        stream, status, attempts, upstream, model,
                        input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
                        cost_kind
                     ) VALUES (
                        'released-row', 1, 1, 'anthropic-messages', 'claude',
                        0, 200, 1, 'anthropic-account', 'claude',
                        30, 5, 100, 20, 'unknown'
                     )",
                    [],
                )
                .expect("released row");
            connection
                .pragma_update(None, "user_version", 12)
                .expect("stamps v12");
        }

        let store = SqliteStore::open(&path).expect("v12 migrates");
        let legacy_semantics: String = store
            .connection
            .lock()
            .expect("lock")
            .query_row(
                "SELECT usage_semantics FROM requests WHERE request_id='released-row'",
                [],
                |row| row.get(0),
            )
            .expect("legacy semantics reads");
        assert_eq!(legacy_semantics, "provider_reported_v1");

        let mut canonical = receipt("canonical-row", 2);
        canonical.routing.as_mut().expect("routing").model = "claude".to_owned();
        canonical.usage = Some(Usage {
            input_tokens: 150,
            output_tokens: 0,
            cache_read_tokens: 100,
            cache_write_tokens: 20,
            ..Usage::default()
        });
        canonical.cost_kind = CostKind::Unknown;
        canonical.cost_micros = None;
        canonical.price_version = None;
        store.record(&canonical);
        let receipts = store.read_recent(5).expect("receipt semantics read");
        assert_eq!(
            receipts
                .iter()
                .find(|receipt| receipt.request_id == "released-row")
                .expect("legacy receipt")
                .usage_semantics,
            token_station_metrics::UsageSemantics::ProviderReportedV1
        );
        drop(store);

        let pricing = PriceTable {
            version: 7,
            models: BTreeMap::from([(
                "claude".to_owned(),
                ModelPrice {
                    cache_write_5m_per_mtok: None,
                    cache_write_1h_per_mtok: None,
                    input_per_mtok: 3_000_000,
                    output_per_mtok: 15_000_000,
                    cache_read_per_mtok: 300_000,
                    cache_write_per_mtok: 3_750_000,
                    reasoning_per_mtok: None,
                },
            )]),
        };
        assert_eq!(
            SqliteStore::backfill_unknown_costs(&path, &pricing).expect("backfills"),
            1,
            "only the canonical row can be repriced"
        );

        let connection = rusqlite::Connection::open(&path).expect("reopens");
        let rows = connection
            .prepare(
                "SELECT request_id, usage_semantics, cost_kind, cost_micros
                   FROM requests ORDER BY request_id",
            )
            .expect("prepares")
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                ))
            })
            .expect("queries")
            .collect::<Result<Vec<_>, _>>()
            .expect("decodes");
        assert_eq!(
            rows,
            vec![
                (
                    "canonical-row".to_owned(),
                    "canonical_total_v2".to_owned(),
                    "estimated".to_owned(),
                    Some(195),
                ),
                (
                    "released-row".to_owned(),
                    "provider_reported_v1".to_owned(),
                    "unknown".to_owned(),
                    None,
                ),
            ]
        );

        std::fs::remove_file(&path).ok();
        std::fs::remove_file(path.with_extension("v12.bak")).ok();
    }

    #[test]
    fn a_child_failure_rolls_the_whole_receipt_back() {
        let path = scratch("transaction-rollback");
        std::fs::remove_file(&path).ok();
        let store = SqliteStore::open(&path).expect("creates");
        let mut record = receipt("req-rollback", 1);
        record.classifier_input = Some(super::ClassifierInputDiagnostic {
            classifier: super::ClassifierKind::Jev,
            handling: super::ClassifierInputHandling::Reduced,
            reason: Some(super::ClassifierInputReason::ByteLimit),
        });
        record.attempt_records[1].ordinal = record.attempt_records[0].ordinal;

        assert!(
            store.insert(&record).is_err(),
            "duplicate child ordinal fails"
        );
        let connection = store.connection.lock().expect("lock");
        for table in [
            "requests",
            "decisions",
            "attempts",
            "conversion_reports",
            "classifier_inputs",
        ] {
            let count: i64 = connection
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .expect("counts");
            assert_eq!(count, 0, "{table} rolled back");
        }
        drop(connection);
        std::fs::remove_file(path).ok();
    }

    /// End-to-end proof for the catalogue: a row a v1.2.4 gateway wrote must
    /// survive the read path this release uses.
    ///
    /// The unit tests next to the schema compare two lists. This one inserts
    /// the actual token into the actual table and calls the actual reader,
    /// because the bug was never in the lists — it was that
    /// `SouthFallbackReason::parse` returning `None` turned one stale column
    /// into a failed row read, and `recent_receipts` is what the desktop usage
    /// view and `stats` call.
    #[test]
    fn a_retired_fallback_reason_from_a_v1_2_4_database_still_reads() {
        let path = scratch("retired-reason");
        std::fs::remove_file(&path).ok();
        let store = SqliteStore::open(&path).expect("creates");
        store.record(&receipt("req-legacy", 100));

        for retired in token_station_metrics::SouthFallbackReason::RETIRED {
            store
                .connection
                .lock()
                .expect("lock")
                .execute(
                    "UPDATE attempts SET provider_call_engine = 'legacy', \
                     south_fallback_reason = ?1",
                    [retired.as_str()],
                )
                .unwrap_or_else(|error| {
                    panic!(
                        "the schema CHECK must accept `{}`, which v1.2.4 wrote: {error}",
                        retired.as_str()
                    )
                });

            let recent = recent_receipts(&path, usize::MAX).unwrap_or_else(|error| {
                panic!(
                    "reading a receipt whose attempt says `{}` must not fail: {error}",
                    retired.as_str()
                )
            });
            assert_eq!(recent.len(), 1);
        }

        drop(store);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn recent_receipts_are_hard_capped_ordered_and_include_timelines() {
        let path = scratch("recent");
        std::fs::remove_file(&path).ok();
        let store = SqliteStore::open(&path).expect("creates");
        for index in 0..7 {
            store.record(&receipt(&format!("req-{index}"), 100 + index));
        }
        drop(store);

        let recent = recent_receipts(&path, usize::MAX).expect("reads");
        assert_eq!(recent.len(), 5, "backend hard cap");
        assert_eq!(recent[0].request_id, "req-6");
        assert_eq!(recent[4].request_id, "req-2");
        let newest = &recent[0];
        assert_eq!(newest.agent_id.as_deref(), Some("codex"));
        assert_eq!(
            newest.attempt_records[0].provider_call_engine,
            ProviderCallEngine::Legacy
        );
        assert_eq!(
            newest.attempt_records[1].provider_call_engine,
            ProviderCallEngine::SouthV1Buffered
        );
        assert_eq!(newest.running_revision, Some(7));
        assert_eq!(newest.attempts, 2);
        assert_eq!(newest.attempt_records.len(), 2);
        assert_eq!(newest.attempt_records[0].ordinal, 1);
        assert_eq!(newest.conversion_reports.len(), 2);
        assert_eq!(newest.decision.as_ref().unwrap().upstream, "primary");
        assert_eq!(newest.routing.as_ref().unwrap().upstream, "fallback");
        assert_eq!(newest.cost_kind, CostKind::Estimated);
        assert_eq!(newest.cost_micros, Some(11));

        std::fs::remove_file(path).ok();
    }

    #[test]
    fn an_explicit_free_price_is_persisted_instead_of_becoming_unknown() {
        let path = scratch("free-cost");
        std::fs::remove_file(&path).ok();
        let store = SqliteStore::open(&path).expect("creates");
        let mut record = receipt("req-cost", 1);
        record.cost_kind = CostKind::Estimated;
        record.cost_micros = Some(0);
        record.price_version = Some(9);
        store.record(&record);

        let (kind, cost, version): (String, Option<i64>, Option<u32>) = store
            .connection
            .lock()
            .expect("lock")
            .query_row(
                "SELECT cost_kind, cost_micros, price_version FROM requests",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("reads");
        assert_eq!(kind, "estimated");
        assert_eq!(cost, Some(0));
        assert_eq!(version, Some(9));

        let mut invalid = receipt("req-negative-cost", 2);
        invalid.cost_kind = CostKind::Estimated;
        invalid.cost_micros = Some(-1);
        invalid.price_version = Some(9);
        store.record(&invalid);
        let (kind, cost, version): (String, Option<i64>, Option<u32>) = store
            .connection
            .lock()
            .expect("lock")
            .query_row(
                "SELECT cost_kind, cost_micros, price_version FROM requests WHERE request_id = ?1",
                ["req-negative-cost"],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("reads invalid shape");
        assert_eq!((kind.as_str(), cost, version), ("unknown", None, None));

        std::fs::remove_file(path).ok();
    }

    #[test]
    fn builtin_prices_backfill_only_previously_unknown_receipts() {
        let path = scratch("price-backfill");
        std::fs::remove_file(&path).ok();
        let store = SqliteStore::open(&path).expect("creates");
        let mut unknown = receipt("req-unpriced", 1);
        unknown.routing.as_mut().unwrap().model = "deepseek-v4-pro".to_owned();
        unknown.usage = Some(Usage {
            input_tokens: 1_000_000,
            ..Usage::default()
        });
        unknown.cost_kind = CostKind::Unknown;
        unknown.cost_micros = None;
        unknown.price_version = None;
        store.record(&unknown);

        let mut existing = unknown.clone();
        existing.request_id = "req-existing".to_owned();
        existing.started_at_ms = 2;
        existing.cost_kind = CostKind::Actual;
        existing.cost_micros = Some(123);
        existing.price_version = None;
        store.record(&existing);
        drop(store);

        let updated =
            SqliteStore::backfill_unknown_costs(&path, &crate::pricing::PriceTable::builtin())
                .expect("backfills");
        assert_eq!(updated, 1);

        let store = SqliteStore::open(&path).expect("reopens");
        let rows: Vec<(String, String, Option<i64>, Option<u32>)> = {
            let connection = store.connection.lock().expect("lock");
            let mut statement = connection
                .prepare(
                    "SELECT request_id, cost_kind, cost_micros, price_version
                       FROM requests ORDER BY request_id",
                )
                .expect("prepares");
            statement
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })
                .expect("queries")
                .collect::<Result<_, _>>()
                .expect("decodes")
        };
        assert_eq!(
            rows,
            vec![
                (
                    "req-existing".to_owned(),
                    "actual".to_owned(),
                    Some(123),
                    None
                ),
                (
                    "req-unpriced".to_owned(),
                    "estimated".to_owned(),
                    Some(435_000),
                    Some(1),
                ),
            ],
        );

        std::fs::remove_file(path).ok();
    }

    #[test]
    fn backfill_keeps_invalid_cache_and_incomplete_usage_unknown() {
        let path = scratch("invalid-usage-price-backfill");
        std::fs::remove_file(&path).ok();
        let store = SqliteStore::open(&path).expect("creates");
        for (id, cache_read, short, long, observed) in [
            ("invalid-cache", 11, 0, 0, true),
            ("invalid-ttl", 0, 4, 3, true),
            ("invalid-reasoning", 0, 0, 0, true),
            ("invalid-historical-reasoning", 0, 0, 0, false),
            ("missing-observed-output", 0, 0, 0, true),
            ("incomplete-observation", 0, 0, 0, true),
            ("missing-historical-input", 0, 0, 0, false),
            ("missing-historical-output", 0, 0, 0, false),
            ("valid", 0, 2, 3, true),
        ] {
            let mut record = receipt(id, 1);
            record.routing.as_mut().unwrap().model = "deepseek-v4-pro".to_owned();
            record.usage = Some(Usage {
                input_tokens: 10,
                output_tokens: 2,
                cache_read_tokens: cache_read,
                explicit_cache_read_tokens: 0,
                cache_write_tokens: 5,
                cache_write_5m_tokens: short,
                cache_write_1h_tokens: long,
                reasoning_tokens: if id.contains("reasoning") { 100 } else { 2 },
            });
            record.usage_observation =
                observed.then_some(token_station_metrics::UsageObservation {
                    incomplete: id == "incomplete-observation",
                    cost_requires_attempt_pricing: false,
                    input_tokens: Some(10),
                    output_tokens: (id != "missing-observed-output").then_some(2),
                    cache_read_tokens: Some(cache_read),
                    cache_write_tokens: Some(5),
                    cache_write_5m_tokens: Some(short),
                    cache_write_1h_tokens: Some(long),
                    reasoning_tokens: Some(if id.contains("reasoning") { 100 } else { 2 }),
                });
            record.cost_kind = CostKind::Unknown;
            record.cost_micros = None;
            record.price_version = None;
            store.record(&record);
        }
        store
            .connection
            .lock()
            .unwrap()
            .execute_batch(
                "UPDATE requests SET input_tokens = NULL WHERE request_id = 'missing-historical-input';
                 UPDATE requests SET output_tokens = NULL WHERE request_id = 'missing-historical-output';",
            )
            .unwrap();
        drop(store);

        let pricing = crate::pricing::PriceTable::builtin();
        assert_eq!(
            SqliteStore::backfill_unknown_costs(&path, &pricing).unwrap(),
            1
        );
        let store = SqliteStore::open(&path).unwrap();
        let rows = store.read_recent(10).unwrap();
        assert_eq!(rows.len(), 9);
        for row in rows {
            if row.request_id == "valid" {
                assert_eq!(row.cost_kind, CostKind::Estimated);
                assert!(row.cost_micros.is_some());
                assert_eq!(row.price_version, Some(pricing.version));
            } else {
                assert_eq!(
                    (row.cost_kind, row.cost_micros, row.price_version),
                    (CostKind::Unknown, None, None),
                    "{} must stay unknown",
                    row.request_id,
                );
            }
        }
        assert_eq!(
            SqliteStore::backfill_unknown_costs(&path, &pricing).unwrap(),
            0
        );
        drop(store);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn subscription_receipts_never_acquire_api_costs_during_insert_or_backfill() {
        use crate::pricing::{ModelPrice, PriceTable};
        use std::collections::BTreeMap;
        let path = scratch("subscription-price-backfill");
        std::fs::remove_file(&path).ok();
        let store = SqliteStore::open(&path).expect("creates");
        for (id, subscription, initial_kind, initial_cost) in [
            ("plan-unknown", true, CostKind::Unknown, None),
            ("plan-estimate", true, CostKind::Estimated, Some(500)),
            ("plan-zero", true, CostKind::Actual, Some(0)),
            ("api-unknown", false, CostKind::Unknown, None),
        ] {
            let mut record = receipt(id, 1);
            record.subscription_billing = subscription;
            let routing = record.routing.as_mut().unwrap();
            // The name has no subscription prefix. The same model also has an API price.
            routing.upstream = "ordinary-name".into();
            routing.model = "shared-model".into();
            record.usage = Some(Usage {
                input_tokens: 1_000_000,
                output_tokens: 10,
                ..Usage::default()
            });
            record.cost_kind = initial_kind;
            record.cost_micros = initial_cost;
            record.price_version = initial_cost.map(|_| 1);
            store.record(&record);
        }
        drop(store);
        let pricing = PriceTable {
            version: 7,
            models: BTreeMap::from([
                (
                    "shared-model".into(),
                    ModelPrice {
                        input_per_mtok: 200_000,
                        ..ModelPrice::default()
                    },
                ),
                (
                    "ordinary-name/shared-model".into(),
                    ModelPrice {
                        input_per_mtok: 900_000,
                        ..ModelPrice::default()
                    },
                ),
            ]),
        };
        assert_eq!(
            SqliteStore::backfill_unknown_costs(&path, &pricing).unwrap(),
            1
        );
        let rows = SqliteStore::recent_receipts(&path, 10).unwrap();
        for row in rows {
            if row.request_id.starts_with("plan-") {
                assert_eq!(
                    (row.cost_kind, row.cost_micros, row.price_version),
                    (CostKind::Unknown, None, None)
                );
            } else {
                assert_eq!(row.cost_micros, Some(900_000));
            }
        }
        // Reopening and changing the price table cannot classify subscription history as API spend.
        let pricing = PriceTable {
            version: 8,
            models: BTreeMap::from([(
                "shared-model".into(),
                ModelPrice {
                    input_per_mtok: 800_000,
                    ..ModelPrice::default()
                },
            )]),
        };
        assert_eq!(
            SqliteStore::backfill_unknown_costs(&path, &pricing).unwrap(),
            0
        );
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn scoped_prices_backfill_same_model_for_each_recorded_upstream() {
        use std::collections::BTreeMap;

        use crate::pricing::{ModelPrice, PriceTable};

        let path = scratch("scoped-price-backfill");
        std::fs::remove_file(&path).ok();
        let store = SqliteStore::open(&path).expect("creates");
        for (request_id, upstream) in [
            ("req-provider-a", "provider_a"),
            ("req-provider-b", "provider_b"),
        ] {
            let mut record = receipt(request_id, 1);
            let routing = record.routing.as_mut().expect("fixture has routing");
            routing.upstream = upstream.to_owned();
            routing.model = "shared-model".to_owned();
            record.usage = Some(Usage {
                input_tokens: 1_000_000,
                ..Usage::default()
            });
            record.cost_kind = CostKind::Unknown;
            record.cost_micros = None;
            record.price_version = None;
            store.record(&record);
        }
        drop(store);

        let price = |input_per_mtok| ModelPrice {
            input_per_mtok,
            ..ModelPrice::default()
        };
        let pricing = PriceTable {
            version: 9,
            models: BTreeMap::from([
                ("provider_a/shared-model".to_owned(), price(200_000)),
                ("provider_b/shared-model".to_owned(), price(700_000)),
            ]),
        };

        assert_eq!(
            SqliteStore::backfill_unknown_costs(&path, &pricing).expect("backfills"),
            2
        );
        let rows = SqliteStore::recent_receipts(&path, 5).expect("reads receipts");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].cost_micros, Some(700_000));
        assert_eq!(rows[0].price_version, Some(9));
        assert_eq!(rows[1].cost_micros, Some(200_000));
        assert_eq!(rows[1].price_version, Some(9));

        std::fs::remove_file(path).ok();
    }

    #[test]
    fn legacy_receipts_without_upstream_use_the_model_only_price() {
        use std::collections::BTreeMap;

        use crate::pricing::{ModelPrice, PriceTable};

        let path = scratch("legacy-null-upstream-price-backfill");
        std::fs::remove_file(&path).ok();
        let store = SqliteStore::open(&path).expect("creates");
        let mut record = receipt("req-legacy", 1);
        record.routing.as_mut().expect("fixture has routing").model = "legacy-model".to_owned();
        record.usage = Some(Usage {
            input_tokens: 1_000_000,
            ..Usage::default()
        });
        record.cost_kind = CostKind::Unknown;
        record.cost_micros = None;
        record.price_version = None;
        store.record(&record);
        store
            .connection
            .lock()
            .expect("lock")
            .execute(
                "UPDATE requests SET upstream = NULL WHERE request_id = ?1",
                ["req-legacy"],
            )
            .expect("represents a legacy row without upstream identity");
        drop(store);

        let pricing = PriceTable {
            version: 4,
            models: BTreeMap::from([(
                "legacy-model".to_owned(),
                ModelPrice {
                    input_per_mtok: 300_000,
                    ..ModelPrice::default()
                },
            )]),
        };

        assert_eq!(
            SqliteStore::backfill_unknown_costs(&path, &pricing).expect("backfills"),
            1
        );
        let rows = SqliteStore::recent_receipts(&path, 5).expect("reads receipts");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].cost_micros, Some(300_000));
        assert_eq!(rows[0].price_version, Some(4));

        std::fs::remove_file(path).ok();
    }

    #[test]
    fn receipt_page_filters_and_paginates_the_full_ledger() {
        let path = scratch("receipt-page");
        std::fs::remove_file(&path).ok();
        let store = SqliteStore::open(&path).expect("creates");
        for index in 0..6 {
            let mut record = receipt(&format!("req-{index}"), 100 + index);
            record.agent_id = Some(
                if index % 2 == 0 {
                    "codex"
                } else {
                    "claude-code"
                }
                .to_owned(),
            );
            record.status = if index == 4 { 500 } else { 200 };
            record.error_code = if index == 4 {
                Some(ErrorCode::UpstreamUnavailable)
            } else {
                None
            };
            record.routing.as_mut().unwrap().model = if index < 3 {
                "deepseek-v4-pro"
            } else {
                "claude-opus-4.8"
            }
            .to_owned();
            store.record(&record);
        }
        drop(store);

        let page = SqliteStore::receipt_page(
            &path,
            &ReceiptQuery {
                agent_id: Some("codex".to_owned()),
                status: Some("success".to_owned()),
                ..ReceiptQuery::default()
            },
            1,
            1,
        )
        .expect("reads page");

        assert_eq!(page.total, 2);
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].request_id, "req-0");

        std::fs::remove_file(path).ok();
    }

    #[test]
    fn receipt_schema_has_no_generic_content_or_secret_containers() {
        let path = scratch("privacy-schema");
        std::fs::remove_file(&path).ok();
        let store = SqliteStore::open(&path).expect("creates");
        let connection = store.connection.lock().expect("lock");
        let mut statement = connection
            .prepare("SELECT name FROM pragma_table_info(?1) ORDER BY cid")
            .expect("prepares");
        for table in [
            "requests",
            "decisions",
            "attempts",
            "conversion_reports",
            "classifier_inputs",
        ] {
            let columns = statement
                .query_map([table], |row| row.get::<_, String>(0))
                .and_then(Iterator::collect::<Result<Vec<_>, _>>)
                .expect("columns");
            let names = columns.join(" ");
            for forbidden in [
                "prompt",
                "response_body",
                "request_body",
                "raw_header",
                "api_key",
                "secret",
            ] {
                assert!(
                    !names.contains(forbidden),
                    "{table} exposes {forbidden}: {names}"
                );
            }
        }
        drop(statement);
        drop(connection);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn a_database_from_a_newer_schema_is_refused_not_overwritten() {
        let path = scratch("newer");
        std::fs::remove_file(&path).ok();

        {
            let connection = rusqlite::Connection::open(&path).expect("opens");
            connection
                .pragma_update(None, "user_version", 99)
                .expect("stamps");
        }

        let Err(error) = SqliteStore::open(&path) else {
            panic!("version 99 is not ours")
        };
        assert!(error.contains("99"), "{error}");

        std::fs::remove_file(path).ok();
    }

    #[test]
    fn schema_inspection_is_read_only_and_classifies_a_future_database() {
        let path = scratch("inspect-newer");
        {
            let connection = rusqlite::Connection::open(&path).unwrap();
            connection
                .pragma_update(None, "user_version", super::SCHEMA_VERSION + 7)
                .unwrap();
        }
        let before = std::fs::read(&path).unwrap();

        assert_eq!(
            super::inspect_schema(&path).unwrap(),
            super::SchemaCompatibility::Newer {
                found: super::SCHEMA_VERSION + 7,
                supported: super::SCHEMA_VERSION,
            }
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn online_snapshot_copies_a_future_schema_without_migrating_the_source() {
        let path = scratch("snapshot-future");
        let snapshot = path.with_extension("snapshot.sqlite");
        {
            let connection = rusqlite::Connection::open(&path).unwrap();
            connection
                .execute("CREATE TABLE future_data(value TEXT)", [])
                .unwrap();
            connection
                .execute("INSERT INTO future_data VALUES ('kept')", [])
                .unwrap();
            connection
                .pragma_update(None, "user_version", super::SCHEMA_VERSION + 1)
                .unwrap();
        }
        let before = std::fs::read(&path).unwrap();
        super::snapshot_database(&path, &snapshot).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let copied = rusqlite::Connection::open(&snapshot).unwrap();
        assert_eq!(
            copied
                .query_row("SELECT value FROM future_data", [], |row| row
                    .get::<_, String>(0))
                .unwrap(),
            "kept"
        );
        std::fs::remove_file(path).ok();
        std::fs::remove_file(snapshot).ok();
    }
}
