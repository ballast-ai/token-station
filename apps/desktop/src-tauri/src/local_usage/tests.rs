use super::*;
use serde_json::json;

const START: u64 = 1_780_272_000_000; // 2026-06-01T00:00:00Z
const END: u64 = START + 86_400_000;

fn usage_lines(path: &Path, lines: &[serde_json::Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut data = String::new();
    for line in lines {
        data.push_str(&line.to_string());
        data.push('\n');
    }
    fs::write(path, data).unwrap();
    fs::File::open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + std::time::Duration::from_millis(START + 1_000))
        .unwrap();
}

fn fixture(test: &str) -> (TestRoot, UsageRoots) {
    let nonce = getrandom::u64().unwrap();
    let dir = std::env::temp_dir().join(format!("ts-local-usage-{test}-{nonce:016x}"));
    fs::create_dir(&dir).unwrap();
    let roots = UsageRoots::for_home(&dir);
    (TestRoot(dir), roots)
}

struct TestRoot(PathBuf);

impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn codex_matches_dual_written_counts_and_keeps_distinct_calls() {
    let (_temp, roots) = fixture("codex");
    let path = roots
        .codex
        .join("sessions/2026/06/01/rollout-example.jsonl");
    let direct = |at: &str, payload: serde_json::Value| json!({"timestamp": at, "type": "token_usage_record", "payload": payload});
    let count = |at: &str, total_in: u64, total_out: u64| {
        json!({"timestamp": at, "type": "event_msg", "payload": {"type": "token_count",
            "info": {"total_token_usage": {"input_tokens": total_in, "output_tokens": total_out},
                "last_token_usage": {"input_tokens": 10, "output_tokens": 2}}}})
    };
    usage_lines(
        &path,
        &[
            json!({"timestamp": "2026-06-01T00:00:01Z", "type": "session_meta",
            "payload": {"id": "thread-1", "model_provider": "openai"}}),
            json!({"timestamp": "2026-06-01T00:00:01Z", "type": "turn_context",
            "payload": {"turn_id": "turn-1", "model": "gpt-fixture"}}),
            count("2026-06-01T00:00:02Z", 10, 2),
            direct(
                "2026-06-01T00:00:02.010Z",
                json!({
                    "response_id": "resp_123", "turn_id": "turn-1",
                    "usage": {"input_tokens": 10, "output_tokens": 2, "cached_input_tokens": 0},
                    "thread_token_usage": {"input_tokens": 10, "output_tokens": 2}
                }),
            ),
            count("2026-06-01T00:00:03Z", 10, 2),
            count("2026-06-01T00:00:04Z", 20, 4),
            count("2026-06-01T00:00:05Z", 10, 2),
            json!({"timestamp": "2026-06-01T00:00:06Z", "type": "event_msg",
            "payload": {"type": "task_started", "turn_id": "turn-2"}}),
            direct(
                "2026-06-01T00:00:07Z",
                json!({
                    "response_id": "resp_456", "turn_id": "turn-2", "usage": {"input_tokens": 1}
                }),
            ),
        ],
    );
    let result = collect_from(&roots, &["codex".into()], START, END).rows;
    assert_eq!(result.len(), 4);
    assert_eq!(result[0].request_id.as_deref(), Some("resp_123"));
    assert_eq!(result[0].model.as_deref(), Some("gpt-fixture"));
    assert_eq!(result[0].cache_read_tokens, Some(0));
    assert_eq!(result[2].input_tokens, Some(10));
    assert_eq!(result[3].model, None);
    assert_eq!(result[3].output_tokens, None);
    assert!(!result.iter().any(|usage| usage.via_gateway));
}

#[test]
fn codex_large_rollouts_keep_new_responses_and_older_files() {
    use std::io::{Seek, SeekFrom, Write};

    let (_temp, roots) = fixture("codex-large");
    for (name, offset, at) in [
        ("old", 0, "2026-06-01T00:00:01Z"),
        ("large-a", 130 * 1024 * 1024, "2026-06-01T00:00:02Z"),
        ("large-b", 130 * 1024 * 1024, "2026-06-01T00:00:03Z"),
    ] {
        let path = roots
            .codex
            .join(format!("archived_sessions/rollout-{name}.jsonl"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = fs::File::create(path).unwrap();
        if offset > 0 {
            file.seek(SeekFrom::Start(offset)).unwrap();
            file.write_all(b"\n").unwrap();
        }
        writeln!(
            file,
            "{}",
            json!({
                "timestamp": at, "type": "token_usage_record",
                "payload": {"response_id": name, "model": "gpt-fixture",
                  "usage": {"input_tokens": 10, "output_tokens": 2}},
            })
        )
        .unwrap();
        file.set_modified(UNIX_EPOCH + std::time::Duration::from_millis(timestamp(at).unwrap()))
            .unwrap();
    }
    let report = collect_from(&roots, &["codex".into()], START, END);
    assert!(!report.codex_history_partial);
    assert_eq!(
        report
            .rows
            .iter()
            .filter_map(|row| row.request_id.as_deref())
            .collect::<Vec<_>>(),
        ["old", "large-a", "large-b"]
    );

    fs::OpenOptions::new()
        .write(true)
        .open(roots.codex.join("archived_sessions/rollout-old.jsonl"))
        .unwrap()
        .set_len(513 * 1024 * 1024)
        .unwrap();
    let partial = collect_from(&roots, &["codex".into()], START, END);
    assert!(partial.codex_history_partial);
    assert_eq!(partial.rows.len(), 3);
}

#[test]
fn codex_pairs_delayed_checkpoints_before_the_daily_cutoff() {
    let (_temp, roots) = fixture("codex-midnight");
    let path = roots.codex.join("archived_sessions/rollout-dual.jsonl");
    let direct = |at, request_id, total| {
        json!({
            "timestamp": at, "type": "token_usage_record",
            "payload": {"turn_id": "turn", "response_id": request_id,
                "usage": {"input_tokens": 10, "output_tokens": 2, "cached_input_tokens": 8},
                "thread_token_usage": {"input_tokens": total, "output_tokens": 4}},
        })
    };
    let count = |at, total, input| {
        json!({
            "timestamp": at, "type": "event_msg",
            "payload": {"type": "token_count", "info": {
                "last_token_usage": {"input_tokens": input, "output_tokens": 2, "cached_input_tokens": 8},
                "total_token_usage": {"input_tokens": total, "output_tokens": 4}
            }},
        })
    };
    usage_lines(
        &path,
        &[
            json!({"timestamp": "2026-06-01T23:57:00Z", "type": "turn_context",
            "payload": {"turn_id": "turn", "model": "gpt-fixture"}}),
            direct("2026-06-01T23:58:00Z", "first", 70),
            count("2026-06-01T23:58:50Z", 60, 10),
            direct("2026-06-01T23:59:50Z", "second", 80),
            count("2026-06-02T00:00:30Z", 70, 10),
            count("2026-06-02T00:00:35Z", 81, 11),
        ],
    );
    fs::File::open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + std::time::Duration::from_millis(END + 35_000))
        .unwrap();

    let today = collect_from(&roots, &["codex".into()], END, END + 86_400_000).rows;
    assert_eq!(
        today.iter().map(|row| row.input_tokens).collect::<Vec<_>>(),
        [Some(11)]
    );
    let both = collect_from(&roots, &["codex".into()], START, END + 86_400_000).rows;
    assert_eq!(
        both.iter()
            .filter_map(|row| row.request_id.as_deref())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    assert_eq!(
        both.iter().map(|row| row.input_tokens).collect::<Vec<_>>(),
        [Some(10), Some(10), Some(11)]
    );
    assert!(both
        .iter()
        .all(|row| row.model.as_deref() == Some("gpt-fixture")));
}

#[test]
fn codex_marks_only_the_configured_token_station_provider() {
    let (_temp, roots) = fixture("codex-gateway");
    for provider in ["tokenstation", "localhost", "other"] {
        usage_lines(
            &roots
                .codex
                .join(format!("archived_sessions/rollout-{provider}.jsonl")),
            &[
                json!({"timestamp": "2026-06-01T00:20:01Z", "type": "session_meta",
                "payload": {"id": provider, "model_provider": provider}}),
                json!({"timestamp": "2026-06-01T00:20:02Z", "type": "token_usage_record",
                "payload": {"response_id": provider, "usage": {"input_tokens": 10, "output_tokens": 0}}}),
            ],
        );
    }
    let result = collect_from(&roots, &["codex".into()], START, END).rows;
    assert_eq!(result.len(), 3);
    assert_eq!(
        result
            .iter()
            .filter(|row| row.via_gateway)
            .map(|row| row.request_id.as_deref())
            .collect::<Vec<_>>(),
        [Some("tokenstation")]
    );
}

#[test]
fn codex_merges_copied_legacy_events_across_archived_and_active_rollouts() {
    let (_temp, roots) = fixture("codex-replay");
    let lines = [
        json!({"type": "session_meta", "timestamp": "2026-06-01T00:00:00Z",
            "payload": {"id": "same-thread"}}),
        json!({"type": "event_msg", "timestamp": "2026-06-01T00:00:01Z",
            "payload": {"type": "token_count", "info":{
                "total_token_usage":{"output_tokens":8},
                "last_token_usage":{"output_tokens":8}}}}),
    ];
    usage_lines(
        &roots.codex.join("archived_sessions/rollout-pair.jsonl"),
        &lines,
    );
    let active = roots.codex.join("sessions/2026/06/01/rollout-pair.jsonl");
    let mut copied = lines.to_vec();
    copied.push(
        json!({"type": "token_usage_record", "timestamp": "2026-06-01T00:00:01Z",
        "payload": {"response_id":"resp_pair","thread_id":"same-thread",
            "usage":{"output_tokens":8},"thread_token_usage":{"output_tokens":8}}}),
    );
    usage_lines(&active, &copied);

    let result = collect_from(&roots, &["codex".into()], START, END).rows;
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].request_id.as_deref(), Some("resp_pair"));
    assert_eq!(result[0].output_tokens, Some(8));
}

#[test]
fn claude_stream_replays_use_native_identity_and_inclusive_input() {
    let (_temp, roots) = fixture("claude");
    let path = roots.claude.join("projects/example/thread.jsonl");
    let block = |timestamp, request, output| {
        json!({
            "timestamp": timestamp, "type": "assistant", "sessionId": "thread",
            "requestId": request, "message": {"id": "msg_one", "model": "claude-fixture",
            "usage": {"input_tokens": 10, "output_tokens": output,
                "cache_read_input_tokens": 50, "cache_creation": {"ephemeral_5m_input_tokens": 4, "ephemeral_1h_input_tokens": 6}},
            "content": [{"type": "text", "text": "PRIVATE_PAYLOAD", "requestId": "wrong-request"}]}
        })
    };
    let older = block("2026-05-31T23:59:59Z", "req_previous", 1);
    let initial = block("2026-06-01T00:00:01+00:00", "req_123", 1);
    let latest = block("2026-06-01T00:00:03Z", "req_123", 9);
    let distinct = block("2026-06-01T00:00:04Z", "req_456", 9);
    usage_lines(&path, &[older, initial.clone(), latest, initial, distinct]);
    assert!(collect_from(&roots, &[], START, END).rows.is_empty());
    let result = collect_from(&roots, &["claude-code".into()], START, END).rows;
    assert_eq!(result.len(), 2);
    assert_eq!(result[0].request_id.as_deref(), Some("req_123"));
    assert_eq!(result[0].input_tokens, Some(70));
    assert_eq!(result[0].output_tokens, Some(9));
    assert_eq!(result[0].cache_write_tokens, Some(10));
    assert_eq!(result[0].cache_write_5m_tokens, Some(4));
    assert_eq!(result[0].cache_write_1h_tokens, Some(6));
    assert_eq!(result[0].observed_at_ms, START + 1_000);
    assert!(!format!("{result:?}").contains("PRIVATE_PAYLOAD"));
}

#[test]
fn grok_keeps_each_model_in_native_turns_and_does_not_guess_an_unknown_model() {
    let (_temp, roots) = fixture("grok");
    let path = roots
        .grok
        .join("sessions/workspace/session-one/updates.jsonl");
    let prompt = |id, model| {
        json!({"method": "session/update", "timestamp": START / 1000,
        "params": {"_meta": {"promptId": id},
            "update": {"sessionUpdate":"user_message_chunk", "_meta": {"modelId": model},
                       "content": {"text": "PRIVATE_PAYLOAD"}}}})
    };
    let turn = |id, offset: u64, usage| {
        json!({"method": "_x.ai/session/update",
        "timestamp": START / 1000 + offset / 1000,
        "params": {"_meta": {"agentTimestampMs": START + offset},
            "update": {"sessionUpdate": "turn_completed", "prompt_id": id, "usage": usage}}})
    };
    let first = turn(
        "one",
        1_300,
        json!({
            "inputTokens": 100, "outputTokens": 20, "modelCalls": 3,
            "modelUsage": {
                "grok-fixture": {"inputTokens": 75, "outputTokens": 15, "cachedReadTokens": 60, "reasoningTokens": 7},
                "other-model": {"inputTokens": 25, "outputTokens": 5}}
        }),
    );
    usage_lines(
        &path,
        &[
            prompt("one", "grok-4.6"),
            first.clone(),
            first,
            prompt("two", "grok-4.6"),
            turn("two", 2_000, json!({"inputTokens": 8, "outputTokens": 2})),
            prompt("three", "tokenstation"),
            turn(
                "three",
                3_000,
                json!({
                    "modelUsage": {"grok-fixture": {"inputTokens": 21, "outputTokens": 1}}
                }),
            ),
            turn("other", 4_000, json!({"inputTokens": 1, "outputTokens": 1})),
        ],
    );
    assert!(collect_from(&roots, &["codex".into()], START, END)
        .rows
        .is_empty());
    let result = collect_from(&roots, &["grok-build".into()], START, END).rows;
    assert_eq!(result.len(), 5);
    assert_eq!(result[0].model.as_deref(), Some("grok-fixture"));
    assert_eq!(result[0].input_tokens, Some(75));
    assert_eq!(result[0].cache_read_tokens, Some(60));
    assert_eq!(result[0].reasoning_tokens, Some(7));
    assert_eq!(result[0].observed_at_ms, START + 1_300);
    assert_eq!(result[1].model.as_deref(), Some("other-model"));
    assert!(!result[1].via_gateway);
    assert_eq!(result[2].model, None);
    assert!(result[3].via_gateway);
    assert!(!result[4].via_gateway);
    assert!(!format!("{result:?}").contains("PRIVATE_PAYLOAD"));
}

#[test]
fn grok_skips_inherited_turns_older_than_the_fork() {
    let (_temp, roots) = fixture("grok-fork");
    let session = roots.grok.join("sessions/workspace/fork");
    usage_lines(
        &session.join("summary.json"),
        &[json!({
            "parent_session_id": "source-session",
            "created_at": "2026-06-01T00:00:02Z",
            "current_model_id": "not-the-actual-model",
            "generated_title": "PRIVATE_PAYLOAD",
        })],
    );
    let turn = |offset: u64| {
        json!({"method": "_x.ai/session/update", "timestamp": START / 1000 + offset,
        "params": {"update": {"sessionUpdate":"turn_completed", "usage":{"outputTokens":9}}}})
    };
    usage_lines(&session.join("updates.jsonl"), &[turn(1), turn(3)]);
    let result = collect_from(&roots, &["grok-build".into()], START, END).rows;
    assert_eq!(result.len(), 1);
    assert!(result[0].model.is_none());
    assert_eq!(result[0].observed_at_ms, START + 3_000);
}

fn raw_varint(mut number: u64, target: &mut Vec<u8>) {
    while number > 0x7f {
        target.push((number & 0x7f) as u8 | 0x80);
        number >>= 7;
    }
    target.push(number as u8);
}

fn varint(field: u64, number: u64) -> Vec<u8> {
    let mut target = Vec::new();
    raw_varint(field << 3, &mut target);
    raw_varint(number, &mut target);
    target
}

fn bytes(field: u64, value: &[u8]) -> Vec<u8> {
    let mut target = Vec::new();
    raw_varint(field << 3 | 2, &mut target);
    raw_varint(value.len() as u64, &mut target);
    target.extend_from_slice(value);
    target
}

#[test]
fn antigravity_reads_sqlite_model_and_counts_one_call_per_step() {
    let (_temp, roots) = fixture("antigravity");
    let root = roots.antigravity_cli.as_path();
    let db = root.join("conversations/conversation-fixture.db");
    fs::create_dir_all(db.parent().unwrap()).unwrap();
    let connection = rusqlite::Connection::open(&db).unwrap();
    connection
        .execute_batch(
            "PRAGMA journal_mode=WAL;
         CREATE TABLE gen_metadata(idx INTEGER PRIMARY KEY, data BLOB);
         CREATE TABLE steps(idx INTEGER PRIMARY KEY, metadata BLOB, encrypted_content BLOB);",
        )
        .unwrap();
    let generator = bytes(1, &bytes(19, b"gemini-fixture"));
    connection
        .execute("INSERT INTO gen_metadata VALUES(0, ?1)", [&generator])
        .unwrap();
    let wire_usage = [
        varint(2, 10),
        varint(3, 5),
        varint(5, 20),
        bytes(11, b"resp_123"),
    ]
    .concat();
    let step = [
        bytes(1, &varint(1, START / 1000 + 1)),
        bytes(9, &wire_usage),
    ]
    .concat();
    connection
        .execute("INSERT INTO steps VALUES (1, ?1, x'1c')", [&step])
        .unwrap();
    fs::File::open(&db)
        .unwrap()
        .set_modified(UNIX_EPOCH + std::time::Duration::from_millis(START + 1_000))
        .unwrap();
    let transcript =
        root.join("brain/conversation-fixture/.system_generated/logs/transcript_full.jsonl");
    usage_lines(
        &transcript,
        &[
            json!({"step_index": 1, "source": "MODEL", "created_at": "2026-06-01T00:00:01Z", "input_tokens": 10, "output_tokens": 5, "cache_read_tokens": 20}),
            json!({"step_index": 2, "source": "MODEL", "created_at": "2026-06-01T00:00:02Z", "input_tokens": 3}),
            json!({"step_index": 3, "source": "USER_EXPLICIT", "created_at": "2026-06-01T00:00:03Z", "input_tokens": 100}),
        ],
    );
    let result = collect_from(&roots, &["antigravity".into()], START, END).rows;
    assert_eq!(result.len(), 2);
    assert_eq!(result[0].model.as_deref(), Some("gemini-fixture"));
    assert_eq!(result[0].request_id.as_deref(), Some("resp_123"));
    assert_eq!(result[0].input_tokens, Some(30));
    assert_eq!(result[1].model, None);
    assert_eq!(result[1].output_tokens, None);
}

#[test]
fn oversized_and_incomplete_lines_are_ignored_without_skipping_valid_rows() {
    use std::io::Write;

    let (_temp, roots) = fixture("oversize");
    let path = roots.claude.join("projects/example/thread.jsonl");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut log = fs::File::create(path).unwrap();
    log.write_all(&vec![b' '; MAX_LINE_BYTES + 200]).unwrap();
    log.write_all(b"\n{broken\n").unwrap();
    writeln!(
        log,
        "{}",
        json!({
            "type": "assistant", "timestamp": "2026-06-01T00:00:01Z",
            "message": {"id": "msg_one", "usage": {"output_tokens": 7}}
        })
    )
    .unwrap();
    write!(
        log,
        "{}",
        json!({
            "type": "assistant", "timestamp": "2026-06-01T00:00:02Z",
            "message": {"id": "msg_two", "usage": {"output_tokens": 9}}
        })
    )
    .unwrap();
    log.set_modified(UNIX_EPOCH + std::time::Duration::from_millis(START + 1_000))
        .unwrap();
    drop(log);
    let result = collect_from(&roots, &["claude-code".into()], START, END).rows;
    assert_eq!(result.len(), 1);
    assert_eq!(result[0].output_tokens, Some(7));
}

#[cfg(unix)]
#[test]
fn symlinked_log_files_and_search_roots_are_not_read() {
    let (temp, roots) = fixture("symlinks");
    let source = temp.0.join("outside/rollout-link.jsonl");
    usage_lines(
        &source,
        &[json!({
            "timestamp": "2026-06-01T00:00:01Z", "type": "token_usage_record", "payload": {
                "response_id": "linked", "usage": {"output_tokens": 1}
            }
        })],
    );
    let sessions = roots.codex.join("sessions");
    fs::create_dir_all(&sessions).unwrap();
    std::os::unix::fs::symlink(&source, sessions.join("rollout-link.jsonl")).unwrap();
    std::os::unix::fs::symlink(
        source.parent().unwrap(),
        roots.codex.join("archived_sessions"),
    )
    .unwrap();
    assert!(collect_from(&roots, &["codex".into()], START, END)
        .rows
        .is_empty());
}
