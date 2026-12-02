//! Read Antigravity's conversation metadata and CLI usage records.

use super::*;
use rusqlite::{config::DbConfig, Connection, OpenFlags};

const MAX_METADATA_BYTES: usize = 1_048_576;
const MAX_CONVERSATION_STEPS: usize = 20_000;
const TRANSCRIPT_SUFFIX: &str = ".system_generated/logs/transcript_full.jsonl";

#[derive(Default)]
struct Conversation {
    database: Option<UsageFile>,
    transcript: Option<UsageFile>,
}

impl Conversation {
    fn last_change(&self) -> u64 {
        self.database
            .iter()
            .chain(self.transcript.iter())
            .map(|file| file.changed_at_ms)
            .max()
            .unwrap_or(0)
    }
}

#[derive(Default)]
struct DatabaseUsage {
    calls: BTreeMap<u64, LocalUsage>,
    models: BTreeMap<u64, String>,
}

pub(super) fn collect(roots: &UsageRoots, interval: Interval) -> Vec<LocalUsage> {
    let mut conversations = Vec::new();
    for (root, cli) in [
        (&roots.antigravity_cli, true),
        (&roots.antigravity_app, false),
        (&roots.antigravity_insiders, false),
    ] {
        conversations.extend(discover(root, cli, interval));
    }
    conversations.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.last_change()));
    let mut remaining_log_bytes = MAX_SOURCE_BYTES;
    let mut remaining_db_bytes = MAX_SOURCE_BYTES;
    let mut rows = Vec::new();
    for conversation in conversations.into_iter().take(MAX_FILES) {
        if rows.len() >= MAX_ROWS_PER_SOURCE || remaining_log_bytes + remaining_db_bytes == 0 {
            break;
        }
        let mut data = DatabaseUsage::default();
        let room = MAX_ROWS_PER_SOURCE - rows.len();
        if let Some(file) = conversation
            .database
            .filter(|file| file.size <= remaining_db_bytes)
        {
            remaining_db_bytes -= file.size;
            data = read_database(&file.path, interval).unwrap_or_default();
        }
        if let Some(file) = conversation.transcript {
            read_transcript(&file.path, interval, &mut remaining_log_bytes, &mut data);
        }
        rows.extend(data.calls.into_values().take(room));
    }
    rows
}

fn discover(root: &Path, cli: bool, interval: Interval) -> Vec<Conversation> {
    let Ok(root) = root.canonicalize() else {
        return Vec::new();
    };
    let mut entries = BTreeMap::<String, Conversation>::new();
    let database_files = discover_files(&root.join("conversations"), 0, |path, metadata| {
        if path.extension()? != "db" {
            return None;
        }
        let wal = path.with_extension("db-wal");
        let main_modified = metadata_modified_ms(metadata);
        let modified = regular_file(&wal)
            .map(|metadata| main_modified.max(metadata_modified_ms(&metadata)))
            .unwrap_or(main_modified);
        (modified >= interval.start_ms).then_some(modified)
    });
    for mut file in database_files {
        let Some(id) = file
            .path
            .file_stem()
            .and_then(|value| value.to_str())
            .and_then(identity)
        else {
            continue;
        };
        let wal = file.path.with_extension("db-wal");
        file.size = file
            .size
            .saturating_add(regular_file(&wal).map_or(0, |metadata| metadata.len()));
        entries.entry(id).or_default().database = Some(file);
    }
    if cli {
        let brain = root.join("brain");
        for file in discover_files(&brain, 3, |path, metadata| {
            let relative = path.strip_prefix(&brain).ok()?;
            // Only <conversation>/.system_generated/logs/transcript_full.jsonl.
            if relative.components().count() != 4 || !relative.ends_with(TRANSCRIPT_SUFFIX) {
                return None;
            }
            let modified = metadata_modified_ms(metadata);
            (modified >= interval.start_ms).then_some(modified)
        }) {
            let Some(id) = file
                .path
                .strip_prefix(&brain)
                .ok()
                .and_then(|path| path.components().next())
                .and_then(|part| part.as_os_str().to_str())
                .and_then(identity)
            else {
                continue;
            };
            entries.entry(id).or_default().transcript = Some(file);
        }
    }
    entries.into_values().collect()
}

fn read_database(path: &Path, interval: Interval) -> rusqlite::Result<DatabaseUsage> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_NOFOLLOW
        | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE;
    let mut database = Connection::open_with_flags(path, flags)?;
    database.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
    database.busy_timeout(std::time::Duration::from_millis(20))?;
    let snapshot = database.transaction()?;
    let mut models_by_generator = BTreeMap::new();
    let mut result = DatabaseUsage::default();

    if is_table(&snapshot, "gen_metadata")? {
        let mut statement = snapshot.prepare(
            "SELECT idx, data FROM gen_metadata
             WHERE typeof(data) = 'blob' AND length(data) <= ?1
             ORDER BY idx DESC LIMIT ?2",
        )?;
        let mut rows = statement.query(rusqlite::params![
            MAX_METADATA_BYTES as i64,
            MAX_CONVERSATION_STEPS as i64
        ])?;
        while let Some(row) = rows.next()? {
            let Some(generator) = read_index(row) else {
                continue;
            };
            let Some((model, target)) = row
                .get_ref(1)
                .ok()
                .and_then(|value| value.as_blob().ok())
                .and_then(gen_model)
            else {
                continue;
            };
            if let Some(index) = target {
                result.models.insert(index, model.clone());
            }
            models_by_generator.insert(generator, model);
        }
    }
    if is_table(&snapshot, "steps")? {
        let mut statement = snapshot.prepare(
            "SELECT idx, metadata FROM steps
             WHERE typeof(metadata) = 'blob' AND length(metadata) <= ?1
             ORDER BY idx DESC LIMIT ?2",
        )?;
        let mut rows = statement.query(rusqlite::params![
            MAX_METADATA_BYTES as i64,
            MAX_CONVERSATION_STEPS as i64
        ])?;
        while let Some(row) = rows.next()? {
            let Some(step) = read_index(row) else {
                continue;
            };
            let Some(fields) = row
                .get_ref(1)
                .ok()
                .and_then(|value| value.as_blob().ok())
                .and_then(step_fields)
            else {
                continue;
            };
            if let Some(model) = models_by_generator.get(&fields.generator) {
                result.models.insert(step, model.clone());
            }
            let Some(at) = fields.at.filter(|time| interval.contains(*time)) else {
                continue;
            };
            if fields.tokens.is_reported() {
                result.calls.insert(
                    step,
                    LocalUsage::new(
                        "antigravity",
                        at,
                        result.models.get(&step).cloned(),
                        fields.response,
                        fields.tokens.include_cache(),
                        false,
                    ),
                );
            }
        }
    }
    Ok(result)
}

fn is_table(database: &Connection, name: &str) -> rusqlite::Result<bool> {
    database.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table'
           AND name = ?1 AND upper(sql) NOT LIKE 'CREATE VIRTUAL TABLE%')",
        [name],
        |row| row.get(0),
    )
}

fn read_index(row: &rusqlite::Row<'_>) -> Option<u64> {
    u64::try_from(row.get::<_, i64>(0).ok()?).ok()
}

#[derive(Deserialize)]
struct TranscriptStep {
    step_index: u64,
    source: String,
    created_at: String,
    model: Option<String>,
    response_id: Option<String>,
    #[serde(flatten)]
    tokens: Tokens,
}

fn read_transcript(path: &Path, interval: Interval, remaining: &mut u64, data: &mut DatabaseUsage) {
    read_log_lines(path, remaining, |line| {
        if let Some((index, row)) = transcript_usage(line, interval, &data.models) {
            data.calls
                .entry(index)
                .and_modify(|prior| prior.apply_replay(row.clone()))
                .or_insert(row);
        }
        data.calls.len() < MAX_CONVERSATION_STEPS
    });
}

fn transcript_usage(
    bytes: &[u8],
    interval: Interval,
    database_models: &BTreeMap<u64, String>,
) -> Option<(u64, LocalUsage)> {
    let event: TranscriptStep = serde_json::from_slice(bytes).ok()?;
    if event.source != "MODEL" || !event.tokens.is_reported() {
        return None;
    }
    let at = timestamp(&event.created_at).filter(|at| interval.contains(*at))?;
    let model = database_models
        .get(&event.step_index)
        .cloned()
        .or_else(|| event.model.as_deref().and_then(identity));
    Some((
        event.step_index,
        LocalUsage::new(
            "antigravity",
            at,
            model,
            event.response_id.as_deref().and_then(identity),
            event.tokens.include_cache(),
            false,
        ),
    ))
}

#[derive(Default)]
struct StepFields {
    at: Option<u64>,
    generator: u64,
    tokens: Tokens,
    response: Option<String>,
}

fn step_fields(message: &[u8]) -> Option<StepFields> {
    let mut step = StepFields::default();
    fields(message, |field, value| {
        match (field, value) {
            (1, Wire::Bytes(timestamp)) => step.at = decode_proto_timestamp(timestamp),
            (9, Wire::Bytes(usage)) => {
                fields(usage, |field, value| {
                    match (field, value) {
                        (2, Wire::Number(count)) => step.tokens.input_tokens = token_count(count),
                        (3, Wire::Number(count)) => step.tokens.output_tokens = token_count(count),
                        (4, Wire::Number(count)) => {
                            step.tokens.cache_write_tokens = token_count(count)
                        }
                        (5, Wire::Number(count)) => {
                            step.tokens.cache_read_tokens = token_count(count)
                        }
                        (11, Wire::Bytes(value)) => step.response = protobuf_identity(value),
                        _ => {}
                    }
                    Some(())
                })?;
            }
            (20, Wire::Bytes(position)) => {
                fields(position, |field, value| {
                    if let (3, Wire::Number(index)) = (field, value) {
                        step.generator = index;
                    }
                    Some(())
                })?;
            }
            _ => {}
        }
        Some(())
    })?;
    Some(step)
}

fn token_count(count: u64) -> Option<u64> {
    (count <= MAX_TOKEN_COUNT).then_some(count)
}

fn gen_model(message: &[u8]) -> Option<(String, Option<u64>)> {
    let mut names = [None, None, None];
    let mut step = None;
    fields(message, |field, value| {
        if let (1, Wire::Bytes(generator)) = (field, value) {
            fields(generator, |field, value| {
                match (field, value) {
                    (19, Wire::Bytes(name)) => names[0] = protobuf_identity(name),
                    (21, Wire::Bytes(name)) => names[1] = protobuf_identity(name),
                    (22, Wire::Bytes(name)) => names[2] = protobuf_identity(name),
                    (20, Wire::Bytes(pair)) => step = target_step(pair).or(step),
                    _ => {}
                }
                Some(())
            })?;
        }
        Some(())
    })?;
    Some((names.into_iter().flatten().next()?, step))
}

fn target_step(pair: &[u8]) -> Option<u64> {
    let mut recognized = false;
    let mut prior = None;
    fields(pair, |field, value| {
        match (field, value) {
            (1, Wire::Bytes(key)) => recognized = key == b"last_step_index",
            (2, Wire::Bytes(value)) => {
                prior = std::str::from_utf8(value)
                    .ok()
                    .and_then(|text| text.parse::<u64>().ok());
            }
            _ => {}
        }
        Some(())
    })?;
    if !recognized {
        return None;
    }
    prior?.checked_add(1)
}

fn protobuf_identity(value: &[u8]) -> Option<String> {
    identity(std::str::from_utf8(value).ok()?.trim())
}

fn decode_proto_timestamp(message: &[u8]) -> Option<u64> {
    let mut seconds = None;
    let mut nanos = 0;
    fields(message, |field, value| {
        match (field, value) {
            (1, Wire::Number(value)) => seconds = Some(value),
            (2, Wire::Number(value)) => nanos = value,
            _ => {}
        }
        Some(())
    })?;
    if nanos >= 1_000_000_000 {
        return None;
    }
    seconds?.checked_mul(1_000)?.checked_add(nanos / 1_000_000)
}

enum Wire<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

fn fields<'a>(
    mut buffer: &'a [u8],
    mut visit: impl FnMut(u64, Wire<'a>) -> Option<()>,
) -> Option<()> {
    while !buffer.is_empty() {
        let tag = read_varint(&mut buffer)?;
        let field = tag >> 3;
        if field == 0 || field > (1 << 29) - 1 {
            return None;
        }
        let wire = match tag & 7 {
            0 => Wire::Number(read_varint(&mut buffer)?),
            2 => {
                let size = usize::try_from(read_varint(&mut buffer)?).ok()?;
                let (value, rest) = buffer.split_at_checked(size)?;
                buffer = rest;
                Wire::Bytes(value)
            }
            1 | 5 => {
                let width = if tag & 7 == 1 { 8 } else { 4 };
                buffer = buffer.get(width..)?;
                continue;
            }
            _ => return None,
        };
        visit(field, wire)?;
    }
    Some(())
}

fn read_varint(buffer: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = buffer.split_first()?;
        *buffer = rest;
        if shift == 63 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(value);
        }
    }
    None
}
