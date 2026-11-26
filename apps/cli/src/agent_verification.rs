//! Ephemeral evidence from newly admitted Desktop Agent generation requests.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;
use token_station_metrics::RequestRecord;
use token_station_protocol::{ErrorCode, StreamOutcome};

use crate::gateway::Reply;
use crate::sse::{MAX_SSE_FRAME_BYTES, SseFrameDecoder, event_data};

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
    BodyTooLarge,
    UploadTimeout,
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
        used_alternate_target: bool,
    },
    Failed {
        reason: Failure,
    },
    ExpiredFailure {
        reason: Failure,
    },
}

struct Observation {
    id: u64,
    started_at: Instant,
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
    pub fn begin(&self, agent: &str) -> Option<u64> {
        self.begin_with_clock(agent, Instant::now)
    }

    fn begin_with_clock(&self, agent: &str, now: impl FnOnce() -> Instant) -> Option<u64> {
        let scope = Scope::from_agent(agent)?;
        let mut slot = self.slot(scope).lock().expect("observation lock");
        let id = NEXT_OBSERVATION.fetch_add(1, Ordering::Relaxed);
        let started_at = now();
        *slot = Some(Observation {
            id,
            started_at,
            deadline: started_at + OBSERVATION_WINDOW,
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
        let Some(entry) = slot.as_ref().filter(|entry| entry.id == id) else {
            return AgentVerificationStatus::Invalidated;
        };
        match entry.status {
            AgentVerificationStatus::Waiting if now >= entry.deadline => {
                AgentVerificationStatus::TimedOut
            }
            AgentVerificationStatus::Failed { reason } if now >= entry.deadline => {
                AgentVerificationStatus::ExpiredFailure { reason }
            }
            _ => entry.status.clone(),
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
        arrived_at: Instant,
    ) -> Option<VerificationTicket> {
        let scope = Scope::from_agent(agent)?;
        if method != "POST" || path != scope.endpoint() {
            return None;
        }
        let slot = self.slot(scope).lock().expect("observation lock");
        let entry = slot.as_ref().filter(|entry| {
            (entry.started_at..entry.deadline).contains(&arrived_at)
                && !matches!(entry.status, AgentVerificationStatus::Succeeded { .. })
        })?;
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
        let Some(entry) = slot.as_mut().filter(|entry| entry.id == ticket.id) else {
            return;
        };
        let first_late_failure = entry.status == AgentVerificationStatus::Waiting
            && matches!(result, AgentVerificationStatus::Failed { .. });
        if !matches!(entry.status, AgentVerificationStatus::Succeeded { .. })
            && (now < entry.deadline || first_late_failure)
        {
            entry.status = result;
        }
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

enum ClaudeBlock {
    Text(bool),
    Tool {
        valid_id_and_name: bool,
        initial_input_is_object: bool,
        arguments: String,
    },
    Other,
    Closed,
}

#[derive(Clone, Copy)]
pub(crate) enum TerminalEvidence {
    StreamComplete,
    BufferedComplete,
    Failed(Failure),
    GatewayFailure,
}

impl TerminalEvidence {
    pub(crate) fn with_rendered_failure(self, code: Option<ErrorCode>) -> Self {
        match (self, code) {
            (Self::Failed(_), Some(code)) => Self::Failed(failure_for_code(code)),
            _ => self,
        }
    }
}

pub(crate) struct ReplyEvidence {
    scope: Scope,
    frames: Option<SseFrameDecoder>,
    output: bool,
    claude_blocks: BTreeMap<u64, ClaudeBlock>,
    claude_argument_bytes: usize,
    state: ReplyState,
}

impl ReplyEvidence {
    fn new(scope: Scope) -> Self {
        Self {
            scope,
            frames: Some(SseFrameDecoder::default()),
            output: false,
            claude_blocks: BTreeMap::new(),
            claude_argument_bytes: 0,
            state: ReplyState::Pending,
        }
    }

    pub(crate) fn for_ticket(ticket: VerificationTicket) -> Self {
        Self::new(ticket.scope)
    }

    // Freeze the first terminal's evidence on the reply that carries it.
    pub(crate) fn observe(&mut self, reply: &Reply) -> Option<TerminalEvidence> {
        let terminal = match reply {
            Reply::BeginJson(reply) => {
                self.frames.as_ref()?;
                if (200..300).contains(&reply.status) {
                    if let Ok(document) = serde_json::from_str::<Value>(&reply.body) {
                        self.document(&document);
                    } else {
                        self.state = ReplyState::Invalid;
                    }
                    self.terminal_evidence(TerminalEvidence::BufferedComplete)
                } else {
                    TerminalEvidence::GatewayFailure
                }
            }
            Reply::Chunk(chunk) => {
                // Decode incrementally so an invalid trailing frame cannot erase this terminal.
                let mut terminal = None;
                for line in chunk.split_inclusive('\n') {
                    let Ok(frames) = self.frames.as_mut()?.push(line.as_bytes()) else {
                        self.frames = None;
                        self.claude_blocks.clear();
                        return None;
                    };
                    if let Some(found) = frames.iter().find_map(|frame| self.event(frame)) {
                        terminal = Some(found);
                        break;
                    }
                }
                terminal?
            }
            Reply::BeginStream => return None,
        };
        self.frames = None;
        self.claude_blocks.clear();
        Some(terminal)
    }

    fn document(&mut self, document: &Value) {
        let (items, evidence) = match self.scope {
            Scope::ClaudeCode => (&document["content"], claude_output as fn(&Value) -> _),
            Scope::Codex => (&document["output"], codex_output as fn(&Value) -> _),
        };
        if has_error(document)
            || !items.as_array().is_some_and(|items| {
                items.iter().all(|item| match evidence(item) {
                    Some(usable) => {
                        self.output |= usable;
                        true
                    }
                    None => false,
                })
            })
        {
            self.state = ReplyState::Invalid;
            return;
        }
        self.state = match self.scope {
            Scope::ClaudeCode
                if document["type"] == "message" && claude_stop(&document["stop_reason"]) =>
            {
                ReplyState::Complete
            }
            Scope::Codex if document["status"] == "completed" => ReplyState::Complete,
            Scope::Codex if document["status"] == "failed" => ReplyState::Invalid,
            _ => ReplyState::Incomplete,
        };
    }

    fn terminal_evidence(&self, complete: TerminalEvidence) -> TerminalEvidence {
        match self.state {
            ReplyState::Complete if self.output => complete,
            ReplyState::Invalid => TerminalEvidence::Failed(Failure::ProviderProtocol),
            _ => TerminalEvidence::Failed(Failure::Incomplete),
        }
    }

    fn event(&mut self, frame: &str) -> Option<TerminalEvidence> {
        let payload = event_data(frame)?;
        if matches!(payload.trim(), "" | "[DONE]") {
            return None;
        }
        let Ok(event) = serde_json::from_str::<Value>(&payload) else {
            self.state = ReplyState::Invalid;
            return None;
        };
        let kind = event["type"].as_str();
        if kind == Some("error") {
            return Some(TerminalEvidence::Failed(Failure::ProviderProtocol));
        }
        if has_error(&event) {
            self.state = ReplyState::Invalid;
        }
        let valid = !matches!(self.state, ReplyState::Incomplete | ReplyState::Invalid);
        match (self.scope, kind) {
            (Scope::Codex, Some("response.failed")) => {
                Some(TerminalEvidence::Failed(Failure::ProviderUnavailable))
            }
            (Scope::Codex, Some("response.incomplete")) => {
                Some(TerminalEvidence::Failed(Failure::Incomplete))
            }
            (Scope::Codex, Some("response.completed")) => {
                if valid {
                    self.document(&event["response"]);
                }
                Some(self.terminal_evidence(TerminalEvidence::StreamComplete))
            }
            (Scope::ClaudeCode, _) => {
                if valid {
                    self.claude_event(&event);
                }
                (kind == Some("message_stop"))
                    .then(|| self.terminal_evidence(TerminalEvidence::StreamComplete))
            }
            _ => None,
        }
    }

    fn claude_event(&mut self, event: &Value) {
        let kind = event["type"].as_str().unwrap_or_default();
        match kind {
            "message_start"
                if self.state == ReplyState::Pending && event["message"]["type"] == "message" =>
            {
                self.state = ReplyState::ClaudeStreaming;
            }
            "content_block_start" | "content_block_delta" | "content_block_stop" => {
                if self.state != ReplyState::ClaudeStreaming
                    || !self.claude_block_event(kind, event)
                {
                    self.state = ReplyState::Incomplete;
                }
            }
            "message_delta" if self.state == ReplyState::ClaudeStreaming => {
                let reason = &event["delta"]["stop_reason"];
                if !reason.is_null() {
                    let all_closed = self
                        .claude_blocks
                        .values()
                        .all(|block| matches!(block, ClaudeBlock::Closed));
                    self.state = if all_closed && claude_stop(reason) {
                        ReplyState::ClaudeStopped
                    } else {
                        ReplyState::Incomplete
                    };
                }
            }
            "message_stop" if self.state == ReplyState::ClaudeStopped => {
                self.state = ReplyState::Complete;
            }
            "message_start" | "message_stop" => self.state = ReplyState::Incomplete,
            _ => {}
        }
    }

    fn claude_block_event(&mut self, kind: &str, event: &Value) -> bool {
        let Some(index) = event["index"].as_u64() else {
            return false;
        };
        if kind == "content_block_start" {
            let std::collections::btree_map::Entry::Vacant(entry) = self.claude_blocks.entry(index)
            else {
                return false;
            };
            let block = &event["content_block"];
            entry.insert(match block["type"].as_str() {
                Some("text") => ClaudeBlock::Text(nonempty(&block["text"])),
                Some("tool_use") => ClaudeBlock::Tool {
                    valid_id_and_name: nonempty(&block["id"]) && nonempty(&block["name"]),
                    initial_input_is_object: block["input"].is_object(),
                    arguments: String::new(),
                },
                _ => ClaudeBlock::Other,
            });
            return true;
        }
        let Some(block) = self.claude_blocks.get_mut(&index) else {
            return false;
        };
        if kind == "content_block_stop" {
            match std::mem::replace(block, ClaudeBlock::Closed) {
                ClaudeBlock::Text(usable) => self.output |= usable,
                ClaudeBlock::Tool {
                    valid_id_and_name,
                    initial_input_is_object,
                    arguments,
                } => {
                    self.claude_argument_bytes -= arguments.len();
                    let valid_input = if arguments.is_empty() {
                        initial_input_is_object
                    } else {
                        serde_json::from_str::<Value>(&arguments)
                            .is_ok_and(|input| input.is_object())
                    };
                    if !valid_id_and_name || !valid_input {
                        return false;
                    }
                    self.output = true;
                }
                ClaudeBlock::Other => {}
                ClaudeBlock::Closed => return false,
            }
            return true;
        }
        let delta = &event["delta"];
        match (block, delta["type"].as_str()) {
            (ClaudeBlock::Text(usable), Some("text_delta")) if delta["text"].is_string() => {
                *usable |= nonempty(&delta["text"]);
            }
            (ClaudeBlock::Tool { arguments, .. }, Some("input_json_delta"))
                if let Some(fragment) = delta["partial_json"].as_str()
                    && fragment.len() <= MAX_SSE_FRAME_BYTES - self.claude_argument_bytes =>
            {
                arguments.push_str(fragment);
                self.claude_argument_bytes += fragment.len();
            }
            (ClaudeBlock::Closed, _)
            | (_, Some("text_delta"))
            | (ClaudeBlock::Tool { .. }, Some("input_json_delta")) => return false,
            _ => {}
        }
        true
    }
}

pub(crate) struct SettledRequest {
    target: Option<AgentVerificationStatus>,
    completed: bool,
    failure: Failure,
}

impl SettledRequest {
    pub(crate) fn from_record(record: &RequestRecord) -> Self {
        let attempt = record.attempt_records.last();
        let terminal = attempt.and_then(|attempt| attempt.stream_outcome);
        let target = attempt
            .zip(record.routing.as_ref())
            .and_then(|(attempt, route)| {
                (attempt
                    .http_status
                    .is_some_and(|status| (200..300).contains(&status))
                    && attempt.upstream == route.upstream
                    && attempt.model == route.model)
                    .then(|| AgentVerificationStatus::Succeeded {
                        request_id: record.request_id.clone(),
                        upstream: attempt.upstream.clone(),
                        model: attempt.model.clone(),
                        used_alternate_target: record.decision.as_ref().is_some_and(|initial| {
                            initial.upstream != attempt.upstream || initial.model != attempt.model
                        }),
                    })
            });
        Self {
            target,
            completed: (200..300).contains(&record.status)
                && terminal == Some(StreamOutcome::Complete),
            failure: record_failure(record),
        }
    }

    pub(crate) fn result(self, terminal: Option<TerminalEvidence>) -> AgentVerificationStatus {
        let reason = match terminal {
            // A native relay can record an error after the terminal the client received.
            Some(TerminalEvidence::StreamComplete) => {
                return self.target.unwrap_or(AgentVerificationStatus::Failed {
                    reason: Failure::Incomplete,
                });
            }
            Some(TerminalEvidence::BufferedComplete) if self.completed => {
                return self.target.unwrap_or(AgentVerificationStatus::Failed {
                    reason: Failure::Incomplete,
                });
            }
            Some(TerminalEvidence::Failed(reason)) => reason,
            _ => self.failure,
        };
        AgentVerificationStatus::Failed { reason }
    }
}

fn record_failure(record: &RequestRecord) -> Failure {
    let attempt = record.attempt_records.last();
    if record.status == 499
        || attempt.and_then(|attempt| attempt.stream_outcome)
            == Some(StreamOutcome::ClientCancelled)
    {
        return Failure::Cancelled;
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
            failure_for_code(code)
        };
        return reason;
    }
    Failure::Incomplete
}

fn failure_for_code(code: ErrorCode) -> Failure {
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

// None marks an invalid client-tool item. Other output does not count as usable.
fn claude_output(block: &Value) -> Option<bool> {
    match block["type"].as_str() {
        Some("text") => Some(nonempty(&block["text"])),
        Some("tool_use") => {
            (nonempty(&block["id"]) && nonempty(&block["name"]) && block["input"].is_object())
                .then_some(true)
        }
        _ => Some(false),
    }
}

fn codex_output(item: &Value) -> Option<bool> {
    let valid_tool = match item["type"].as_str() {
        Some("message") => {
            return Some(has_item(&item["content"], |content| {
                content["type"] == "output_text" && nonempty(&content["text"])
            }));
        }
        Some("function_call") => {
            nonempty(&item["call_id"])
                && nonempty(&item["name"])
                && item["arguments"].as_str().is_some_and(|arguments| {
                    serde_json::from_str::<Value>(arguments).is_ok_and(|input| input.is_object())
                })
        }
        Some("custom_tool_call") => {
            nonempty(&item["call_id"]) && nonempty(&item["name"]) && item["input"].is_string()
        }
        Some("local_shell_call") => nonempty(&item["call_id"]) && item["action"].is_object(),
        Some("tool_search_call") => nonempty(item.get("call_id").unwrap_or(&item["id"])),
        _ => return Some(false),
    };
    valid_tool.then_some(true)
}

#[cfg(test)]
pub(crate) use tests::terminal_record;

#[cfg(test)]
#[path = "agent_verification_tests.rs"]
mod tests;
