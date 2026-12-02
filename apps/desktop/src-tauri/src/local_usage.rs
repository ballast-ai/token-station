//! Read the usage metadata of explicitly enabled local Agent sessions.

mod antigravity;
mod grok;
mod jsonl;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::Deserialize;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

const MAX_LINE_BYTES: usize = 2 * 1024 * 1024;
const MAX_FILES: usize = 2_048;
const MAX_ENTRIES: usize = 100_000;
const MAX_SOURCE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_ROWS_PER_SOURCE: usize = 100_000;
const MAX_SCAN_FILE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_LOOKBACK_MS: u64 = 31 * 86_400_000;
const MAX_TOKEN_COUNT: u64 = i64::MAX as u64;
pub(crate) const SUPPORTED_AGENTS: &[&str] = &["codex", "claude-code", "grok-build", "antigravity"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalUsage {
    pub(crate) agent_id: &'static str,
    pub(crate) model: Option<String>,
    pub(crate) observed_at_ms: u64,
    pub(crate) request_id: Option<String>,
    pub(crate) client_message_id: Option<String>,
    pub(crate) input_tokens: Option<u64>,
    pub(crate) output_tokens: Option<u64>,
    pub(crate) cache_read_tokens: Option<u64>,
    pub(crate) cache_write_tokens: Option<u64>,
    pub(crate) cache_write_5m_tokens: Option<u64>,
    pub(crate) cache_write_1h_tokens: Option<u64>,
    pub(crate) reasoning_tokens: Option<u64>,
    pub(crate) via_gateway: bool,
}

#[derive(Default)]
pub(crate) struct LocalUsageReport {
    pub(crate) rows: Vec<LocalUsage>,
    pub(crate) codex_history_partial: bool,
    pub(crate) claude_history_partial: bool,
    pub(crate) antigravity_history_partial: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
struct Tokens {
    #[serde(default, deserialize_with = "deserialize_tokens")]
    input_tokens: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_tokens")]
    output_tokens: Option<u64>,
    #[serde(
        default,
        alias = "cached_input_tokens",
        alias = "cache_read_input_tokens",
        deserialize_with = "deserialize_tokens"
    )]
    cache_read_tokens: Option<u64>,
    #[serde(
        default,
        alias = "cache_write_input_tokens",
        alias = "cache_creation_input_tokens",
        deserialize_with = "deserialize_tokens"
    )]
    cache_write_tokens: Option<u64>,
    #[serde(
        default,
        alias = "reasoning_output_tokens",
        deserialize_with = "deserialize_tokens"
    )]
    reasoning_tokens: Option<u64>,
}

fn deserialize_tokens<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<u64>::deserialize(deserializer)?.filter(|count| *count <= MAX_TOKEN_COUNT))
}

impl Tokens {
    fn is_reported(self) -> bool {
        self != Self::default()
    }

    fn has_positive_field(self) -> bool {
        [
            self.input_tokens,
            self.output_tokens,
            self.cache_read_tokens,
            self.cache_write_tokens,
            self.reasoning_tokens,
        ]
        .into_iter()
        .flatten()
        .any(|count| count > 0)
    }

    fn include_cache(mut self) -> Self {
        self.input_tokens = self.input_tokens.and_then(|input| {
            input
                .checked_add(self.cache_read_tokens.unwrap_or(0))?
                .checked_add(self.cache_write_tokens.unwrap_or(0))
                .filter(|total| *total <= MAX_TOKEN_COUNT)
        });
        self
    }

    fn delta_from(self, base: Self) -> Option<Self> {
        let change = |value: Option<u64>, previous: Option<u64>| match (value, previous) {
            (Some(value), Some(previous)) => value.checked_sub(previous).map(Some),
            _ => Some(None),
        };
        Some(Self {
            input_tokens: change(self.input_tokens, base.input_tokens)?,
            output_tokens: change(self.output_tokens, base.output_tokens)?,
            cache_read_tokens: change(self.cache_read_tokens, base.cache_read_tokens)?,
            cache_write_tokens: change(self.cache_write_tokens, base.cache_write_tokens)?,
            reasoning_tokens: change(self.reasoning_tokens, base.reasoning_tokens)?,
        })
    }

    fn agree_with(self, other: Self) -> bool {
        fn agree(a: Option<u64>, b: Option<u64>) -> bool {
            a.zip(b).is_none_or(|(left, right)| left == right)
        }
        agree(self.input_tokens, other.input_tokens)
            && agree(self.output_tokens, other.output_tokens)
            && agree(self.cache_read_tokens, other.cache_read_tokens)
            && agree(self.cache_write_tokens, other.cache_write_tokens)
            && agree(self.reasoning_tokens, other.reasoning_tokens)
    }
}

impl LocalUsage {
    fn new(
        agent_id: &'static str,
        observed_at_ms: u64,
        model: Option<String>,
        request_id: Option<String>,
        tokens: Tokens,
        via_gateway: bool,
    ) -> Self {
        Self {
            agent_id,
            model,
            observed_at_ms,
            request_id,
            client_message_id: None,
            input_tokens: tokens.input_tokens,
            output_tokens: tokens.output_tokens,
            cache_read_tokens: tokens.cache_read_tokens,
            cache_write_tokens: tokens.cache_write_tokens,
            cache_write_5m_tokens: None,
            cache_write_1h_tokens: None,
            reasoning_tokens: tokens.reasoning_tokens,
            via_gateway,
        }
    }

    fn apply_replay(&mut self, row: Self) {
        self.observed_at_ms = self.observed_at_ms.min(row.observed_at_ms);
        self.via_gateway |= row.via_gateway;
        self.model = self.model.take().or(row.model);
        self.request_id = self.request_id.take().or(row.request_id);
        self.client_message_id = self.client_message_id.take().or(row.client_message_id);
        self.input_tokens = self.input_tokens.max(row.input_tokens);
        self.output_tokens = self.output_tokens.max(row.output_tokens);
        self.cache_read_tokens = self.cache_read_tokens.max(row.cache_read_tokens);
        self.cache_write_tokens = self.cache_write_tokens.max(row.cache_write_tokens);
        self.cache_write_5m_tokens = self.cache_write_5m_tokens.max(row.cache_write_5m_tokens);
        self.cache_write_1h_tokens = self.cache_write_1h_tokens.max(row.cache_write_1h_tokens);
        self.reasoning_tokens = self.reasoning_tokens.max(row.reasoning_tokens);
    }
}

struct UsageRoots {
    codex: PathBuf,
    claude: PathBuf,
    grok: PathBuf,
    antigravity_app: PathBuf,
    antigravity_insiders: PathBuf,
    antigravity_cli: PathBuf,
}

impl UsageRoots {
    fn for_home(home: &Path) -> Self {
        let gemini = home.join(".gemini");
        Self {
            codex: home.join(".codex"),
            claude: home.join(".claude"),
            grok: home.join(".grok"),
            antigravity_app: gemini.join("antigravity"),
            antigravity_insiders: gemini.join("antigravity-insiders"),
            antigravity_cli: gemini.join("antigravity-cli"),
        }
    }

    fn from_process() -> Option<Self> {
        let home_name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        let mut roots = Self::for_home(&absolute_env(home_name)?);
        if let Some(path) = absolute_env("CODEX_HOME") {
            roots.codex = path;
        }
        if let Some(path) = absolute_env("CLAUDE_CONFIG_DIR") {
            roots.claude = path;
        }
        if let Some(path) = absolute_env("GROK_HOME") {
            roots.grok = path;
        }
        Some(roots)
    }
}

fn absolute_env(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// The desktop command supplies its local calendar cutoff. Limit direct calls
/// as well so that a report cannot request an unbounded scan of Agent files.
pub(crate) fn collect_enabled(
    enabled: &[String],
    cutoff_ms: u64,
    history_cutoff_ms: u64,
    until_ms: u64,
) -> LocalUsageReport {
    if enabled.is_empty() {
        return LocalUsageReport::default();
    }
    UsageRoots::from_process().map_or_else(LocalUsageReport::default, |roots| {
        collect_from_with_history(&roots, enabled, cutoff_ms, history_cutoff_ms, until_ms)
    })
}

#[derive(Clone, Copy)]
struct Interval {
    start_ms: u64,
    end_ms: u64,
}

impl Interval {
    fn contains(self, value: u64) -> bool {
        (self.start_ms..self.end_ms).contains(&value)
    }
}

#[cfg(test)]
fn collect_from(
    roots: &UsageRoots,
    enabled: &[String],
    cutoff_ms: u64,
    until_ms: u64,
) -> LocalUsageReport {
    collect_from_with_history(
        roots,
        enabled,
        cutoff_ms,
        until_ms.saturating_sub(MAX_LOOKBACK_MS),
        until_ms,
    )
}

fn collect_from_with_history(
    roots: &UsageRoots,
    enabled: &[String],
    cutoff_ms: u64,
    history_cutoff_ms: u64,
    until_ms: u64,
) -> LocalUsageReport {
    if cutoff_ms >= until_ms {
        return LocalUsageReport::default();
    }
    let interval = Interval {
        start_ms: cutoff_ms.max(until_ms.saturating_sub(MAX_LOOKBACK_MS)),
        end_ms: until_ms,
    };
    let mut result = LocalUsageReport::default();
    if enabled.iter().any(|agent| agent == "codex") {
        let scan = jsonl::codex(&roots.codex, interval);
        result.codex_history_partial = scan.partial;
        result.rows = scan.rows;
    }
    if enabled.iter().any(|agent| agent == "claude-code") {
        // Replay collapse must see the same history for each selected range.
        // Otherwise a snapshot after midnight looks like a new request.
        let history = Interval {
            start_ms: history_cutoff_ms.max(until_ms.saturating_sub(MAX_LOOKBACK_MS)),
            end_ms: until_ms,
        };
        let scan = jsonl::claude(&roots.claude, history, interval);
        result.claude_history_partial = scan.partial;
        result.rows.extend(scan.rows);
    }
    if enabled.iter().any(|agent| agent == "grok-build") {
        result.rows.extend(grok::collect(&roots.grok, interval));
    }
    if enabled.iter().any(|agent| agent == "antigravity") {
        let (rows, partial) = antigravity::collect(roots, interval);
        result.rows.extend(rows);
        result.antigravity_history_partial = partial;
    }
    result.rows = collapse_native_replays(result.rows);
    result
        .rows
        .retain(|row| interval.contains(row.observed_at_ms));
    result
}

fn collapse_native_replays(rows: Vec<LocalUsage>) -> Vec<LocalUsage> {
    let mut by_id = BTreeMap::new();
    let mut unique: Vec<LocalUsage> = Vec::new();
    for row in rows {
        if let Some(identity) = row.request_id.as_ref() {
            let key = (row.agent_id, identity.clone());
            if let Some(&position) = by_id.get(&key) {
                let usage: &mut LocalUsage = &mut unique[position];
                usage.apply_replay(row);
                continue;
            }
            by_id.insert(key, unique.len());
        }
        unique.push(row);
    }
    unique.sort_by_key(|row| row.observed_at_ms);
    unique
}

fn timestamp(value: &str) -> Option<u64> {
    let parsed = OffsetDateTime::parse(value, &Rfc3339).ok()?;
    u64::try_from(parsed.unix_timestamp_nanos().div_euclid(1_000_000)).ok()
}

fn identity(value: &str) -> Option<String> {
    let valid = !value.is_empty()
        && value.len() <= 256
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'-' | b'_' | b'.' | b':' | b'/' | b'@' | b'+')
        });
    valid.then(|| value.to_owned())
}

fn metadata_modified_ms(metadata: &fs::Metadata) -> u64 {
    metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
        .and_then(|value| u64::try_from(value.as_millis()).ok())
        .unwrap_or(u64::MAX)
}

fn source_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

fn regular_file(path: &Path) -> Option<fs::Metadata> {
    fs::symlink_metadata(path)
        .ok()
        .filter(fs::Metadata::is_file)
}

struct UsageFile {
    path: PathBuf,
    changed_at_ms: u64,
    size: u64,
}

fn discover_files_bounded(
    dir: &Path,
    max_depth: usize,
    mut relevant: impl FnMut(&Path, &fs::Metadata) -> Option<u64>,
) -> (Vec<UsageFile>, bool) {
    let mut directories = vec![(dir.to_path_buf(), 0usize)];
    let mut files = Vec::new();
    let mut visited = 0;
    let mut partial = false;
    'scan: while let Some((folder, depth)) = directories.pop() {
        if !source_directory(&folder) {
            continue;
        }
        let Ok(entries) = fs::read_dir(folder) else {
            continue;
        };
        for item in entries {
            if visited == MAX_ENTRIES {
                partial = true;
                break 'scan;
            }
            visited += 1;
            let Ok(entry) = item else {
                continue;
            };
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() && depth < max_depth {
                directories.push((entry.path(), depth + 1));
            } else if file_type.is_file() {
                let path = entry.path();
                if let Some(metadata) = regular_file(&path) {
                    if let Some(changed_at_ms) = relevant(&path, &metadata) {
                        files.push(UsageFile {
                            path,
                            changed_at_ms,
                            size: metadata.len(),
                        });
                    }
                }
            }
        }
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

fn read_log_lines(path: &Path, remaining_bytes: &mut u64, handle: impl FnMut(&[u8]) -> bool) {
    read_log_lines_bounded(path, remaining_bytes, MAX_SCAN_FILE_BYTES, handle);
}

fn read_log_lines_bounded(
    path: &Path,
    remaining_bytes: &mut u64,
    max_file_bytes: u64,
    handle: impl FnMut(&[u8]) -> bool,
) -> bool {
    let Ok(file) = open_log_file(path) else {
        return false;
    };
    let Ok(metadata) = file.metadata() else {
        return false;
    };
    let limit = (*remaining_bytes).min(max_file_bytes).min(metadata.len());
    let scan = scan_complete_lines(file.take(limit), false, handle);
    *remaining_bytes = remaining_bytes.saturating_sub(scan.bytes);
    scan.finished && scan.bytes == metadata.len()
}

fn read_log_window(path: &Path, start: u64, len: u64, handle: impl FnMut(&[u8]) -> bool) -> bool {
    let Ok(mut file) = open_log_file(path) else {
        return false;
    };
    let mut skip_first = false;
    if start > 0 {
        let mut previous = [0];
        if file.seek(SeekFrom::Start(start - 1)).is_err() || file.read_exact(&mut previous).is_err()
        {
            return false;
        }
        skip_first = previous[0] != b'\n';
    }
    let scan = scan_complete_lines(file.take(len), skip_first, handle);
    scan.finished && scan.bytes == len && !scan.oversized
}

#[derive(Default)]
struct LineScan {
    bytes: u64,
    oversized: bool,
    finished: bool,
}

fn scan_complete_lines(
    reader: impl Read,
    mut skip_first: bool,
    mut handle: impl FnMut(&[u8]) -> bool,
) -> LineScan {
    let mut result = LineScan::default();
    let mut input = BufReader::with_capacity(128 * 1024, reader);
    let mut line = Vec::new();
    let mut oversized = false;
    while let Ok(buffer) = input.fill_buf() {
        if buffer.is_empty() {
            result.finished = true;
            break;
        }
        let end = memchr::memchr(b'\n', buffer);
        let consumed = end.map_or(buffer.len(), |position| position + 1);
        if line.len().saturating_add(consumed) > MAX_LINE_BYTES {
            oversized = true;
            result.oversized = true;
        }
        if !oversized && !skip_first {
            line.extend_from_slice(&buffer[..consumed]);
        }
        input.consume(consumed);
        result.bytes += consumed as u64;
        if end.is_some() {
            if !oversized && !skip_first && !handle(&line) {
                break;
            }
            oversized = false;
            skip_first = false;
            line.clear();
        }
    }
    result
}

fn open_log_file(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("Usage source is not a regular file."));
    }
    Ok(file)
}
