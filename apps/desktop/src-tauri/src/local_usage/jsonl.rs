use super::*;
use std::collections::BTreeSet;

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

pub(super) fn claude(root: &Path, interval: Interval) -> Vec<LocalUsage> {
    scan_jsonl(
        root,
        &[("projects", 6)],
        |_| true,
        interval,
        |path, remaining, rows, room| {
            let mut found = 0;
            read_log_lines(path, remaining, |line| {
                if let Some(row) = claude_usage(line, interval) {
                    rows.push(row);
                    found += 1;
                }
                found < room
            });
        },
    )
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
    let mut scan = JsonlScan::default();
    let Ok(root) = root.canonicalize() else {
        return scan;
    };
    let mut files = Vec::new();
    for (subdirectory, depth) in subdirectories {
        let source = root.join(subdirectory);
        let (discovered, partial) = discover_files_bounded(&source, *depth, |path, metadata| {
            let touched = metadata_modified_ms(metadata);
            (path.extension()? == "jsonl"
                && file_matches(path.strip_prefix(&source).ok()?)
                && touched >= interval.start_ms)
                .then_some(touched)
        });
        files.extend(discovered);
        scan.partial |= partial;
    }
    files.sort_unstable_by(|a, b| {
        b.changed_at_ms
            .cmp(&a.changed_at_ms)
            .then_with(|| a.path.cmp(&b.path))
    });
    scan.partial |= files.len() > MAX_FILES;
    for file in files.into_iter().take(MAX_FILES) {
        if remaining_bytes == 0 || scan.rows.len() >= MAX_ROWS_PER_SOURCE {
            scan.partial = true;
            break;
        }
        let room = MAX_ROWS_PER_SOURCE - scan.rows.len();
        scan.partial |= !parse(&file.path, &mut remaining_bytes, &mut scan.rows, room);
    }
    scan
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

fn claude_usage(bytes: &[u8], interval: Interval) -> Option<LocalUsage> {
    let event: ClaudeLine = serde_json::from_slice(bytes).ok()?;
    if event.kind != "assistant" {
        return None;
    }
    let observed_at_ms = timestamp(&event.timestamp).filter(|at| interval.contains(*at))?;
    let message = event.message?;
    if message.model.as_deref() == Some("<synthetic>") {
        return None;
    }
    let usage = message.usage?;
    let mut tokens = usage.tokens;
    let (cache_write_5m, cache_write_1h) = usage.cache_creation.map_or((None, None), |creation| {
        (
            creation.ephemeral_5m_input_tokens,
            creation.ephemeral_1h_input_tokens,
        )
    });
    if tokens.cache_write_tokens.is_none() && (cache_write_5m.is_some() || cache_write_1h.is_some())
    {
        tokens.cache_write_tokens = cache_write_5m
            .unwrap_or(0)
            .checked_add(cache_write_1h.unwrap_or(0))
            .filter(|total| *total <= MAX_TOKEN_COUNT);
    }
    if !tokens.is_reported() {
        return None;
    }
    let request_id = event
        .request_id
        .as_deref()
        .and_then(identity)
        .or_else(|| message.id.as_deref().and_then(identity));
    let mut row = LocalUsage::new(
        "claude-code",
        observed_at_ms,
        message.model.as_deref().and_then(identity),
        request_id,
        tokens.include_cache(),
        false,
    );
    row.cache_write_5m_tokens = cache_write_5m;
    row.cache_write_1h_tokens = cache_write_1h;
    Some(row)
}
