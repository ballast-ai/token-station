//! Read Grok Build's per-turn model usage from ACP session updates.

use super::*;

pub(super) fn collect(root: &Path, interval: Interval) -> Vec<LocalUsage> {
    jsonl::scan_jsonl(
        root,
        &[("sessions", 2)],
        |path| path.components().count() == 3 && path.ends_with("updates.jsonl"),
        interval,
        |path, remaining, rows, room| {
            let mut state = GrokSession::default();
            let interval = Interval {
                start_ms: interval.start_ms.max(fork_start(path).unwrap_or_default()),
                end_ms: interval.end_ms,
            };
            read_log_lines(path, remaining, |line| {
                state.consume(line, interval, room);
                state.rows.len() < room
            });
            rows.extend(state.rows);
        },
    )
}

#[derive(Deserialize)]
struct Summary {
    parent_session_id: Option<String>,
    created_at: Option<String>,
}

fn fork_start(updates: &Path) -> Option<u64> {
    let path = updates.with_file_name("summary.json");
    let metadata = regular_file(&path)?;
    if metadata.len() > MAX_LINE_BYTES as u64 {
        return None;
    }
    let file = open_log_file(&path).ok()?;
    let summary: Summary = serde_json::from_reader(file.take(MAX_LINE_BYTES as u64)).ok()?;
    summary.parent_session_id.as_deref().and_then(identity)?;
    timestamp(summary.created_at.as_deref()?)
}

#[derive(Deserialize)]
struct GrokLine {
    method: String,
    timestamp: Option<u64>,
    params: GrokParams,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct UpdateMeta {
    model_id: Option<String>,
    prompt_id: Option<String>,
    event_id: Option<String>,
    agent_timestamp_ms: Option<u64>,
}

#[derive(Deserialize)]
struct GrokParams {
    update: GrokUpdate,
    #[serde(default, rename = "_meta")]
    meta: UpdateMeta,
}

#[derive(Deserialize)]
struct GrokUpdate {
    #[serde(rename = "sessionUpdate")]
    kind: String,
    prompt_id: Option<String>,
    #[serde(default, rename = "_meta")]
    meta: UpdateMeta,
    usage: Option<GrokUsage>,
}

#[derive(Deserialize)]
struct GrokUsage {
    #[serde(flatten)]
    counts: GrokCounts,
    #[serde(default, rename = "modelUsage")]
    model_usage: BTreeMap<String, GrokCounts>,
}

#[derive(Deserialize)]
#[serde(default, rename_all = "camelCase")]
#[derive(Default)]
struct GrokCounts {
    #[serde(deserialize_with = "deserialize_tokens")]
    input_tokens: Option<u64>,
    #[serde(deserialize_with = "deserialize_tokens")]
    output_tokens: Option<u64>,
    #[serde(deserialize_with = "deserialize_tokens")]
    cached_read_tokens: Option<u64>,
    #[serde(deserialize_with = "deserialize_tokens")]
    cache_creation_tokens: Option<u64>,
    #[serde(deserialize_with = "deserialize_tokens")]
    reasoning_tokens: Option<u64>,
}

impl From<GrokCounts> for Tokens {
    fn from(value: GrokCounts) -> Self {
        // The session updates carry ACP usage with inclusive input tokens.
        Self {
            input_tokens: value.input_tokens,
            output_tokens: value.output_tokens,
            cache_read_tokens: value.cached_read_tokens,
            cache_write_tokens: value.cache_creation_tokens,
            reasoning_tokens: value.reasoning_tokens,
        }
    }
}

#[derive(Default)]
struct GrokSession {
    routes: BTreeMap<String, bool>,
    last_route: Option<(Option<String>, bool)>,
    completed: BTreeMap<(String, Option<String>), usize>,
    rows: Vec<LocalUsage>,
}

impl GrokSession {
    fn consume(&mut self, bytes: &[u8], interval: Interval, room: usize) {
        let Ok(GrokLine {
            method,
            timestamp,
            params,
        }) = serde_json::from_slice(bytes)
        else {
            return;
        };
        if !matches!(method.as_str(), "session/update" | "_x.ai/session/update") {
            return;
        }
        let GrokParams { update, meta } = params;
        let prompt = update
            .prompt_id
            .as_deref()
            .or(update.meta.prompt_id.as_deref())
            .or(meta.prompt_id.as_deref())
            .and_then(identity);
        let asked = update.meta.model_id.as_deref();
        if update.kind == "user_message_chunk" {
            if let Some(model) = asked {
                let gateway = model == "tokenstation";
                if let Some(prompt) = prompt.as_ref() {
                    self.routes.insert(prompt.clone(), gateway);
                }
                self.last_route = Some((prompt, gateway));
            }
            return;
        }
        if update.kind != "turn_completed" {
            return;
        }
        let Some(usage) = update.usage else {
            return;
        };
        let remembered = self.last_route.take().filter(|(previous, _)| {
            previous
                .as_ref()
                .zip(prompt.as_ref())
                .is_none_or(|(previous, completed)| previous == completed)
        });
        let via_gateway = asked
            .map(|model| model == "tokenstation")
            .or_else(|| prompt.as_ref().and_then(|id| self.routes.get(id).copied()))
            .or_else(|| remembered.map(|(_, gateway)| gateway))
            .unwrap_or_default();
        let Some(at) = update_timestamp(timestamp, meta.agent_timestamp_ms)
            .filter(|at| interval.contains(*at))
        else {
            return;
        };
        let id = prompt.or_else(|| meta.event_id.as_deref().and_then(identity));
        if usage.model_usage.is_empty() {
            self.record(id.as_deref(), None, at, usage.counts, via_gateway, room);
        } else {
            for (model, counts) in usage.model_usage {
                self.record(id.as_deref(), Some(model), at, counts, via_gateway, room);
            }
        }
    }

    fn record(
        &mut self,
        id: Option<&str>,
        model: Option<String>,
        at: u64,
        counts: GrokCounts,
        via_gateway: bool,
        room: usize,
    ) {
        let tokens = Tokens::from(counts);
        if !tokens.is_reported() || self.rows.len() >= room {
            return;
        }
        let row = LocalUsage::new(
            "grok-build",
            at,
            model.as_deref().and_then(identity),
            // A prompt can include several calls, and its ID is not a
            // provider request ID that can match a single gateway receipt.
            None,
            tokens,
            via_gateway,
        );
        if let Some(id) = id {
            let index = self
                .completed
                .entry((id.to_owned(), model))
                .or_insert(self.rows.len());
            if let Some(previous) = self.rows.get_mut(*index) {
                previous.apply_replay(row);
                return;
            }
        }
        self.rows.push(row);
    }
}

fn update_timestamp(seconds_or_ms: Option<u64>, agent_ms: Option<u64>) -> Option<u64> {
    let from_record = seconds_or_ms.and_then(|value| {
        if value < 100_000_000_000 {
            value.checked_mul(1_000)
        } else {
            Some(value)
        }
    });
    agent_ms
        .filter(|value| from_record.is_none_or(|at| value.abs_diff(at) < 1_000))
        .or(from_record)
}
