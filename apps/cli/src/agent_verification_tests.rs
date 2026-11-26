use std::time::{Duration, Instant};

use serde_json::json;
use token_station_metrics::{
    AttemptRecord, DecisionRecord, ProviderCallEngine, RecordedDecidedBy, RequestRecord,
    RoutingRecord,
};
use token_station_protocol::{ErrorCode, StreamOutcome};
use token_station_router_core::RequestFeatures;

use super::{
    AgentVerification, AgentVerificationStatus as Status, Failure, ReplyEvidence as Parser, Scope,
    SettledRequest, TerminalEvidence,
};
use crate::gateway::{JsonReply, Reply};

struct ReplyEvidence {
    parser: Parser,
    terminal: Option<TerminalEvidence>,
}

impl ReplyEvidence {
    fn new(scope: Scope) -> Self {
        Self {
            parser: Parser::new(scope),
            terminal: None,
        }
    }

    fn observe(&mut self, reply: &Reply) -> bool {
        if let Some(terminal) = self.parser.observe(reply) {
            assert!(self.terminal.replace(terminal).is_none());
            true
        } else {
            false
        }
    }

    fn result(self, record: &RequestRecord, delivered: bool) -> Status {
        if delivered {
            SettledRequest::from_record(record).result(self.terminal)
        } else {
            Status::Failed {
                reason: Failure::Cancelled,
            }
        }
    }
}

fn response() -> serde_json::Value {
    json!({"status":"completed","output":[{"type":"message","content":[
        {"type":"output_text","text":"ok"}
    ]}]})
}

fn reply(value: &serde_json::Value) -> Reply {
    Reply::BeginJson(JsonReply {
        status: 200,
        body: value.to_string(),
    })
}

pub(crate) fn terminal_record() -> RequestRecord {
    let mut record = RequestRecord::begin(0, "openai-responses");
    record.request_id = "req_fixture".to_owned();
    record.status = 200;
    record.routing = Some(RoutingRecord {
        upstream: "served".to_owned(),
        model: "served-model".to_owned(),
        pool: "pool".to_owned(),
        decided_by: RecordedDecidedBy::Default,
        fallbacks: 1,
        features: RequestFeatures::default(),
    });
    record.decision = Some(DecisionRecord {
        upstream: "initial".to_owned(),
        model: "initial-model".to_owned(),
        pool: "pool".to_owned(),
        decided_by: RecordedDecidedBy::Quota,
        fallbacks: 1,
        features: RequestFeatures::default(),
        quota: None,
    });
    record.attempt_records = vec![
        AttemptRecord {
            ordinal: 1,
            upstream: "initial".to_owned(),
            model: "initial-model".to_owned(),
            latency_ms: 10,
            http_status: Some(429),
            error_code: Some(ErrorCode::RateLimit),
            stream_outcome: Some(StreamOutcome::FailedBeforeOutput),
            provider_call_engine: ProviderCallEngine::default(),
            south_fallback_reason: None,
            fallback_allowed: true,
        },
        AttemptRecord {
            ordinal: 2,
            upstream: "served".to_owned(),
            model: "served-model".to_owned(),
            latency_ms: 10,
            http_status: Some(200),
            error_code: None,
            stream_outcome: Some(StreamOutcome::Complete),
            provider_call_engine: ProviderCallEngine::default(),
            south_fallback_reason: None,
            fallback_allowed: false,
        },
    ];
    record
}

#[test]
fn observation_requires_new_ingress_on_the_selected_agent_generation_endpoint() {
    let tracker = AgentVerification::default();
    let now = Instant::now();
    assert!(
        tracker
            .ticket("codex", "POST", "/v1/responses", now)
            .is_none()
    );
    let id = tracker.begin_with_clock("codex", || now).unwrap();
    for (agent, method, path) in [
        ("claude-code", "POST", "/v1/messages"),
        ("codex", "GET", "/v1/models"),
        ("codex", "POST", "/v1/chat/completions"),
        ("codex", "POST", "/v1/messages/count_tokens"),
    ] {
        assert!(tracker.ticket(agent, method, path, now).is_none());
    }
    let old = tracker
        .ticket("codex", "POST", "/v1/responses", now)
        .unwrap();
    tracker.invalidate("codex");
    assert_eq!(tracker.status("codex", id, now), Status::Invalidated);
    let new = tracker.begin_with_clock("codex", || now).unwrap();
    tracker.finish(
        old,
        now,
        Status::Failed {
            reason: Failure::ProviderAuthentication,
        },
    );
    assert_eq!(tracker.status("codex", new, now), Status::Waiting);
    let before_retry = tracker
        .ticket("codex", "POST", "/v1/responses", now)
        .unwrap();
    let retry = tracker.begin_with_clock("codex", || now).unwrap();
    tracker.finish(
        before_retry,
        now,
        Status::Failed {
            reason: Failure::ProviderAuthentication,
        },
    );
    assert_eq!(tracker.status("codex", retry, now), Status::Waiting);
    assert_eq!(
        tracker.status("codex", retry, now + Duration::from_mins(1)),
        Status::TimedOut
    );
}

#[test]
fn only_completed_delivery_to_the_final_target_can_verify() {
    let mut record = terminal_record();
    let buffered = || {
        let mut evidence = ReplyEvidence::new(Scope::Codex);
        evidence.observe(&reply(&response()));
        evidence
    };
    assert_eq!(
        buffered().result(&record, true),
        Status::Succeeded {
            request_id: "req_fixture".to_owned(),
            upstream: "served".to_owned(),
            model: "served-model".to_owned(),
            used_alternate_target: true,
        },
    );
    assert_eq!(
        buffered().result(&record, false),
        Status::Failed {
            reason: Failure::Cancelled
        }
    );
    record.attempt_records[1].stream_outcome = Some(StreamOutcome::ClientCancelled);
    assert_eq!(
        buffered().result(&record, true),
        Status::Failed {
            reason: Failure::Cancelled
        }
    );
    record.attempt_records[1].stream_outcome = Some(StreamOutcome::FailedAfterPartial);
    record.error_code = Some(ErrorCode::TransportTruncated);
    assert_eq!(
        buffered().result(&record, true),
        Status::Failed {
            reason: Failure::Incomplete
        }
    );
    record.error_code = Some(ErrorCode::ProviderProtocolError);
    assert_eq!(
        buffered().result(&record, true),
        Status::Failed {
            reason: Failure::ProviderProtocol
        }
    );
    record.error_code = None;
    record.attempt_records[1].stream_outcome = None;
    assert_eq!(
        buffered().result(&record, true),
        Status::Failed {
            reason: Failure::Incomplete
        }
    );
}

#[test]
fn codex_requires_a_completed_response_with_usable_output() {
    let record = terminal_record();
    for bad in [
        json!({"status":"completed","output":[]}),
        json!({"status":"failed","output":response()["output"]}),
        json!({"error":{"message":"upstream diagnostic"},"status":"completed","output":response()["output"]}),
    ] {
        let mut evidence = ReplyEvidence::new(Scope::Codex);
        evidence.observe(&reply(&bad));
        assert!(!matches!(
            evidence.result(&record, true),
            Status::Succeeded { .. }
        ));
    }
    let mut evidence = ReplyEvidence::new(Scope::Codex);
    evidence.observe(&Reply::BeginStream);
    evidence.observe(&Reply::Chunk(
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n".into(),
    ));
    evidence.observe(&Reply::Chunk(
        "data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\"}}\n\n".into(),
    ));
    assert!(!matches!(
        evidence.result(&record, true),
        Status::Succeeded { .. }
    ));
    let mut contradictory = ReplyEvidence::new(Scope::Codex);
    let complete = json!({"type": "response.completed", "response": response()});
    contradictory.observe(&Reply::Chunk(format!(
        "data: {{\"type\":\"error\"}}\n\ndata: {complete}\n\n"
    )));
    assert_eq!(
        contradictory.result(&record, true),
        Status::Failed {
            reason: Failure::ProviderProtocol
        }
    );
}

#[test]
fn older_ingress_cannot_claim_a_new_slot_after_lock_contention() {
    let tracker = AgentVerification::default();
    let arrived = Instant::now();
    let opened = arrived + Duration::from_millis(1);
    let first = tracker.begin_with_clock("codex", || opened).unwrap();
    assert!(
        tracker
            .ticket("codex", "POST", "/v1/responses", arrived)
            .is_none()
    );
    let restarted = opened + Duration::from_millis(1);
    let second = tracker.begin_with_clock("codex", || restarted).unwrap();
    assert!(
        tracker
            .ticket("codex", "POST", "/v1/responses", opened)
            .is_none()
    );
    assert_eq!(
        tracker.status("codex", first, restarted),
        Status::Invalidated
    );
    assert_eq!(tracker.status("codex", second, restarted), Status::Waiting);
}

#[test]
fn expired_observation_keeps_the_failure_and_refuses_new_requests() {
    let tracker = AgentVerification::default();
    let now = Instant::now();
    let id = tracker.begin_with_clock("codex", || now).unwrap();
    let ticket = tracker
        .ticket("codex", "POST", "/v1/responses", now)
        .unwrap();
    let expires = now + Duration::from_mins(1);
    tracker.finish(
        ticket,
        now,
        Status::Failed {
            reason: Failure::Busy,
        },
    );
    assert_eq!(
        tracker.status("codex", id, expires),
        Status::ExpiredFailure {
            reason: Failure::Busy
        }
    );
    assert!(
        tracker
            .ticket("codex", "POST", "/v1/responses", expires)
            .is_none()
    );
    let next = tracker.begin_with_clock("codex", || expires).unwrap();
    tracker.finish(
        ticket,
        expires,
        Status::Failed {
            reason: Failure::Timeout,
        },
    );
    assert_eq!(tracker.status("codex", next, expires), Status::Waiting);
    let admitted = tracker
        .ticket("codex", "POST", "/v1/responses", expires)
        .unwrap();
    let late = expires + Duration::from_mins(1);
    tracker.finish(
        admitted,
        late,
        Status::Failed {
            reason: Failure::UploadTimeout,
        },
    );
    assert_eq!(
        tracker.status("codex", next, late),
        Status::ExpiredFailure {
            reason: Failure::UploadTimeout
        },
    );
}

#[test]
fn codex_accepts_completed_tool_only_responses_from_the_adapter() {
    for tool in [
        json!({"type":"function_call","call_id":"function","name":"lookup","arguments":"{}"}),
        json!({"type":"custom_tool_call","call_id":"custom","name":"edit","input":"plain text"}),
        json!({"type":"local_shell_call","call_id":"shell","action":{"type":"exec","command":["pwd"]}}),
        json!({"type":"tool_search_call","id":"search","arguments":{"query":"tool"}}),
    ] {
        let completed = json!({"status":"completed","output":[tool]});
        let mut buffered = ReplyEvidence::new(Scope::Codex);
        buffered.observe(&reply(&completed));
        let mut stream = ReplyEvidence::new(Scope::Codex);
        assert!(!stream.observe(&Reply::BeginStream));
        let terminal = json!({"type":"response.completed","response":completed});
        assert!(!stream.observe(&Reply::Chunk(format!("data: {terminal}\n"))));
        assert!(stream.observe(&Reply::Chunk("\n".to_owned())));
        for evidence in [buffered, stream] {
            assert!(matches!(
                evidence.result(&terminal_record(), true),
                Status::Succeeded { .. }
            ));
        }
    }
}

fn event(value: &serde_json::Value) -> Reply {
    Reply::Chunk(format!("data: {value}\n\n"))
}

fn claude_stream(blocks: &[serde_json::Value], reason: &str) -> Status {
    let mut evidence = ReplyEvidence::new(Scope::ClaudeCode);
    evidence.observe(&Reply::BeginStream);
    evidence.observe(&event(
        &json!({"type":"message_start","message":{"type":"message","content":[]}}),
    ));
    for frame in blocks {
        evidence.observe(&event(frame));
    }
    evidence.observe(&event(
        &json!({"type":"message_delta","delta":{"stop_reason":reason}}),
    ));
    evidence.observe(&event(&json!({"type":"message_stop"})));
    evidence.result(&terminal_record(), true)
}

#[test]
fn claude_requires_complete_indexed_content_blocks() {
    let start =
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}});
    let delta =
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}});
    let stop = json!({"type":"content_block_stop","index":0});
    let wrong =
        json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"ok"}});
    let ping = json!({"type":"ping"});
    let usage =
        json!({"type":"message_delta","delta":{"stop_reason":null},"usage":{"output_tokens":2}});
    for invalid in [
        vec![delta.clone()],
        vec![start.clone(), delta.clone()],
        vec![start.clone(), wrong, stop.clone()],
        vec![
            start.clone(),
            delta.clone(),
            json!({"type":"content_block_stop","index":1}),
        ],
        vec![
            start.clone(),
            delta.clone(),
            stop.clone(),
            start.clone(),
            stop.clone(),
        ],
    ] {
        assert!(!matches!(
            claude_stream(&invalid, "end_turn"),
            Status::Succeeded { .. }
        ));
    }
    assert!(matches!(
        claude_stream(&[start, ping, delta, usage, stop], "end_turn"),
        Status::Succeeded { .. }
    ));
    let tool = json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"call","name":"lookup","input":{}}});
    let arguments = json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{}"}});
    let tool_stop = json!({"type":"content_block_stop","index":1});
    let thinking = json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}});
    let thinking_stop = json!({"type":"content_block_stop","index":0});
    assert!(matches!(
        claude_stream(
            &[thinking, tool, arguments, thinking_stop, tool_stop],
            "tool_use"
        ),
        Status::Succeeded { .. }
    ));
}

#[test]
fn codex_only_credits_output_in_the_completed_response() {
    for output in [json!([]), response()["output"].clone()] {
        let has_output = output.as_array().is_some_and(|items| !items.is_empty());
        let mut evidence = ReplyEvidence::new(Scope::Codex);
        evidence.observe(&event(&json!({
            "type": "response.output_text.delta", "item_id": "msg_fixture", "delta": "ok"
        })));
        evidence.observe(&event(&json!({
            "type": "response.completed", "response": {"status": "completed", "output": output}
        })));
        assert_eq!(
            matches!(
                evidence.result(&terminal_record(), true),
                Status::Succeeded { .. }
            ),
            has_output
        );
    }
}

#[test]
fn claude_tool_arguments_must_form_an_object_at_block_close() {
    let tool = json!({
        "type": "content_block_start", "index": 0,
        "content_block": {"type": "tool_use", "id": "call", "name": "lookup", "input": {}}
    });
    let delta = |fragment: &str| {
        json!({
            "type": "content_block_delta", "index": 0,
            "delta": {"type": "input_json_delta", "partial_json": fragment}
        })
    };
    let stop = json!({"type": "content_block_stop", "index": 0});
    for invalid in [r#"{"query":"#, r#"["query"]"#] {
        assert_eq!(
            claude_stream(&[tool.clone(), delta(invalid), stop.clone()], "tool_use"),
            Status::Failed {
                reason: Failure::Incomplete
            }
        );
    }
    assert!(matches!(
        claude_stream(
            &[
                tool.clone(),
                delta(r#"{"query":"#),
                delta(r#""ok"}"#),
                stop.clone()
            ],
            "tool_use"
        ),
        Status::Succeeded { .. }
    ));
    assert!(matches!(
        claude_stream(&[tool, stop], "tool_use"),
        Status::Succeeded { .. }
    ));
}

#[test]
fn failure_explanation_contains_a_closed_reason_only() {
    let mut record = terminal_record();
    record.status = 401;
    record.error_code = Some(ErrorCode::Auth);
    let mut evidence = ReplyEvidence::new(Scope::Codex);
    evidence.observe(&Reply::BeginJson(JsonReply {
        status: 401,
        body: r#"{"error":{"message":"private-error-payload"}}"#.to_owned(),
    }));
    let value = serde_json::to_value(evidence.result(&record, true)).unwrap();
    assert_eq!(
        value,
        json!({"status":"failed","reason":"provider_authentication"})
    );
}

#[test]
fn malformed_client_tools_invalidate_mixed_output() {
    let text = json!({"type":"text","text":"ok"});
    let claude = |input| {
        json!({
            "type":"message","stop_reason":"tool_use",
            "content":[text, {"type":"tool_use","id":"call","name":"lookup","input":input}]
        })
    };
    for (document, valid) in [(claude(json!("invalid")), false), (claude(json!({})), true)] {
        let mut evidence = ReplyEvidence::new(Scope::ClaudeCode);
        evidence.observe(&reply(&document));
        assert_eq!(
            matches!(
                evidence.result(&terminal_record(), true),
                Status::Succeeded { .. }
            ),
            valid
        );
    }
    for (arguments, valid) in [
        (None, false),
        (Some(json!("[1]")), false),
        (Some(json!("{")), false),
        (Some(json!({})), false),
        (Some(json!("{\"query\":\"ok\"}")), true),
    ] {
        let mut tool = json!({"type":"function_call","name":"lookup","call_id":"call"});
        if let Some(arguments) = arguments {
            tool["arguments"] = arguments;
        }
        let mut document = response();
        document["output"].as_array_mut().unwrap().push(tool);
        let mut evidence = ReplyEvidence::new(Scope::Codex);
        evidence.observe(&reply(&document));
        assert_eq!(
            matches!(
                evidence.result(&terminal_record(), true),
                Status::Succeeded { .. }
            ),
            valid
        );
    }
}

#[test]
fn codex_validates_function_arguments_in_the_sse_terminal() {
    for arguments in [None, Some("{}")] {
        let mut tool = json!({"type":"function_call","name":"lookup","call_id":"call"});
        if let Some(arguments) = arguments {
            tool["arguments"] = json!(arguments);
        }
        let mut evidence = ReplyEvidence::new(Scope::Codex);
        evidence.observe(&event(&json!({
            "type":"response.completed","response":{"status":"completed","output":[tool]}
        })));
        assert_eq!(
            matches!(
                evidence.result(&terminal_record(), true),
                Status::Succeeded { .. }
            ),
            arguments.is_some()
        );
    }
}

#[test]
fn codex_stops_observing_at_the_first_terminal_even_inside_one_chunk() {
    let complete = json!({"type":"response.completed","response":response()});
    let mut evidence = ReplyEvidence::new(Scope::Codex);
    assert!(evidence.observe(&Reply::Chunk(format!(
        "data: {complete}\n\ndata: {}",
        "x".repeat(crate::sse::MAX_SSE_FRAME_BYTES)
    ))));
    assert!(!evidence.observe(&event(&json!({"type":"error"}))));
    assert!(matches!(
        evidence.result(&terminal_record(), true),
        Status::Succeeded { .. }
    ));
}
