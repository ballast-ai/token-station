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
fn claude_cross_midnight_replay_keeps_the_same_bucket_across_queries() {
    let (_temp, roots) = fixture("claude-midnight");
    let row = |time, output| {
        json!({
            "timestamp": time, "type": "assistant", "requestId": "req_native",
            "message": {"id": "msg_native", "model": "claude-fixture",
              "usage": {"input_tokens": 20, "output_tokens": output}}
        })
    };
    usage_lines(
        &roots.claude.join("projects/example/cross-midnight.jsonl"),
        &[
            row("2026-05-31T23:59:59Z", 1),
            row("2026-06-01T00:00:02Z", 5),
        ],
    );
    let sources = ["claude-code".into()];
    let both = collect_from(&roots, &sources, START - 86_400_000, END).rows;
    let today = collect_from(&roots, &sources, START, END).rows;
    assert_eq!(both.len(), 1);
    assert_eq!(both[0].observed_at_ms, START - 1_000);
    assert_eq!(both[0].output_tokens, Some(5));
    assert_eq!(both[0].client_message_id.as_deref(), Some("msg_native"));
    assert!(today.is_empty());
}

fn claude_fixture_row(time: &str, request: &str, output: u64) -> serde_json::Value {
    json!({
        "timestamp": time, "type": "assistant", "requestId": request,
        "message": {"id": "msg_native", "model": "claude-fixture",
            "usage": {"input_tokens": 20, "output_tokens": output}}
    })
}

fn claude_fixture_intervals() -> (Interval, Interval) {
    (
        Interval {
            start_ms: START - 86_400_000,
            end_ms: END,
        },
        Interval {
            start_ms: START,
            end_ms: END,
        },
    )
}

#[test]
fn claude_reused_client_message_id_is_ambiguous_before_the_date_filter() {
    let (_temp, roots) = fixture("claude-shared-message");
    usage_lines(
        &roots.claude.join("projects/example/a-today.jsonl"),
        &[
            claude_fixture_row("2026-06-01T00:00:01Z", "req_today", 3),
            claude_fixture_row("2026-06-01T00:00:02Z", "req_today", 7),
        ],
    );
    usage_lines(
        &roots.claude.join("projects/example/z-yesterday.jsonl"),
        &[claude_fixture_row(
            "2026-05-31T23:59:59Z",
            "req_yesterday",
            5,
        )],
    );
    let sources = ["claude-code".into()];
    let today = collect_from(&roots, &sources, START, END).rows;
    assert_eq!(today.len(), 1);
    assert_eq!(today[0].request_id.as_deref(), Some("req_today"));
    assert_eq!(today[0].observed_at_ms, START + 1_000);
    assert_eq!(today[0].output_tokens, Some(7));
    assert_eq!(today[0].client_message_id, None);
    let both = collect_from(&roots, &sources, START - 86_400_000, END).rows;
    assert_eq!(both.len(), 2);
    assert_eq!(both[0].request_id.as_deref(), Some("req_yesterday"));
    assert_eq!(both[0].output_tokens, Some(5));
    assert_eq!(both[0].client_message_id, None);
    assert_eq!(both[1], today[0]);
}

#[test]
fn claude_reused_raw_request_preserves_conflicting_variants_across_dates() {
    for (today_message, today_model) in [
        ("msg_other", "claude-fixture"),
        ("msg_native", "claude-other"),
        ("msg_other", "claude-other"),
    ] {
        let (_temp, roots) = fixture("claude-conflicting-raw-identity");
        let previous = claude_fixture_row("2026-05-31T23:59:59Z", "req_shared", 5);
        let mut direct = claude_fixture_row("2026-06-01T00:00:02Z", "req_shared", 9);
        direct["message"]["id"] = json!(today_message);
        direct["message"]["model"] = json!(today_model);
        usage_lines(
            &roots.claude.join("projects/example/a-today.jsonl"),
            &[direct],
        );
        usage_lines(
            &roots.claude.join("projects/example/z-yesterday.jsonl"),
            &[previous],
        );

        let sources = ["claude-code".into()];
        let today = collect_from(&roots, &sources, START, END);
        assert!(!today.claude_history_partial);
        assert_eq!(today.rows.len(), 1, "{today_message}, {today_model}");
        let row = &today.rows[0];
        assert_eq!(row.observed_at_ms, START + 2_000);
        assert_eq!(row.input_tokens, Some(20));
        assert_eq!(row.output_tokens, Some(9));
        assert_eq!(row.model.as_deref(), Some(today_model));
        assert_eq!(row.request_id, None);
        assert_eq!(row.client_message_id, None);

        let both = collect_from(&roots, &sources, START - 86_400_000, END);
        assert!(!both.claude_history_partial);
        assert_eq!(both.rows.len(), 2);
        let previous = &both.rows[0];
        assert_eq!(previous.observed_at_ms, START - 1_000);
        assert_eq!(previous.input_tokens, Some(20));
        assert_eq!(previous.output_tokens, Some(5));
        assert_eq!(previous.model.as_deref(), Some("claude-fixture"));
        assert_eq!(previous.request_id, None);
        assert_eq!(previous.client_message_id, None);
        assert_eq!(&both.rows[1], row);
    }
}

#[test]
fn claude_sparse_raw_replay_merges_with_its_consistent_explicit_identity() {
    let (_temp, roots) = fixture("claude-sparse-raw-replay");
    let prior = claude_fixture_row("2026-05-31T23:59:59Z", "req_native", 5);
    let mut replay = claude_fixture_row("2026-06-01T00:00:02Z", "req_native", 9);
    let message = replay["message"].as_object_mut().unwrap();
    message.remove("id");
    message.remove("model");
    usage_lines(
        &roots.claude.join("projects/example/thread.jsonl"),
        &[replay, prior],
    );

    let sources = ["claude-code".into()];
    assert!(collect_from(&roots, &sources, START, END).rows.is_empty());
    let both = collect_from(&roots, &sources, START - 86_400_000, END);
    assert!(!both.claude_history_partial);
    assert_eq!(both.rows.len(), 1);
    let row = &both.rows[0];
    assert_eq!(row.observed_at_ms, START - 1_000);
    assert_eq!(row.output_tokens, Some(9));
    assert_eq!(row.model.as_deref(), Some("claude-fixture"));
    assert_eq!(row.request_id.as_deref(), Some("req_native"));
    assert_eq!(row.client_message_id.as_deref(), Some("msg_native"));
}

#[test]
fn claude_fallback_is_merged_into_the_only_raw_request() {
    let (_temp, roots) = fixture("claude-merge-fallback");
    let mut alias = claude_fixture_row("2026-06-01T00:00:01Z", "req_native", 5);
    alias.as_object_mut().unwrap().remove("requestId");
    usage_lines(
        &roots.claude.join("projects/example/thread.jsonl"),
        &[
            alias,
            claude_fixture_row("2026-06-01T00:00:02Z", "req_native", 7),
        ],
    );
    let result = collect_from(&roots, &["claude-code".into()], START, END);
    assert!(!result.claude_history_partial);
    assert_eq!(result.rows.len(), 1);
    let row = &result.rows[0];
    assert_eq!(row.request_id.as_deref(), Some("req_native"));
    assert_eq!(row.client_message_id.as_deref(), Some("msg_native"));
    assert_eq!(row.observed_at_ms, START + 1_000);
    assert_eq!(row.output_tokens, Some(7));
}

#[test]
fn claude_fallback_and_raw_snapshots_do_not_move_across_midnight() {
    for native_is_earlier in [true, false] {
        let (_temp, roots) = fixture("claude-fallback-midnight");
        let mut earlier = claude_fixture_row("2026-05-31T23:59:59Z", "req_native", 5);
        let mut later = claude_fixture_row("2026-06-01T00:00:02Z", "req_native", 7);
        let alias = if native_is_earlier {
            &mut later
        } else {
            &mut earlier
        };
        alias.as_object_mut().unwrap().remove("requestId");
        // Scan the newer file first so an earlier unselected anchor must be
        // found and applied by the history pass.
        usage_lines(
            &roots.claude.join("projects/example/a-today.jsonl"),
            &[later],
        );
        usage_lines(
            &roots.claude.join("projects/example/z-yesterday.jsonl"),
            &[earlier],
        );

        let sources = ["claude-code".into()];
        let today = collect_from(&roots, &sources, START, END);
        assert!(!today.claude_history_partial);
        assert!(today.rows.is_empty());
        let both = collect_from(&roots, &sources, START - 86_400_000, END);
        assert!(!both.claude_history_partial);
        assert_eq!(both.rows.len(), 1);
        let row = &both.rows[0];
        assert_eq!(row.request_id.as_deref(), Some("req_native"));
        assert_eq!(row.client_message_id.as_deref(), Some("msg_native"));
        assert_eq!(row.observed_at_ms, START - 1_000);
        assert_eq!(row.output_tokens, Some(7));
    }
}

#[test]
fn claude_does_not_attach_a_fallback_to_either_of_two_raw_requests() {
    let (_temp, roots) = fixture("claude-ambiguous-fallback");
    let mut alias = claude_fixture_row("2026-06-01T00:00:03Z", "req_unknown", 8);
    alias.as_object_mut().unwrap().remove("requestId");
    usage_lines(
        &roots.claude.join("projects/example/thread.jsonl"),
        &[
            claude_fixture_row("2026-06-01T00:00:01Z", "req_one", 5),
            claude_fixture_row("2026-06-01T00:00:02Z", "req_two", 7),
            alias,
        ],
    );
    let result = collect_from(&roots, &["claude-code".into()], START, END);
    assert_eq!(result.rows.len(), 3);
    for (row, (id, output)) in
        result
            .rows
            .iter()
            .zip([(Some("req_one"), 5), (Some("req_two"), 7), (None, 8)])
    {
        assert_eq!(row.request_id.as_deref(), id);
        assert_eq!(row.output_tokens, Some(output));
        assert_eq!(row.client_message_id, None);
    }
}

#[test]
fn claude_keeps_a_different_model_with_the_same_message_as_direct_usage() {
    let (_temp, roots) = fixture("claude-fallback-model-collision");
    let mut direct = claude_fixture_row("2026-06-01T00:00:02Z", "req_unused", 9);
    direct.as_object_mut().unwrap().remove("requestId");
    direct["message"]["model"] = json!("claude-direct");
    usage_lines(
        &roots.claude.join("projects/example/a-today.jsonl"),
        &[direct],
    );
    usage_lines(
        &roots.claude.join("projects/example/z-yesterday.jsonl"),
        &[claude_fixture_row("2026-05-31T23:59:59Z", "req_native", 5)],
    );

    let sources = ["claude-code".into()];
    let today = collect_from(&roots, &sources, START, END).rows;
    assert_eq!(today.len(), 1);
    assert_eq!(today[0].model.as_deref(), Some("claude-direct"));
    assert_eq!(today[0].output_tokens, Some(9));
    assert_eq!(today[0].request_id, None);
    assert_eq!(today[0].client_message_id, None);
    let both = collect_from(&roots, &sources, START - 86_400_000, END).rows;
    assert_eq!(both.len(), 2);
    assert_eq!(both[0].model.as_deref(), Some("claude-fixture"));
    assert_eq!(both[0].output_tokens, Some(5));
    assert_eq!(both[0].client_message_id.as_deref(), Some("msg_native"));
    assert_eq!(both[1], today[0]);
}

#[test]
fn claude_message_only_rows_for_different_models_survive_collection() {
    let (_temp, roots) = fixture("claude-message-only-models");
    let mut first = claude_fixture_row("2026-05-31T23:59:59Z", "req_unused", 5);
    first.as_object_mut().unwrap().remove("requestId");
    let mut second = claude_fixture_row("2026-06-01T00:00:02Z", "req_unused", 9);
    second.as_object_mut().unwrap().remove("requestId");
    second["message"]["model"] = json!("claude-direct");
    usage_lines(
        &roots.claude.join("projects/example/thread.jsonl"),
        &[first, second],
    );

    let sources = ["claude-code".into()];
    let both = collect_from(&roots, &sources, START - 86_400_000, END).rows;
    assert_eq!(both.len(), 2);
    assert_eq!(both[0].model.as_deref(), Some("claude-fixture"));
    assert_eq!(both[0].output_tokens, Some(5));
    assert_eq!(both[1].model.as_deref(), Some("claude-direct"));
    assert_eq!(both[1].output_tokens, Some(9));
    assert!(both
        .iter()
        .all(|row| row.request_id.is_none() && row.client_message_id.is_none()));
    let today = collect_from(&roots, &sources, START, END).rows;
    assert_eq!(today, [both[1].clone()]);
}

#[test]
fn claude_does_not_infer_an_alias_model_from_the_other_request() {
    for raw_model_is_missing in [true, false] {
        let (_temp, roots) = fixture("claude-unknown-model-alias");
        let mut raw = claude_fixture_row("2026-05-31T23:59:59Z", "req_native", 5);
        let mut direct = claude_fixture_row("2026-06-01T00:00:02Z", "req_unused", 9);
        direct.as_object_mut().unwrap().remove("requestId");
        let without_model = if raw_model_is_missing {
            &mut raw
        } else {
            &mut direct
        };
        without_model["message"]
            .as_object_mut()
            .unwrap()
            .remove("model");
        usage_lines(
            &roots.claude.join("projects/example/thread.jsonl"),
            &[raw, direct],
        );

        let sources = ["claude-code".into()];
        let today = collect_from(&roots, &sources, START, END).rows;
        assert_eq!(today.len(), 1);
        assert_eq!(today[0].output_tokens, Some(9));
        assert_eq!(today[0].client_message_id, None);
        let both = collect_from(&roots, &sources, START - 86_400_000, END).rows;
        assert_eq!(both.len(), 2);
        assert_eq!(both[0].request_id.as_deref(), Some("req_native"));
        assert_eq!(both[0].model.is_none(), raw_model_is_missing);
        assert_eq!(both[0].output_tokens, Some(5));
        assert_eq!(both[1], today[0]);
    }
}

#[test]
fn claude_identity_only_bridge_links_both_directions_across_midnight() {
    for raw_is_earlier in [true, false] {
        let (_temp, roots) = fixture("claude-identity-only-bridge");
        let old = "2026-05-31T23:59:59Z";
        let new = "2026-06-01T00:00:02Z";
        let (raw_time, message_time) = if raw_is_earlier {
            (old, new)
        } else {
            (new, old)
        };
        let mut raw = claude_fixture_row(raw_time, "req_native", 5);
        raw["message"].as_object_mut().unwrap().remove("id");
        let mut message = claude_fixture_row(message_time, "req_unused", 7);
        message.as_object_mut().unwrap().remove("requestId");
        // The bridge is older than both usage records and carries no counters.
        let mut bridge = claude_fixture_row("2026-05-31T23:59:55Z", "req_native", 10);
        bridge["message"].as_object_mut().unwrap().remove("usage");
        usage_lines(&roots.claude.join("projects/example/a-raw.jsonl"), &[raw]);
        usage_lines(
            &roots.claude.join("projects/example/b-message.jsonl"),
            &[message],
        );
        usage_lines(
            &roots.claude.join("projects/example/z-bridge.jsonl"),
            &[bridge],
        );

        let sources = ["claude-code".into()];
        let today = collect_from(&roots, &sources, START, END);
        assert!(!today.claude_history_partial);
        assert!(today.rows.is_empty());
        let both = collect_from(&roots, &sources, START - 86_400_000, END);
        assert!(!both.claude_history_partial);
        assert_eq!(both.rows.len(), 1);
        let row = &both.rows[0];
        assert_eq!(row.request_id.as_deref(), Some("req_native"));
        assert_eq!(row.client_message_id.as_deref(), Some("msg_native"));
        assert_eq!(row.observed_at_ms, START - 1_000);
        assert_eq!(row.output_tokens, Some(7));
    }
}

#[test]
fn claude_history_does_not_spend_the_current_query_row_cap() {
    let (_temp, roots) = fixture("claude-history-cap");
    let old = "2026-05-31T23:59:59Z";
    let current = "2026-06-01T00:00:01Z";
    let mut lines = vec![claude_fixture_row(old, "req_old_anchor", 1)];
    for number in 0..8 {
        lines.push(claude_fixture_row(old, &format!("req_old_{number}"), 3));
    }
    lines.push(claude_fixture_row(current, "req_today", 4));
    lines.push(claude_fixture_row(current, "req_old_anchor", 8));
    usage_lines(&roots.claude.join("projects/example/thread.jsonl"), &lines);

    let (history, selection) = claude_fixture_intervals();
    let result = jsonl::claude_bounded(
        &roots.claude,
        history,
        selection,
        jsonl::ClaudeScanLimits {
            rows: 1,
            ..Default::default()
        },
    );
    assert!(!result.partial);
    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].request_id.as_deref(), Some("req_today"));
    assert_eq!(result.rows[0].output_tokens, Some(4));
}

#[test]
fn claude_cap_keeps_newest_complete_rows_and_reports_omissions() {
    let (_temp, roots) = fixture("claude-limited");
    let path = roots.claude.join("projects/example/z-thread.jsonl");
    let newer = claude_fixture_row("2026-06-01T00:00:02Z", "req_newest", 4);
    let older = claude_fixture_row("2026-06-01T00:00:01Z", "req_older", 2);
    usage_lines(&path, &[older, newer.clone()]);
    let (history, selection) = claude_fixture_intervals();

    for limits in [
        jsonl::ClaudeScanLimits {
            rows: 1,
            ..Default::default()
        },
        jsonl::ClaudeScanLimits {
            file_bytes: newer.to_string().len() as u64 + 11,
            ..Default::default()
        },
        jsonl::ClaudeScanLimits {
            total_bytes: newer.to_string().len() as u64 + 11,
            ..Default::default()
        },
    ] {
        let result = jsonl::claude_bounded(&roots.claude, history, selection, limits);
        assert!(result.partial);
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].request_id.as_deref(), Some("req_newest"));
    }

    usage_lines(
        &roots.claude.join("projects/example/a-thread.jsonl"),
        &[claude_fixture_row(
            "2026-06-01T00:00:01Z",
            "req_older_file",
            2,
        )],
    );
    fs::File::open(path)
        .unwrap()
        .set_modified(UNIX_EPOCH + std::time::Duration::from_millis(START + 2_000))
        .unwrap();
    let result = jsonl::claude_bounded(
        &roots.claude,
        history,
        selection,
        jsonl::ClaudeScanLimits {
            files: 1,
            ..Default::default()
        },
    );
    assert!(result.partial);
    assert_eq!(result.rows.len(), 2);
    assert!(result
        .rows
        .iter()
        .all(|row| row.request_id.as_deref() != Some("req_older_file")));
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
    connection
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    drop(connection);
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
