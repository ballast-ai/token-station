use super::*;
use std::collections::{btree_map::Entry, BTreeSet};

const MAX_CODEX_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_CODEX_FILE_BYTES: u64 = 512 * 1024 * 1024;

pub(super) fn codex(root: &Path, interval: Interval) -> JsonlScan {
    let mut previous_rollouts = BTreeMap::new();
    scan_jsonl_bounded(
        root,
        &[("sessions", 3), ("archived_sessions", 3)],
        |path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("rollout-"))
        },
        interval,
        MAX_CODEX_BYTES,
        |path, remaining, rows, room| {
            let mut state = CodexState::default();
            let mut complete =
                read_log_lines_bounded(path, remaining, MAX_CODEX_FILE_BYTES, |line| {
                    if !irrelevant_codex_line(line) {
                        state.consume(line);
                    }
                    state.observations.len() < MAX_ROWS_PER_SOURCE
                });
            let before_scan = rows.len();
            // The companion checkpoint can arrive after midnight. Match it
            // before applying the selected range to the response timestamp.
            for (row, key) in state
                .into_rows()
                .into_iter()
                .filter(|(row, _)| interval.contains(row.observed_at_ms))
            {
                if let Some(key) = key {
                    let position = previous_rollouts.entry(key).or_insert(rows.len());
                    if *position < before_scan {
                        rows[*position].apply_replay(row);
                        continue;
                    }
                }
                if rows.len() - before_scan == room {
                    complete = false;
                    break;
                }
                rows.push(row);
            }
            complete
        },
    )
}

fn irrelevant_codex_line(line: &[u8]) -> bool {
    // Only take the fast path for Codex's compact serialization. Other
    // valid JSONL layouts still go through the normal parser.
    let Some(timestamp) = line.strip_prefix(b"{\"timestamp\":\"") else {
        return false;
    };
    let Some(position) = memchr::memchr(b'"', &timestamp[..timestamp.len().min(40)]) else {
        return false;
    };
    let Some(envelope) = timestamp[position..].strip_prefix(b"\",\"type\":\"") else {
        return false;
    };
    if envelope.starts_with(b"response_item\"") {
        return true;
    }
    let Some(event) = envelope.strip_prefix(b"event_msg\",\"payload\":{\"type\":\"") else {
        return false;
    };
    let Some(end) = memchr::memchr(b'"', &event[..event.len().min(64)]) else {
        return false;
    };
    !matches!(
        &event[..end],
        b"task_started" | b"thread_settings_applied" | b"token_count"
    )
}

pub(super) fn claude(root: &Path, history: Interval, selection: Interval) -> JsonlScan {
    claude_bounded(root, history, selection, ClaudeScanLimits::default())
}

pub(super) struct ClaudeScanLimits {
    pub(super) files: usize,
    pub(super) file_bytes: u64,
    pub(super) total_bytes: u64,
    pub(super) rows: usize,
}

impl Default for ClaudeScanLimits {
    fn default() -> Self {
        Self {
            files: MAX_FILES,
            file_bytes: MAX_SCAN_FILE_BYTES,
            total_bytes: MAX_SOURCE_BYTES,
            rows: MAX_ROWS_PER_SOURCE,
        }
    }
}

pub(super) fn claude_bounded(
    root: &Path,
    history: Interval,
    selection: Interval,
    limits: ClaudeScanLimits,
) -> JsonlScan {
    let (files, incomplete) = discover_jsonl(root, &[("projects", 6)], |_| true, history);
    let mut scan = JsonlScan {
        partial: incomplete || files.len() > limits.files,
        ..JsonlScan::default()
    };
    let mut bytes_left = limits.total_bytes;
    let mut windows = Vec::new();
    for file in files.into_iter().take(limits.files) {
        let len = file.size.min(limits.file_bytes).min(bytes_left);
        bytes_left -= len;
        scan.partial |= len < file.size;
        if len > 0 {
            windows.push((file.path, file.size - len, len));
        }
    }

    // Select identities with usage in the query. Keep historical usage out
    // of the selection budget until replay dates can be resolved.
    let mut candidates = ClaudeCandidates::default();
    for (path, start, len) in &windows {
        let complete = read_log_window(path, *start, *len, |line| {
            if let Some(observation) = ClaudeObservation::parse(line, selection) {
                if let Some(row) = observation.usage() {
                    scan.partial |= candidates.retain(row, limits.rows);
                }
            }
            true
        });
        scan.partial |= !complete;
    }
    scan.rows = candidates.anonymous.into_values().collect();
    let mut usage = ClaudeUsage::from_candidates(candidates.identities.into_keys());
    drop(candidates.ordered);

    if !usage.requests.is_empty() || !usage.messages.is_empty() {
        // Discover explicit bridges even if their snapshots have no usage.
        // Keep only endpoints of the retained candidates to bound memory.
        for (path, start, len) in &windows {
            let complete = read_log_window(path, *start, *len, |line| {
                if let Some(observation) = ClaudeObservation::parse(line, history) {
                    usage.observe_bridge(&observation);
                }
                true
            });
            scan.partial |= !complete;
        }
        usage.include_linked_endpoints();

        // With both endpoints in scope, read actual usage and test their
        // evidence against all observed pairs before assigning report dates.
        for (path, start, len) in &windows {
            let complete = read_log_window(path, *start, *len, |line| {
                if let Some(observation) = ClaudeObservation::parse(line, history) {
                    usage.record(observation);
                }
                true
            });
            scan.partial |= !complete;
        }
    }

    scan.partial |= usage.history_budget.exceeded;
    scan.rows.extend(
        usage
            .into_rows()
            .into_iter()
            .filter(|row| selection.contains(row.observed_at_ms)),
    );
    if scan.rows.len() > limits.rows {
        scan.rows
            .sort_by_key(|row| std::cmp::Reverse(row.observed_at_ms));
        scan.rows.truncate(limits.rows);
        scan.partial = true;
    }
    scan
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum ClaudeIdentity {
    Request(String, ClaudeRawVariant),
    Message(String, Option<String>),
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ClaudeRawVariant {
    message_id: Option<String>,
    model: Option<String>,
}

impl ClaudeRawVariant {
    fn from_usage(row: &LocalUsage) -> Self {
        Self {
            message_id: row.client_message_id.clone(),
            model: row.model.clone(),
        }
    }
}

#[derive(Default)]
struct ClaudeCandidates {
    identities: BTreeMap<ClaudeIdentity, u64>,
    ordered: BTreeSet<(u64, ClaudeIdentity)>,
    anonymous: BTreeMap<(u64, usize), LocalUsage>,
    sequence: usize,
}

impl ClaudeCandidates {
    /// Return true when a potential selected record was dropped at a cap.
    fn retain(&mut self, row: LocalUsage, max_rows: usize) -> bool {
        let at = row.observed_at_ms;
        let key = if let Some(id) = row.request_id.as_ref() {
            ClaudeIdentity::Request(id.clone(), ClaudeRawVariant::from_usage(&row))
        } else if let Some(id) = &row.client_message_id {
            ClaudeIdentity::Message(id.clone(), row.model.clone())
        } else {
            self.anonymous.insert((at, self.sequence), row);
            self.sequence += 1;
            if self.anonymous.len() > max_rows {
                self.anonymous.pop_first();
                return true;
            }
            return false;
        };

        match self.identities.entry(key.clone()) {
            Entry::Occupied(entry) if *entry.get() >= at => return false,
            Entry::Occupied(mut entry) => {
                self.ordered.remove(&(entry.insert(at), key.clone()));
            }
            Entry::Vacant(entry) => {
                entry.insert(at);
            }
        }
        self.ordered.insert((at, key));
        if self.identities.len() > max_rows.saturating_mul(2) {
            if let Some((_, oldest)) = self.ordered.pop_first() {
                self.identities.remove(&oldest);
            }
            return true;
        }
        false
    }
}

#[derive(Default)]
enum ClaudeEvidence {
    #[default]
    Missing,
    Unique(String),
    Conflicting,
}

impl ClaudeEvidence {
    fn observe(&mut self, value: &str) {
        match self {
            Self::Missing => *self = Self::Unique(value.to_owned()),
            Self::Unique(prior) if prior != value => *self = Self::Conflicting,
            _ => {}
        }
    }

    fn unique(&self) -> Option<&str> {
        match self {
            Self::Unique(value) => Some(value),
            _ => None,
        }
    }
}

#[derive(Default)]
struct ClaudeRawUsage {
    messages: ClaudeEvidence,
    models: ClaudeEvidence,
    variants: BTreeMap<ClaudeRawVariant, Option<LocalUsage>>,
    row: Option<LocalUsage>,
}

#[derive(Default)]
struct ClaudeMessageUsage {
    requests: ClaudeEvidence,
    models: BTreeMap<Option<String>, Option<LocalUsage>>,
}

#[derive(Default)]
struct ClaudeUsage {
    requests: BTreeMap<String, ClaudeRawUsage>,
    messages: BTreeMap<String, ClaudeMessageUsage>,
    history_budget: ClaudeHistoryBudget,
}

#[derive(Default)]
struct ClaudeHistoryBudget {
    variants: usize,
    exceeded: bool,
}

impl ClaudeHistoryBudget {
    fn retain<Key: Ord>(
        &mut self,
        variants: &mut BTreeMap<Key, Option<LocalUsage>>,
        variant: Key,
        row: LocalUsage,
    ) {
        match variants.entry(variant) {
            Entry::Occupied(mut entry) => merge_claude_usage(entry.get_mut(), row),
            Entry::Vacant(entry) => {
                // Selected variants already have a slot. Bound additional
                // history without evicting observations in the report range.
                if self.variants < MAX_ROWS_PER_SOURCE {
                    self.variants += 1;
                    entry.insert(Some(row));
                } else {
                    self.exceeded = true;
                }
            }
        }
    }
}

impl ClaudeUsage {
    fn from_candidates(candidates: impl IntoIterator<Item = ClaudeIdentity>) -> Self {
        let mut usage = Self::default();
        for candidate in candidates {
            match candidate {
                ClaudeIdentity::Request(id, variant) => {
                    usage
                        .requests
                        .entry(id)
                        .or_default()
                        .variants
                        .insert(variant, None);
                }
                ClaudeIdentity::Message(id, model) => {
                    usage
                        .messages
                        .entry(id)
                        .or_default()
                        .models
                        .insert(model, None);
                }
            }
        }
        usage
    }

    fn observe_bridge(&mut self, observation: &ClaudeObservation) {
        let (Some(request_id), Some(message_id)) = (
            observation.raw_request_id.as_deref(),
            observation.client_message_id.as_deref(),
        ) else {
            return;
        };
        if let Some(request) = self.requests.get_mut(request_id) {
            request.messages.observe(message_id);
        }
        if let Some(message) = self.messages.get_mut(message_id) {
            message.requests.observe(request_id);
        }
    }

    fn include_linked_endpoints(&mut self) {
        // Add the mutually checked endpoints at most once. If a raw ID or
        // message has several explicit endpoints, it cannot anchor an alias.
        for id in self
            .requests
            .values()
            .filter_map(|request| request.messages.unique())
        {
            self.messages.entry(id.to_owned()).or_default();
        }
        for id in self
            .messages
            .values()
            .filter_map(|message| message.requests.unique())
        {
            self.requests.entry(id.to_owned()).or_default();
        }
    }

    fn record(&mut self, observation: ClaudeObservation) {
        self.observe_bridge(&observation);
        if let Some(id) = observation.raw_request_id.as_deref() {
            if let Some(request) = self.requests.get_mut(id) {
                if let Some(model) = observation.model.as_deref().and_then(identity) {
                    request.models.observe(&model);
                }
                if let Some(row) = observation.usage() {
                    let variant = ClaudeRawVariant::from_usage(&row);
                    self.history_budget
                        .retain(&mut request.variants, variant, row);
                }
            }
        } else if let Some(message) = observation
            .client_message_id
            .as_deref()
            .and_then(|id| self.messages.get_mut(id))
        {
            let Some(row) = observation.usage() else {
                return;
            };
            self.history_budget
                .retain(&mut message.models, row.model.clone(), row);
        }
    }

    fn into_rows(mut self) -> Vec<LocalUsage> {
        let mut rows = Vec::new();
        for request in self.requests.values_mut() {
            request.resolve_variants(&mut rows);
        }
        for (id, mut message) in self.messages {
            message.models.retain(|_, row| row.is_some());
            let request = (!self.history_budget.exceeded)
                .then(|| message.requests.unique())
                .flatten()
                .and_then(|request_id| {
                    self.requests
                        .get_mut(request_id)
                        .map(|row| (request_id, row))
                })
                .filter(|(_, request)| {
                    !request.has_conflict() && request.messages.unique() == Some(id.as_str())
                });
            if let Some((request_id, request)) = request {
                for mut row in message.models.into_values().flatten() {
                    let model_matches = request
                        .models
                        .unique()
                        .is_some_and(|model| row.model.as_deref() == Some(model));
                    if model_matches {
                        row.request_id = Some(request_id.to_owned());
                        merge_claude_usage(&mut request.row, row);
                    } else {
                        row.client_message_id = None;
                        rows.push(row);
                    }
                }
                if let Some(row) = &mut request.row {
                    row.client_message_id = Some(id);
                }
            } else {
                let can_correlate = !self.history_budget.exceeded
                    && matches!(message.requests, ClaudeEvidence::Missing);
                let use_message_id = can_correlate && message.models.len() == 1;
                for mut row in message.models.into_values().flatten() {
                    if !use_message_id {
                        row.client_message_id = None;
                    }
                    rows.push(row);
                }
            }
        }
        rows.extend(self.requests.into_values().filter_map(|request| {
            let mut row = request.row?;
            if let Some(model) = request.models.unique() {
                row.model = Some(model.to_owned());
            }
            Some(row)
        }));
        rows
    }
}

impl ClaudeRawUsage {
    fn has_conflict(&self) -> bool {
        matches!(self.messages, ClaudeEvidence::Conflicting)
            || matches!(self.models, ClaudeEvidence::Conflicting)
    }

    fn resolve_variants(&mut self, rows: &mut Vec<LocalUsage>) {
        let conflicting = self.has_conflict();
        for mut row in std::mem::take(&mut self.variants).into_values().flatten() {
            row.client_message_id = None;
            if conflicting {
                // The shared raw ID cannot distinguish these observations.
                // Keep each variant's counters and date without linking it.
                row.request_id = None;
                rows.push(row);
            } else {
                merge_claude_usage(&mut self.row, row);
            }
        }
    }
}

fn merge_claude_usage(target: &mut Option<LocalUsage>, row: LocalUsage) {
    if let Some(prior) = target {
        prior.apply_replay(row);
    } else {
        *target = Some(row);
    }
}

pub(super) fn scan_jsonl(
    root: &Path,
    subdirectories: &[(&str, usize)],
    file_matches: impl Fn(&Path) -> bool,
    interval: Interval,
    mut parse: impl FnMut(&Path, &mut u64, &mut Vec<LocalUsage>, usize),
) -> Vec<LocalUsage> {
    scan_jsonl_bounded(
        root,
        subdirectories,
        file_matches,
        interval,
        MAX_SOURCE_BYTES,
        |path, remaining, rows, room| {
            parse(path, remaining, rows, room);
            true
        },
    )
    .rows
}

#[derive(Default)]
pub(super) struct JsonlScan {
    pub(super) rows: Vec<LocalUsage>,
    pub(super) partial: bool,
}

fn scan_jsonl_bounded(
    root: &Path,
    subdirectories: &[(&str, usize)],
    file_matches: impl Fn(&Path) -> bool,
    interval: Interval,
    mut remaining_bytes: u64,
    mut parse: impl FnMut(&Path, &mut u64, &mut Vec<LocalUsage>, usize) -> bool,
) -> JsonlScan {
    let (files, partial) = discover_jsonl(root, subdirectories, file_matches, interval);
    let mut scan = JsonlScan {
        partial,
        ..JsonlScan::default()
    };
    for file in files {
        if remaining_bytes == 0 || scan.rows.len() >= MAX_ROWS_PER_SOURCE {
            scan.partial = true;
            break;
        }
        let room = MAX_ROWS_PER_SOURCE - scan.rows.len();
        scan.partial |= !parse(&file.path, &mut remaining_bytes, &mut scan.rows, room);
    }
    scan
}

fn discover_jsonl(
    root: &Path,
    subdirectories: &[(&str, usize)],
    file_matches: impl Fn(&Path) -> bool,
    interval: Interval,
) -> (Vec<UsageFile>, bool) {
    let Ok(root) = root.canonicalize() else {
        return (Vec::new(), false);
    };
    let mut files = Vec::new();
    let mut partial = false;
    for (subdirectory, depth) in subdirectories {
        let source = root.join(subdirectory);
        let (discovered, bounded) = discover_files_bounded(&source, *depth, |path, metadata| {
            let touched = metadata_modified_ms(metadata);
            (path.extension()? == "jsonl"
                && file_matches(path.strip_prefix(&source).ok()?)
                && touched >= interval.start_ms)
                .then_some(touched)
        });
        files.extend(discovered);
        partial |= bounded;
    }
    files.sort_unstable_by(|a, b| {
        b.changed_at_ms
            .cmp(&a.changed_at_ms)
            .then_with(|| a.path.cmp(&b.path))
    });
    partial |= files.len() > MAX_FILES;
    files.truncate(MAX_FILES);
    (files, partial)
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexPayload {
    #[serde(rename = "type")]
    kind: String,
    id: Option<String>,
    session_id: Option<String>,
    thread_id: Option<String>,
    turn_id: Option<String>,
    response_id: Option<String>,
    request_id: Option<String>,
    model: Option<String>,
    model_provider: Option<String>,
    info: Option<CodexCount>,
    usage: Option<Tokens>,
    thread_token_usage: Option<Tokens>,
    thread_settings: Option<CodexSettings>,
}

#[derive(Deserialize)]
struct CodexSettings {
    model: Option<String>,
    model_provider: Option<String>,
}

#[derive(Deserialize)]
struct CodexCount {
    last_token_usage: Option<Tokens>,
    total_token_usage: Option<Tokens>,
}

#[derive(Deserialize)]
struct CodexLine {
    #[serde(rename = "type")]
    kind: String,
    timestamp: String,
    payload: CodexPayload,
}

#[derive(Default)]
struct CodexState {
    session: Option<String>,
    current_turn: Option<String>,
    model_without_turn: Option<String>,
    turn_models: BTreeMap<String, String>,
    previous_total: Option<Tokens>,
    epoch: u32,
    gateway: bool,
    observations: Vec<CodexObservation>,
}

struct CodexObservation {
    row: LocalUsage,
    session: Option<String>,
    turn: Option<String>,
    usage: Tokens,
    total: Option<Tokens>,
    epoch: u32,
    explicit: bool,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct LegacyRolloutKey {
    session: String,
    observed_at_ms: u64,
    turn: Option<String>,
    usage: Tokens,
    total: Tokens,
}

impl CodexObservation {
    fn same_turn(&self, other: &Self) -> bool {
        self.turn.is_some() && self.turn == other.turn
    }

    fn compatible_context(&self, other: &Self) -> bool {
        self.turn
            .as_ref()
            .zip(other.turn.as_ref())
            .is_none_or(|(a, b)| a == b)
            && self
                .row
                .model
                .as_ref()
                .zip(other.row.model.as_ref())
                .is_none_or(|(a, b)| a == b)
    }

    fn matches_exact_checkpoint(&self, checkpoint: &Self) -> bool {
        self.epoch == checkpoint.epoch
            && self.total.is_some()
            && self.total == checkpoint.total
            && (self.same_turn(checkpoint)
                || self
                    .row
                    .observed_at_ms
                    .abs_diff(checkpoint.row.observed_at_ms)
                    <= 5_000)
            && self.usage.agree_with(checkpoint.usage)
            && self.compatible_context(checkpoint)
    }

    fn matches_following_checkpoint(&self, checkpoint: &Self) -> bool {
        self.same_turn(checkpoint)
            && self.total.is_some()
            && checkpoint.total.is_some()
            && self.usage.input_tokens.is_some()
            && self.usage.output_tokens.is_some()
            && self.usage == checkpoint.usage
            && self.compatible_context(checkpoint)
    }

    fn legacy_key(&self) -> Option<LegacyRolloutKey> {
        if self.explicit {
            return None;
        }
        Some(LegacyRolloutKey {
            session: self.session.clone()?,
            observed_at_ms: self.row.observed_at_ms,
            turn: self.turn.clone(),
            usage: self.usage,
            total: self.total?,
        })
    }
}

impl CodexState {
    fn consume(&mut self, bytes: &[u8]) {
        let Ok(CodexLine {
            kind,
            timestamp: observed_at,
            payload,
        }) = serde_json::from_slice(bytes)
        else {
            return;
        };
        let provider = payload
            .model_provider
            .as_deref()
            .or_else(|| payload.thread_settings.as_ref()?.model_provider.as_deref());
        if let Some(provider) = provider {
            self.gateway = provider == "tokenstation";
        }
        match (kind.as_str(), payload.kind.as_str()) {
            ("session_meta", _) => {
                self.session = payload
                    .thread_id
                    .as_deref()
                    .and_then(identity)
                    .or_else(|| payload.session_id.as_deref().and_then(identity))
                    .or_else(|| payload.id.as_deref().and_then(identity));
            }
            ("turn_context", _) => {
                self.current_turn = payload.turn_id.as_deref().and_then(identity);
                let model = payload.model.as_deref().and_then(identity);
                self.note_model(model);
            }
            ("event_msg", "task_started") => {
                self.current_turn = payload.turn_id.as_deref().and_then(identity);
                self.model_without_turn = None;
            }
            ("event_msg", "thread_settings_applied") => {
                self.note_model(
                    payload
                        .thread_settings
                        .as_ref()
                        .and_then(|settings| settings.model.as_deref())
                        .and_then(identity),
                );
            }
            ("event_msg", "token_count") => self.count(payload, &observed_at),
            ("token_usage_record", _) => {
                if let Some(usage) = payload.usage.filter(|usage| usage.is_reported()) {
                    self.record(
                        &payload,
                        &observed_at,
                        usage,
                        payload.thread_token_usage,
                        true,
                    );
                }
            }
            _ => {}
        }
    }

    fn note_model(&mut self, model: Option<String>) {
        if let Some(turn) = self.current_turn.as_ref() {
            if let Some(model) = model.as_ref() {
                self.turn_models.insert(turn.clone(), model.clone());
            }
        }
        self.model_without_turn = model;
    }

    fn count(&mut self, payload: CodexPayload, observed_at: &str) {
        let Some(info) = payload.info.as_ref() else {
            return;
        };
        let total = info.total_token_usage.filter(|usage| usage.is_reported());
        let previous = self.previous_total;
        let difference = total
            .zip(previous)
            .and_then(|(now, before)| now.delta_from(before));
        if total.zip(previous).is_some() && difference.is_none() {
            self.epoch += 1;
        }
        if total.is_some() {
            self.previous_total = total;
        }
        if total.is_some() && total == previous {
            return;
        }
        // The first checkpoint may include history from before this rollout.
        // Use only its explicit last-call count without an earlier baseline.
        let usage = info
            .last_token_usage
            .filter(|tokens| tokens.has_positive_field())
            .or_else(|| difference.filter(|tokens| tokens.has_positive_field()));
        if let Some(usage) = usage {
            self.record(&payload, observed_at, usage, total, false);
        }
    }

    fn record(
        &mut self,
        payload: &CodexPayload,
        observed_at: &str,
        usage: Tokens,
        total: Option<Tokens>,
        explicit: bool,
    ) {
        let Some(observed_at_ms) = timestamp(observed_at) else {
            return;
        };
        let turn = payload
            .turn_id
            .as_deref()
            .and_then(identity)
            .or_else(|| self.current_turn.clone());
        let model = payload
            .model
            .as_deref()
            .and_then(identity)
            .or_else(|| self.turn_models.get(turn.as_ref()?).cloned())
            .or_else(|| {
                (turn == self.current_turn)
                    .then(|| self.model_without_turn.clone())
                    .flatten()
            });
        let request_id = payload
            .response_id
            .as_deref()
            .and_then(identity)
            .or_else(|| payload.request_id.as_deref().and_then(identity));
        let session_id = payload
            .thread_id
            .as_deref()
            .and_then(identity)
            .or_else(|| payload.session_id.as_deref().and_then(identity))
            .or_else(|| self.session.clone());
        let next_epoch = explicit
            && total
                .zip(self.previous_total)
                .is_some_and(|(now, before)| now.delta_from(before).is_none());
        self.observations.push(CodexObservation {
            row: LocalUsage::new(
                "codex",
                observed_at_ms,
                model,
                request_id,
                usage,
                self.gateway,
            ),
            session: session_id,
            turn,
            usage,
            total,
            epoch: self.epoch + u32::from(next_epoch),
            explicit,
        });
    }

    fn into_rows(self) -> Vec<(LocalUsage, Option<LegacyRolloutKey>)> {
        let mut paired = BTreeMap::new();
        let mut omit = BTreeSet::new();
        // Match adjacent records first. One stream can reach a total from the
        // other stream on an unrelated call when their baselines differ.
        // Modern Codex writes the per-response record before the checkpoint.
        for exact in [true, false] {
            for (index, pair) in self.observations.windows(2).enumerate() {
                let (response_index, checkpoint_index) = match (pair[0].explicit, pair[1].explicit)
                {
                    (true, false) => (index, index + 1),
                    (false, true) if exact => (index + 1, index),
                    _ => continue,
                };
                let response = &self.observations[response_index];
                let checkpoint = &self.observations[checkpoint_index];
                if response.row.request_id.is_none()
                    || paired.contains_key(&response_index)
                    || omit.contains(&checkpoint_index)
                {
                    continue;
                }
                let matches = if exact {
                    response.matches_exact_checkpoint(checkpoint)
                } else {
                    response.matches_following_checkpoint(checkpoint)
                };
                if matches {
                    paired.insert(response_index, checkpoint.legacy_key());
                    omit.insert(checkpoint_index);
                }
            }
        }
        // Match isolated records by an unambiguous cumulative checkpoint.
        let mut records = BTreeMap::<(u32, Tokens), Vec<usize>>::new();
        for (index, event) in self.observations.iter().enumerate() {
            if let Some(total) = event.total.filter(|_| event.explicit) {
                if event.row.request_id.is_some() && !paired.contains_key(&index) {
                    records.entry((event.epoch, total)).or_default().push(index);
                }
            }
        }
        let mut matched = BTreeMap::<usize, Vec<usize>>::new();
        for (index, event) in self
            .observations
            .iter()
            .enumerate()
            .filter(|(index, event)| !event.explicit && !omit.contains(index))
        {
            let Some(candidates) = event
                .total
                .and_then(|total| records.get(&(event.epoch, total)))
            else {
                continue;
            };
            // Very large collision sets are ambiguous without more identity.
            if candidates.len() > 32 {
                continue;
            }
            let mut candidates = candidates
                .iter()
                .copied()
                .filter(|&candidate| self.observations[candidate].matches_exact_checkpoint(event));
            if let Some(candidate) = candidates.next() {
                if candidates.next().is_none() {
                    matched.entry(candidate).or_default().push(index);
                }
            }
        }
        for (record, counts) in matched {
            if let [count] = counts.as_slice() {
                paired.insert(record, self.observations[*count].legacy_key());
                omit.insert(*count);
            }
        }
        self.observations
            .into_iter()
            .enumerate()
            .filter(|(index, _)| !omit.contains(index))
            .map(|(index, event)| {
                let key = paired.remove(&index).unwrap_or_else(|| event.legacy_key());
                (event.row, key)
            })
            .collect()
    }
}

#[derive(Deserialize)]
struct ClaudeLine {
    #[serde(rename = "type")]
    kind: String,
    timestamp: String,
    #[serde(rename = "requestId")]
    request_id: Option<String>,
    message: Option<ClaudeMessage>,
}

#[derive(Deserialize)]
struct ClaudeMessage {
    id: Option<String>,
    model: Option<String>,
    usage: Option<ClaudeTokens>,
}

#[derive(Deserialize)]
struct ClaudeTokens {
    #[serde(flatten)]
    tokens: Tokens,
    cache_creation: Option<ClaudeCacheCreation>,
}

#[derive(Deserialize)]
struct ClaudeCacheCreation {
    #[serde(default, deserialize_with = "deserialize_tokens")]
    ephemeral_5m_input_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_tokens")]
    ephemeral_1h_input_tokens: Option<u64>,
}

struct ClaudeObservation {
    observed_at_ms: u64,
    raw_request_id: Option<String>,
    client_message_id: Option<String>,
    model: Option<String>,
    usage: Option<ClaudeTokens>,
}

impl ClaudeObservation {
    fn parse(bytes: &[u8], interval: Interval) -> Option<Self> {
        let event: ClaudeLine = serde_json::from_slice(bytes).ok()?;
        if event.kind != "assistant" {
            return None;
        }
        let observed_at_ms = timestamp(&event.timestamp).filter(|at| interval.contains(*at))?;
        let message = event.message?;
        if message.model.as_deref() == Some("<synthetic>") {
            return None;
        }
        Some(Self {
            observed_at_ms,
            raw_request_id: event.request_id.as_deref().and_then(identity),
            client_message_id: message.id.as_deref().and_then(identity),
            model: message.model,
            usage: message.usage,
        })
    }

    fn usage(&self) -> Option<LocalUsage> {
        let usage = self.usage.as_ref()?;
        let mut tokens = usage.tokens;
        let (cache_write_5m, cache_write_1h) =
            usage
                .cache_creation
                .as_ref()
                .map_or((None, None), |creation| {
                    (
                        creation.ephemeral_5m_input_tokens,
                        creation.ephemeral_1h_input_tokens,
                    )
                });
        if tokens.cache_write_tokens.is_none()
            && (cache_write_5m.is_some() || cache_write_1h.is_some())
        {
            tokens.cache_write_tokens = cache_write_5m
                .unwrap_or(0)
                .checked_add(cache_write_1h.unwrap_or(0))
                .filter(|total| *total <= MAX_TOKEN_COUNT);
        }
        if !tokens.is_reported() {
            return None;
        }
        let mut row = LocalUsage::new(
            "claude-code",
            self.observed_at_ms,
            self.model.as_deref().and_then(identity),
            self.raw_request_id.clone(),
            tokens.include_cache(),
            false,
        );
        row.cache_write_5m_tokens = cache_write_5m;
        row.cache_write_1h_tokens = cache_write_1h;
        row.client_message_id.clone_from(&self.client_message_id);
        Some(row)
    }
}
