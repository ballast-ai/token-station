//! Ephemeral evidence from newly admitted Desktop Agent generation requests.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;
use token_station_metrics::RequestRecord;
use token_station_protocol::{ErrorCode, StreamOutcome};

use crate::gateway::Reply;
use crate::sse::SseFrameDecoder;

const OBSERVATION_WINDOW: Duration = Duration::from_mins(1);
static NEXT_OBSERVATION: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy)]
enum Scope {
    ClaudeCode,
    Codex,
}

impl Scope {
    fn from_agent(agent: &str) -> Option<Self> {
        match agent {
            "claude-code" => Some(Self::ClaudeCode),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }

    const fn endpoint(self) -> &'static str {
        match self {
            Self::ClaudeCode => "/v1/messages",
            Self::Codex => "/v1/responses",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Failure {
    Route,
    ProviderAuthentication,
    Payment,
    Busy,
    ProviderProtocol,
    ProviderUnavailable,
    Incomplete,
    Cancelled,
    Timeout,
    RequestRejected,
    Internal,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AgentVerificationStatus {
    Waiting,
    Invalidated,
    TimedOut,
    Succeeded {
        request_id: String,
        upstream: String,
        model: String,
    },
    Failed {
        reason: Failure,
    },
}

struct Observation {
    id: u64,
    deadline: Instant,
    status: AgentVerificationStatus,
}

#[derive(Clone, Copy)]
pub(crate) struct VerificationTicket {
    scope: Scope,
    id: u64,
}

/// One slot per supported Agent, owned by one published HTTP server.
#[derive(Default)]
pub struct AgentVerification {
    claude_code: Mutex<Option<Observation>>,
    codex: Mutex<Option<Observation>>,
}

impl AgentVerification {
    const fn slot(&self, scope: Scope) -> &Mutex<Option<Observation>> {
        match scope {
            Scope::ClaudeCode => &self.claude_code,
            Scope::Codex => &self.codex,
        }
    }

    /// Arm a fresh observation before the user sends a request.
    ///
    /// # Panics
    ///
    /// Panics if the observation lock is poisoned.
    pub fn begin(&self, agent: &str, now: Instant) -> Option<u64> {
        let scope = Scope::from_agent(agent)?;
        let id = NEXT_OBSERVATION.fetch_add(1, Ordering::Relaxed);
        *self.slot(scope).lock().expect("observation lock") = Some(Observation {
            id,
            deadline: now + OBSERVATION_WINDOW,
            status: AgentVerificationStatus::Waiting,
        });
        Some(id)
    }

    /// Read the current state of an observation.
    ///
    /// # Panics
    ///
    /// Panics if the observation lock is poisoned.
    #[must_use]
    pub fn status(&self, agent: &str, id: u64, now: Instant) -> AgentVerificationStatus {
        let Some(scope) = Scope::from_agent(agent) else {
            return AgentVerificationStatus::Invalidated;
        };
        let slot = self.slot(scope).lock().expect("observation lock");
        match slot.as_ref().filter(|entry| entry.id == id) {
            Some(entry)
                if entry.status == AgentVerificationStatus::Waiting && now >= entry.deadline =>
            {
                AgentVerificationStatus::TimedOut
            }
            Some(entry) => entry.status.clone(),
            None => AgentVerificationStatus::Invalidated,
        }
    }

    /// Stop this observation without removing a newer one.
    ///
    /// # Panics
    ///
    /// Panics if the observation lock is poisoned.
    pub fn stop(&self, agent: &str, id: u64) {
        if let Some(scope) = Scope::from_agent(agent) {
            let mut slot = self.slot(scope).lock().expect("observation lock");
            if slot.as_ref().is_some_and(|entry| entry.id == id) {
                *slot = None;
            }
        }
    }

    /// Drop pending and completed evidence for a replaced Agent route.
    ///
    /// # Panics
    ///
    /// Panics if the observation lock is poisoned.
    pub fn invalidate(&self, agent: &str) {
        if let Some(scope) = Scope::from_agent(agent) {
            *self.slot(scope).lock().expect("observation lock") = None;
        }
    }

    pub(crate) fn ticket(
        &self,
        agent: &str,
        method: &str,
        path: &str,
        now: Instant,
    ) -> Option<VerificationTicket> {
        let scope = Scope::from_agent(agent)?;
        if method != "POST" || path != scope.endpoint() {
            return None;
        }
        let slot = self.slot(scope).lock().expect("observation lock");
        let entry = slot.as_ref().filter(|entry| entry.accepts(now))?;
        Some(VerificationTicket {
            scope,
            id: entry.id,
        })
    }

    pub(crate) fn finish(
        &self,
        ticket: VerificationTicket,
        now: Instant,
        result: AgentVerificationStatus,
    ) {
        let mut slot = self.slot(ticket.scope).lock().expect("observation lock");
        if let Some(entry) = slot
            .as_mut()
            .filter(|entry| entry.id == ticket.id && entry.accepts(now))
        {
            entry.status = result;
        }
    }
}

impl Observation {
    fn accepts(&self, now: Instant) -> bool {
        now < self.deadline && !matches!(self.status, AgentVerificationStatus::Succeeded { .. })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReplyState {
    Pending,
    ClaudeStreaming,
    ClaudeStopped,
    Complete,
    Incomplete,
    Invalid,
}

pub(crate) struct ReplyEvidence {
    scope: Scope,
    frames: SseFrameDecoder,
    output: bool,
    state: ReplyState,
}

impl ReplyEvidence {
    fn new(scope: Scope) -> Self {
        Self {
            scope,
            frames: SseFrameDecoder::default(),
            output: false,
            state: ReplyState::Pending,
        }
    }

    pub(crate) fn for_ticket(ticket: VerificationTicket) -> Self {
        Self::new(ticket.scope)
    }

    pub(crate) fn observe(&mut self, reply: &Reply) {
        if self.state == ReplyState::Invalid {
            return;
        }
        match reply {
            Reply::BeginJson(reply) if (200..300).contains(&reply.status) => {
                if let Ok(document) = serde_json::from_str::<Value>(&reply.body) {
                    self.document(&document);
                } else {
                    self.state = ReplyState::Invalid;
                }
            }
            Reply::Chunk(chunk) => {
                let Ok(frames) = self.frames.push(chunk.as_bytes()) else {
                    self.state = ReplyState::Invalid;
                    return;
                };
                for frame in frames {
                    self.event(&frame);
                }
            }
            _ => {}
        }
    }

    fn document(&mut self, document: &Value) {
        if has_error(document) {
            self.state = ReplyState::Invalid;
            return;
        }
        match self.scope {
            Scope::ClaudeCode => {
                self.output |= has_item(&document["content"], claude_output);
                if document["type"] == "message" && claude_stop(&document["stop_reason"]) {
                    self.state = ReplyState::Complete;
                }
            }
            Scope::Codex => {
                self.output |= has_item(&document["output"], codex_output);
                self.state = match document["status"].as_str() {
                    Some("completed") => ReplyState::Complete,
                    Some("failed") => ReplyState::Invalid,
                    _ => ReplyState::Incomplete,
                };
            }
        }
    }

    fn event(&mut self, frame: &str) {
        let Some(payload) = frame.lines().find_map(|line| line.strip_prefix("data:")) else {
            return;
        };
        if payload.trim() == "[DONE]" {
            return;
        }
        let Ok(event) = serde_json::from_str::<Value>(payload) else {
            self.state = ReplyState::Invalid;
            return;
        };
        match event["type"].as_str() {
            Some("error" | "response.failed") => self.state = ReplyState::Invalid,
            _ if has_error(&event) => self.state = ReplyState::Invalid,
            _ if matches!(self.state, ReplyState::Incomplete | ReplyState::Invalid) => {}
            _ => match self.scope {
                Scope::ClaudeCode => self.claude_event(&event),
                Scope::Codex => match event["type"].as_str() {
                    Some("response.output_text.delta") => self.output |= nonempty(&event["delta"]),
                    Some("response.completed") => self.document(&event["response"]),
                    Some("response.incomplete") => self.state = ReplyState::Incomplete,
                    _ => {}
                },
            },
        }
    }

    fn claude_event(&mut self, event: &Value) {
        match (self.state, event["type"].as_str()) {
            (ReplyState::Pending, Some("message_start"))
                if event["message"]["type"] == "message" =>
            {
                self.state = ReplyState::ClaudeStreaming;
                self.output |= has_item(&event["message"]["content"], claude_output);
            }
            (ReplyState::ClaudeStreaming, Some("content_block_start")) => {
                self.output |= claude_output(&event["content_block"]);
            }
            (ReplyState::ClaudeStreaming, Some("content_block_delta")) => {
                let delta = &event["delta"];
                self.output |= delta["type"] == "text_delta" && nonempty(&delta["text"]);
            }
            (ReplyState::ClaudeStreaming, Some("message_delta"))
                if claude_stop(&event["delta"]["stop_reason"]) =>
            {
                self.state = ReplyState::ClaudeStopped;
            }
            (ReplyState::ClaudeStopped, Some("message_stop")) => self.state = ReplyState::Complete,
            _ => {}
        }
    }

    pub(crate) fn result(self, record: &RequestRecord, delivered: bool) -> AgentVerificationStatus {
        let attempt = record.attempt_records.last();
        let terminal = attempt.and_then(|attempt| attempt.stream_outcome);
        let failed = |reason| AgentVerificationStatus::Failed { reason };
        if !delivered || record.status == 499 || terminal == Some(StreamOutcome::ClientCancelled) {
            return failed(Failure::Cancelled);
        }
        if let Some(code) = record
            .error_code
            .or_else(|| attempt.and_then(|attempt| attempt.error_code))
        {
            let reason = if code == ErrorCode::InvalidRequest
                && record.status == 503
                && record.routing.is_none()
            {
                Failure::Route
            } else {
                match code {
                    ErrorCode::Auth => Failure::ProviderAuthentication,
                    ErrorCode::PaymentRequired => Failure::Payment,
                    ErrorCode::RateLimit | ErrorCode::Capacity => Failure::Busy,
                    ErrorCode::ProviderProtocolError => Failure::ProviderProtocol,
                    ErrorCode::UpstreamUnavailable => Failure::ProviderUnavailable,
                    ErrorCode::TransportTruncated => Failure::Incomplete,
                    ErrorCode::Timeout => Failure::Timeout,
                    ErrorCode::InvalidRequest
                    | ErrorCode::Capability
                    | ErrorCode::ContentPolicy
                    | ErrorCode::ContextLength => Failure::RequestRejected,
                    ErrorCode::Internal => Failure::Internal,
                }
            };
            return failed(reason);
        }
        if self.state == ReplyState::Invalid {
            return failed(Failure::ProviderProtocol);
        }
        if self.state == ReplyState::Complete
            && self.output
            && self.frames.finish().is_ok()
            && (200..300).contains(&record.status)
            && let (Some(attempt), Some(route)) = (attempt, record.routing.as_ref())
            && terminal == Some(StreamOutcome::Complete)
            && attempt
                .http_status
                .is_some_and(|status| (200..300).contains(&status))
            && attempt.upstream == route.upstream
            && attempt.model == route.model
        {
            return AgentVerificationStatus::Succeeded {
                request_id: record.request_id.clone(),
                upstream: attempt.upstream.clone(),
                model: attempt.model.clone(),
            };
        }
        failed(Failure::Incomplete)
    }
}

fn has_error(document: &Value) -> bool {
    document.get("error").is_some_and(|error| !error.is_null()) || document["type"] == "error"
}

fn has_item(items: &Value, predicate: impl FnMut(&Value) -> bool) -> bool {
    items
        .as_array()
        .is_some_and(|items| items.iter().any(predicate))
}

fn nonempty(value: &Value) -> bool {
    value.as_str().is_some_and(|value| !value.trim().is_empty())
}

fn claude_stop(reason: &Value) -> bool {
    matches!(
        reason.as_str(),
        Some("end_turn" | "stop_sequence" | "tool_use")
    )
}

fn claude_output(block: &Value) -> bool {
    match block["type"].as_str() {
        Some("text") => nonempty(&block["text"]),
        Some("tool_use") => nonempty(&block["id"]) && nonempty(&block["name"]),
        _ => false,
    }
}

fn codex_output(item: &Value) -> bool {
    match item["type"].as_str() {
        Some("message") => has_item(&item["content"], |content| {
            content["type"] == "output_text" && nonempty(&content["text"])
        }),
        Some("function_call" | "custom_tool_call") => {
            nonempty(&item["call_id"]) && nonempty(&item["name"])
        }
        _ => false,
    }
}

#[cfg(test)]
#[path = "agent_verification_tests.rs"]
mod tests;
