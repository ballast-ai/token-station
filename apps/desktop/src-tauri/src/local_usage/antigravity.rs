//! Read Antigravity's conversation metadata and CLI usage records.

use super::*;
use rusqlite::{config::DbConfig, Connection, OpenFlags};
use std::io;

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
    partial: bool,
}

pub(super) fn collect(roots: &UsageRoots, interval: Interval) -> (Vec<LocalUsage>, bool) {
    let mut conversations = Vec::new();
    let mut partial = false;
    for (root, cli) in [
        (&roots.antigravity_cli, true),
        (&roots.antigravity_app, false),
        (&roots.antigravity_insiders, false),
    ] {
        let (found, incomplete) = discover(root, cli, interval);
        conversations.extend(found);
        partial |= incomplete;
    }
    conversations.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.last_change()));
    let mut remaining_log_bytes = MAX_SOURCE_BYTES;
    let mut remaining_db_bytes = MAX_SOURCE_BYTES;
    let mut rows = Vec::new();
    partial |= conversations.len() > MAX_FILES;
    for conversation in conversations.into_iter().take(MAX_FILES) {
        if rows.len() >= MAX_ROWS_PER_SOURCE || remaining_log_bytes + remaining_db_bytes == 0 {
            partial = true;
            break;
        }
        let mut data = DatabaseUsage::default();
        let room = MAX_ROWS_PER_SOURCE - rows.len();
        if let Some(file) = conversation.database {
            if file.size <= remaining_db_bytes {
                remaining_db_bytes -= file.size;
                if let Some(checkpoint) = read_database(&file.path, file.size, interval) {
                    data = checkpoint;
                } else {
                    partial = true;
                }
            } else {
                partial = true;
            }
        }
        if let Some(file) = conversation.transcript {
            partial |= !read_transcript(&file.path, interval, &mut remaining_log_bytes, &mut data);
        }
        partial |= data.partial || data.calls.len() > room;
        rows.extend(data.calls.into_values().take(room));
    }
    (rows, partial)
}

fn discover(root: &Path, cli: bool, interval: Interval) -> (Vec<Conversation>, bool) {
    let Ok(root) = root.canonicalize() else {
        return (Vec::new(), false);
    };
    let mut entries = BTreeMap::<String, Conversation>::new();
    let (database_files, mut partial) =
        discover_files_bounded(&root.join("conversations"), 0, |path, metadata| {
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
        let (transcripts, incomplete) = discover_files_bounded(&brain, 3, |path, metadata| {
            let relative = path.strip_prefix(&brain).ok()?;
            // Only <conversation>/.system_generated/logs/transcript_full.jsonl.
            if relative.components().count() != 4 || !relative.ends_with(TRANSCRIPT_SUFFIX) {
                return None;
            }
            let modified = metadata_modified_ms(metadata);
            (modified >= interval.start_ms).then_some(modified)
        });
        partial |= incomplete;
        for file in transcripts {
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
    (entries.into_values().collect(), partial)
}

fn read_database(path: &Path, size_limit: u64, interval: Interval) -> Option<DatabaseUsage> {
    let source = CleanDatabase::open(path, size_limit).ok()?;
    let result = read_database_metadata(&source, interval).ok()?;
    source.verify().ok()?;
    Some(result)
}

// SQLite may create WAL and SHM sidecars even if the original connection is
// opened read-only. Only open a stable checkpoint with no active sidecars,
// using immutable mode to keep SQLite from touching the native directory.
struct CleanDatabase<'a> {
    path: &'a Path,
    file: fs::File,
    initial: fs::Metadata,
}

impl<'a> CleanDatabase<'a> {
    fn open(path: &'a Path, size_limit: u64) -> io::Result<Self> {
        let initial = fs::symlink_metadata(path)?;
        if !initial.is_file()
            || initial.len() < 100
            || initial.len() > size_limit.min(MAX_SOURCE_BYTES)
        {
            return Err(changed());
        }
        #[cfg(not(windows))]
        let file = open_log_file(path)?;
        #[cfg(windows)]
        let file = {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
            };

            // Reject a live writer. Hold this handle until the query and
            // validation finish so that the source cannot be replaced.
            fs::OpenOptions::new()
                .read(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
                .share_mode(FILE_SHARE_READ)
                .open(path)?
        };
        let mut source = Self {
            path,
            file,
            initial,
        };
        source.verify()?;
        let mut header = [0; 100];
        source.file.read_exact(&mut header)?;
        if !header.starts_with(b"SQLite format 3\0")
            || !matches!(header.get(18..20), Some([1, 1] | [2, 2]))
        {
            return Err(changed());
        }
        Ok(source)
    }

    fn verify(&self) -> io::Result<()> {
        // Detect active and abandoned journals as well as symlinked sidecars.
        for sidecar in ["db-wal", "db-shm", "db-journal"] {
            if !absent(&self.path.with_extension(sidecar))? {
                return Err(changed());
            }
        }
        if !same_snapshot(&self.initial, &self.file.metadata()?)
            || !same_snapshot(&self.initial, &fs::symlink_metadata(self.path)?)
        {
            return Err(changed());
        }
        Ok(())
    }
}

fn same_snapshot(initial: &fs::Metadata, current: &fs::Metadata) -> bool {
    if !current.is_file()
        || initial.len() != current.len()
        || initial
            .modified()
            .ok()
            .is_none_or(|time| current.modified().ok() != Some(time))
    {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        initial.dev() == current.dev()
            && initial.ino() == current.ino()
            && initial.ctime() == current.ctime()
            && initial.ctime_nsec() == current.ctime_nsec()
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        initial.creation_time() == current.creation_time()
            && (initial.file_attributes() | current.file_attributes())
                & FILE_ATTRIBUTE_REPARSE_POINT
                == 0
    }
    #[cfg(not(any(unix, windows)))]
    {
        true
    }
}

fn absent(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

fn changed() -> io::Error {
    io::Error::other("SQLite checkpoint is unavailable or changed during the read.")
}

fn database_uri(path: &Path) -> Option<String> {
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes()
    };
    #[cfg(windows)]
    let native = {
        let text = path.to_str()?;
        let windows = text
            .strip_prefix(r"\\?\")
            .unwrap_or(text)
            .replace('\\', "/");
        if !matches!(windows.as_bytes(), [drive, b':', b'/', ..] if drive.is_ascii_alphabetic()) {
            return None;
        }
        format!("/{windows}")
    };
    #[cfg(windows)]
    let bytes = native.as_bytes();
    #[cfg(not(any(unix, windows)))]
    let bytes = path.to_str()?.as_bytes();

    if !bytes.starts_with(b"/") {
        return None;
    }
    let mut uri = String::from("file:");
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &byte in bytes {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b':' | b'.' | b'-' | b'_' | b'~') {
            uri.push(char::from(byte));
        } else {
            uri.push('%');
            uri.push(char::from(HEX[usize::from(byte >> 4)]));
            uri.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    uri.push_str("?mode=ro&immutable=1");
    Some(uri)
}

fn open_checkpoint(source: &CleanDatabase<'_>) -> rusqlite::Result<Connection> {
    let path = source.path;
    let uri = database_uri(path).ok_or(rusqlite::Error::InvalidPath(path.to_path_buf()))?;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_NOFOLLOW
        | OpenFlags::SQLITE_OPEN_PRIVATE_CACHE
        | OpenFlags::SQLITE_OPEN_URI;
    let database = Connection::open_with_flags(uri, flags)?;
    database.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
    database.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    // Keep SQLite's temporary sorting data out of the filesystem too.
    database.pragma_update(None, "temp_store", "MEMORY")?;
    Ok(database)
}

fn read_database_metadata(
    source: &CleanDatabase<'_>,
    interval: Interval,
) -> rusqlite::Result<DatabaseUsage> {
    let mut database = open_checkpoint(source)?;
    let snapshot = database.transaction()?;
    let mut models_by_generator = BTreeMap::new();
    let mut result = DatabaseUsage::default();

    if is_table(&snapshot, "gen_metadata")? {
        let mut statement = snapshot.prepare(
            "SELECT idx, CASE WHEN length(data) <= ?1 THEN data END FROM gen_metadata
             WHERE typeof(data) = 'blob'
             ORDER BY idx DESC LIMIT ?2",
        )?;
        let mut rows = statement.query(rusqlite::params![
            MAX_METADATA_BYTES as i64,
            MAX_CONVERSATION_STEPS as i64 + 1
        ])?;
        for index in 0..=MAX_CONVERSATION_STEPS {
            let Some(row) = rows.next()? else {
                break;
            };
            if index == MAX_CONVERSATION_STEPS {
                result.partial = true;
                break;
            }
            let Some(metadata) = metadata_blob(row, &mut result.partial) else {
                continue;
            };
            let Some(generator) = read_index(row) else {
                continue;
            };
            let Some((model, target)) = gen_model(metadata) else {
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
            "SELECT idx, CASE WHEN length(metadata) <= ?1 THEN metadata END FROM steps
             WHERE typeof(metadata) = 'blob'
             ORDER BY idx DESC LIMIT ?2",
        )?;
        let mut rows = statement.query(rusqlite::params![
            MAX_METADATA_BYTES as i64,
            MAX_CONVERSATION_STEPS as i64 + 1
        ])?;
        for index in 0..=MAX_CONVERSATION_STEPS {
            let Some(row) = rows.next()? else {
                break;
            };
            if index == MAX_CONVERSATION_STEPS {
                result.partial = true;
                break;
            }
            let Some(metadata) = metadata_blob(row, &mut result.partial) else {
                continue;
            };
            let Some(step) = read_index(row) else {
                continue;
            };
            let Some(fields) = step_fields(metadata) else {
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

fn metadata_blob<'a>(row: &'a rusqlite::Row<'_>, partial: &mut bool) -> Option<&'a [u8]> {
    let data = row.get_ref(1).ok()?;
    // The query emits NULL for oversized blobs without selecting their contents.
    *partial |= matches!(data, rusqlite::types::ValueRef::Null);
    data.as_blob().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let mut entropy = [0u8; 16];
            getrandom::fill(&mut entropy).unwrap();
            let dir = std::env::temp_dir().join(format!(
                "token-station-antigravity-fixture-{:032x}",
                u128::from_le_bytes(entropy)
            ));
            token_station_private_fs::ensure_private_dir(&dir).unwrap();
            Self(dir.canonicalize().unwrap())
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const TEST_PATH: &str = "TOKEN_STATION_ANTIGRAVITY_TEST_PATH";
    const WORKER_ROLE: &str = "TOKEN_STATION_ANTIGRAVITY_WORKER_ROLE";
    const TEST_INTERVAL: Interval = Interval {
        start_ms: 1_000,
        end_ms: 3_000,
    };

    fn clean_checkpoint(path: &Path) {
        let writer = Connection::open(path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL;
             PRAGMA wal_autocheckpoint=0;
             CREATE TABLE steps(idx INTEGER PRIMARY KEY, metadata BLOB);
             INSERT INTO steps VALUES (1, x'0A0208024A021003');
             PRAGMA wal_checkpoint(TRUNCATE);",
            )
            .unwrap();
        drop(writer);
        assert!(!path.with_extension("db-wal").exists());
        assert!(!path.with_extension("db-shm").exists());
    }

    fn write_uncheckpointed(path: &Path) -> Connection {
        let writer = Connection::open(path).unwrap();
        writer
            .execute_batch(
                "PRAGMA wal_autocheckpoint=0;
             INSERT INTO steps VALUES (2, x'0A0208024A021007');",
            )
            .unwrap();
        writer
    }

    #[test]
    fn clean_checkpoint_is_read_without_writing_native_files() {
        let fixture = Fixture::new();
        let path = fixture.0.join("checkpoint #%使用.db");
        clean_checkpoint(&path);
        let before = fs::read(&path).unwrap();
        let size = before.len() as u64;
        let report = read_database(&path, size, TEST_INTERVAL).unwrap();
        assert_eq!(report.calls[&1].input_tokens, Some(3));
        assert!(read_database(&path, size - 1, TEST_INTERVAL).is_none());
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 1);

        let guard = CleanDatabase::open(&path, size).unwrap();
        let journal = path.with_extension("db-journal");
        fs::write(&journal, b"active transaction").unwrap();
        assert!(guard.verify().is_err());
        assert_eq!(fs::read(&journal).unwrap(), b"active transaction");
    }

    #[test]
    fn sqlite_metadata_row_budgets_report_lookahead_without_counting_it() {
        let fixture = Fixture::new();
        let path = fixture.0.join("bounded.db");
        let budget = i64::try_from(MAX_CONVERSATION_STEPS).unwrap();
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "CREATE TABLE steps(idx INTEGER PRIMARY KEY, metadata BLOB);
                 CREATE TABLE gen_metadata(idx INTEGER PRIMARY KEY, data BLOB);",
            )
            .unwrap();
        writer
            .execute(
                "WITH RECURSIVE series(i) AS (
                    SELECT 1 UNION ALL SELECT i+1 FROM series WHERE i < ?1
                 )
                 INSERT INTO steps SELECT i, x'0A0208024A021003' FROM series",
                [budget],
            )
            .unwrap();
        drop(writer);
        let report = read_database(&path, MAX_SOURCE_BYTES, TEST_INTERVAL).unwrap();
        assert_eq!(report.calls.len(), MAX_CONVERSATION_STEPS);
        assert!(!report.partial);

        let writer = Connection::open(&path).unwrap();
        writer
            .execute(
                "INSERT INTO steps VALUES (?1, x'0A0208024A021007')",
                [budget + 1],
            )
            .unwrap();
        drop(writer);
        let report = read_database(&path, MAX_SOURCE_BYTES, TEST_INTERVAL).unwrap();
        assert!(report.partial);
        assert_eq!(report.calls.len(), MAX_CONVERSATION_STEPS);
        assert!(!report.calls.contains_key(&1));
        assert_eq!(
            report.calls[&(u64::try_from(budget).unwrap() + 1)].input_tokens,
            Some(7)
        );

        let writer = Connection::open(&path).unwrap();
        writer
            .execute("DELETE FROM steps WHERE idx = ?1", [budget + 1])
            .unwrap();
        writer
            .execute(
                "WITH RECURSIVE series(i) AS (
                    SELECT 1 UNION ALL SELECT i+1 FROM series WHERE i < ?1
                 )
                 INSERT INTO gen_metadata SELECT i, x'0A049A01016D' FROM series",
                [budget + 1],
            )
            .unwrap();
        drop(writer);
        let report = read_database(&path, MAX_SOURCE_BYTES, TEST_INTERVAL).unwrap();
        assert!(report.partial);
        assert_eq!(report.calls.len(), MAX_CONVERSATION_STEPS);
        assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 1);
    }

    #[test]
    fn sqlite_oversized_metadata_marks_partial_and_keeps_valid_rows() {
        for insert in [
            "INSERT INTO steps VALUES (2, zeroblob(?1))",
            "INSERT INTO gen_metadata VALUES (2, zeroblob(?1))",
        ] {
            let fixture = Fixture::new();
            let path = fixture.0.join("oversized.db");
            let writer = Connection::open(&path).unwrap();
            writer
                .execute_batch(
                    "CREATE TABLE steps(idx INTEGER PRIMARY KEY, metadata BLOB);
                     CREATE TABLE gen_metadata(idx INTEGER PRIMARY KEY, data BLOB);
                     INSERT INTO steps VALUES (1, x'0A0208024A021003');",
                )
                .unwrap();
            writer
                .execute(insert, [MAX_METADATA_BYTES as i64 + 1])
                .unwrap();
            drop(writer);
            let before = fs::read(&path).unwrap();

            let report = read_database(&path, MAX_SOURCE_BYTES, TEST_INTERVAL).unwrap();
            assert!(report.partial);
            assert_eq!(report.calls.len(), 1);
            assert_eq!(report.calls[&1].input_tokens, Some(3));
            assert_eq!(fs::read(&path).unwrap(), before);
            assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 1);
        }
    }

    #[test]
    fn live_same_process_writer_never_returns_a_stale_checkpoint() {
        let fixture = Fixture::new();
        let path = fixture.0.join("source.db");
        clean_checkpoint(&path);
        let _writer = write_uncheckpointed(&path);
        let wal = path.with_extension("db-wal");
        let shm = path.with_extension("db-shm");
        let before = (
            fs::read(&path).unwrap(),
            fs::read(&wal).unwrap(),
            fs::read(&shm).unwrap(),
        );
        let size = (before.0.len() + before.1.len()) as u64;
        assert!(read_database(&path, size, TEST_INTERVAL).is_none());
        assert_eq!(fs::read(&path).unwrap(), before.0);
        assert_eq!(fs::read(&wal).unwrap(), before.1);
        assert_eq!(fs::read(&shm).unwrap(), before.2);
    }

    #[test]
    fn unavailable_checkpoint_keeps_cli_usage_and_marks_history_partial() {
        let fixture = Fixture::new();
        let roots = UsageRoots::for_home(&fixture.0);
        let path = roots.antigravity_cli.join("conversations/session-one.db");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        clean_checkpoint(&path);
        let _writer = write_uncheckpointed(&path);
        let transcript = roots
            .antigravity_cli
            .join("brain/session-one")
            .join(TRANSCRIPT_SUFFIX);
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(&transcript, concat!(
            r#"{"step_index":2,"source":"MODEL","created_at":"1970-01-01T00:00:02Z","input_tokens":7}"#,
            "\n",
        )).unwrap();
        let (rows, partial) = collect(&roots, TEST_INTERVAL);
        assert!(partial);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].input_tokens, Some(7));
        assert_eq!(rows[0].model, None);
    }

    #[test]
    fn external_writer_and_missing_shm_never_publish_the_stale_checkpoint() {
        let fixture = Fixture::new();
        let path = fixture.0.join("source.db");
        clean_checkpoint(&path);
        let worker = Worker::start(&path, "writer", &fixture.0);
        let wal = path.with_extension("db-wal");
        let shm = path.with_extension("db-shm");
        let before = (fs::read(&path).unwrap(), fs::read(&wal).unwrap());
        let size = (before.0.len() + before.1.len()) as u64;
        assert!(read_database(&path, size, TEST_INTERVAL).is_none());
        drop(worker);
        fs::remove_file(&shm).unwrap();
        assert!(read_database(&path, size, TEST_INTERVAL).is_none());
        assert_eq!(fs::read(&path).unwrap(), before.0);
        assert_eq!(fs::read(&wal).unwrap(), before.1);
        assert!(!shm.exists());
    }

    #[test]
    fn abrupt_reader_exit_leaves_no_native_sidecars_or_temporary_copies() {
        let fixture = Fixture::new();
        let path = fixture.0.join("source.db");
        let scratch = fixture.0.join("scratch");
        fs::create_dir(&scratch).unwrap();
        clean_checkpoint(&path);
        let before = fs::read(&path).unwrap();
        let worker = Worker::start(&path, "reader", &scratch);
        assert_eq!(fs::read_dir(&scratch).unwrap().count(), 0);
        drop(worker);
        assert_eq!(fs::read_dir(&scratch).unwrap().count(), 0);
        assert_eq!(fs::read(path).unwrap(), before);
        // The source directory contains the original database and the two
        // fixture entries. No journal, WAL, or SHM was created.
        assert_eq!(fs::read_dir(&fixture.0).unwrap().count(), 3);
    }

    #[test]
    fn isolated_sqlite_worker() {
        let Some(path) = std::env::var_os(TEST_PATH).map(PathBuf::from) else {
            return;
        };
        let role = std::env::var(WORKER_ROLE).unwrap();
        let connection;
        let _source;
        match role.as_str() {
            "writer" => {
                connection = write_uncheckpointed(&path);
            }
            "reader" => {
                let source = CleanDatabase::open(&path, MAX_SOURCE_BYTES).unwrap();
                connection = open_checkpoint(&source).unwrap();
                assert_eq!(
                    connection
                        .query_row("SELECT count(*) FROM steps", [], |row| row.get::<_, i32>(0))
                        .unwrap(),
                    1
                );
                source.verify().unwrap();
                _source = source;
            }
            _ => panic!("Unknown synthetic SQLite worker role."),
        }
        fs::write(path.with_extension("worker-ready"), []).unwrap();
        std::thread::sleep(std::time::Duration::from_secs(15));
        drop(connection);
    }

    struct Worker(std::process::Child);

    impl Worker {
        fn start(path: &Path, role: &str, scratch: &Path) -> Self {
            let test = module_path!().split_once("::").unwrap().1;
            let worker = Self(
                std::process::Command::new(std::env::current_exe().unwrap())
                    .arg("--exact")
                    .arg(format!("{test}::isolated_sqlite_worker"))
                    .env(TEST_PATH, path)
                    .env(WORKER_ROLE, role)
                    .env("TMPDIR", scratch)
                    .env("TMP", scratch)
                    .env("TEMP", scratch)
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .unwrap(),
            );
            let started = std::time::Instant::now();
            while !path.with_extension("worker-ready").is_file() {
                assert!(
                    started.elapsed() < std::time::Duration::from_secs(10),
                    "Synthetic SQLite worker never became ready."
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            worker
        }
    }

    impl Drop for Worker {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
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

fn read_transcript(
    path: &Path,
    interval: Interval,
    remaining: &mut u64,
    data: &mut DatabaseUsage,
) -> bool {
    read_log_lines_bounded(path, remaining, MAX_SCAN_FILE_BYTES, |line| {
        if let Some((index, row)) = transcript_usage(line, interval, &data.models) {
            data.calls
                .entry(index)
                .and_modify(|prior| prior.apply_replay(row.clone()))
                .or_insert(row);
        }
        data.calls.len() < MAX_CONVERSATION_STEPS
    })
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
