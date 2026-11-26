use std::time::{Duration, Instant};

use serde_json::json;
use token_station_metrics::{
    AttemptRecord, ProviderCallEngine, RecordedDecidedBy, RequestRecord, RoutingRecord,
};
use token_station_protocol::{ErrorCode, StreamOutcome};
use token_station_router_core::RequestFeatures;

use super::{AgentVerification, AgentVerificationStatus as Status, Failure, ReplyEvidence, Scope};
use crate::gateway::{JsonReply, Reply};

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

fn terminal_record() -> RequestRecord {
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
    let id = tracker.begin("codex", now).unwrap();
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
    let new = tracker.begin("codex", now).unwrap();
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
    let retry = tracker.begin("codex", now).unwrap();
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
fn claude_requires_output_and_a_clean_terminal_message() {
    let record = terminal_record();
    let mut evidence = ReplyEvidence::new(Scope::ClaudeCode);
    evidence.observe(&Reply::BeginStream);
    for chunk in [
        "data: {\"type\":\"message_start\",\"message\":{\"type\":\"message\",\"content\":[]}}\r\n\r\n",
        "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"ok",
        "\"}}\r\n\r\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    ] {
        evidence.observe(&Reply::Chunk(chunk.to_owned()));
    }
    assert!(matches!(
        evidence.result(&record, true),
        Status::Succeeded { .. }
    ));

    let mut incomplete = ReplyEvidence::new(Scope::ClaudeCode);
    incomplete.observe(&Reply::BeginStream);
    incomplete.observe(&Reply::Chunk(
        "data: {\"type\":\"message_stop\"}\n\n".to_owned(),
    ));
    assert_eq!(
        incomplete.result(&record, true),
        Status::Failed {
            reason: Failure::Incomplete
        }
    );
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
