use super::{clean_text, codex_windows, now_ms, NativeProbe, Reading};
use crate::agent_integration::{
    platform::{executable_candidates, ScanEnvironment},
    registry::AgentRegistry,
};
use command_group::CommandGroup;
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::{ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    time::{Duration, Instant},
};
use token_station_private_fs::ensure_private_dir;

const DEADLINE: Duration = Duration::from_secs(7);
const MAX_OUTPUT: u64 = 2 << 20;

#[derive(Clone)]
pub(super) struct CodexReading {
    pub account_id: Option<String>,
    pub user_id: Option<String>,
    pub email: Option<String>,
    pub workspace_name: Option<String>,
    pub reading: Reading,
}

struct WorkDir(PathBuf);
impl WorkDir {
    fn new() -> Option<Self> {
        let mut entropy = [0u8; 16];
        getrandom::fill(&mut entropy).ok()?;
        let path = std::env::temp_dir().join(format!(
            "token-station-allowance-{:032x}",
            u128::from_le_bytes(entropy)
        ));
        ensure_private_dir(&path).ok()?;
        Some(Self(path))
    }
}
impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

pub(super) fn read() -> Option<NativeProbe<CodexReading>> {
    let registry = AgentRegistry::builtin().ok()?;
    let descriptor = registry
        .descriptors()
        .iter()
        .find(|item| item.agent_id == "codex")?;
    let environment = ScanEnvironment::from_process(registry.descriptors());
    let binary = executable_candidates(descriptor, &environment)
        .into_iter()
        .filter(|entry| entry.path.is_absolute())
        .find_map(|entry| {
            let path = std::fs::canonicalize(entry.path).ok()?;
            let metadata = std::fs::metadata(&path).ok()?;
            if !metadata.is_file() {
                return None;
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if metadata.permissions().mode() & 0o111 == 0 {
                    return None;
                }
            }
            #[cfg(windows)]
            if path
                .extension()
                .is_none_or(|extension| !extension.eq_ignore_ascii_case("exe"))
            {
                return None;
            }
            Some(path)
        })?;
    let work = WorkDir::new()?;
    let mut command = Command::new(binary);
    // Account reads must never follow a project-specific provider or a custom
    // ChatGPT origin, and the probe does not receive ambient API keys.
    command
        .env_clear()
        .envs(&environment.child_environment)
        .current_dir(&work.0)
        .args([
            "app-server",
            "--listen",
            "stdio://",
            "-c",
            r#"chatgpt_base_url="https://chatgpt.com/backend-api""#,
            "-c",
            "analytics.enabled=false",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(codex_home) = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        command.env("CODEX_HOME", codex_home);
    }
    run(command)
}

fn run(mut command: Command) -> Option<NativeProbe<CodexReading>> {
    let deadline = Instant::now() + DEADLINE;
    #[cfg(windows)]
    let mut child = command.group().creation_flags(0x0800_0000).spawn().ok()?;
    #[cfg(not(windows))]
    let mut child = command.group_spawn().ok()?;
    let reading = (|| {
        let mut input = child.inner().stdin.take()?;
        let output = child.inner().stdout.take()?;
        let (send, receiver) = mpsc::sync_channel(16);
        std::thread::spawn(move || {
            let mut reader = BufReader::new(output).take(MAX_OUTPUT);
            for line in reader.by_ref().split(b'\n').take(256) {
                let Ok(line) = line else { break };
                if let Ok(message) = serde_json::from_slice::<Value>(&line) {
                    if send.send(message).is_err() {
                        break;
                    }
                }
            }
        });
        let result = exchange(&mut input, &receiver, deadline);
        drop(receiver);
        result
    })();
    let _ = child.kill();
    let _ = child.wait();
    reading
}

fn send(input: &mut ChildStdin, request: &Value) -> Option<()> {
    let mut frame = serde_json::to_vec(request).ok()?;
    frame.push(b'\n');
    input.write_all(&frame).ok()?;
    input.flush().ok()
}

fn result(receiver: &Receiver<Value>, id: u64, deadline: Instant) -> Option<Value> {
    while let Ok(message) =
        receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()))
    {
        if message["id"].as_u64() == Some(id) {
            return message.get("result").cloned();
        }
        if Instant::now() >= deadline {
            break;
        }
    }
    None
}

fn exchange(
    input: &mut ChildStdin,
    output: &Receiver<Value>,
    deadline: Instant,
) -> Option<NativeProbe<CodexReading>> {
    send(
        input,
        &json!({
            "method": "initialize", "id": 1,
            "params": {
                "clientInfo":{"name":"token_station","version":env!("CARGO_PKG_VERSION")},
                "capabilities":{"experimentalApi":true}
            }
        }),
    )?;
    result(output, 1, deadline)?;
    send(input, &json!({"method":"initialized"}))?;
    send(
        input,
        &json!({"method":"account/read","id":2,"params":{"refreshToken":false}}),
    )?;
    let account = result(output, 2, deadline)?;
    match account.get("account")? {
        Value::Null => return Some(NativeProbe::SignedOut),
        account => match account["type"].as_str()? {
            "chatgpt" => {}
            "apiKey" | "amazonBedrock" | "gcp" => return Some(NativeProbe::SignedOut),
            _ => return None,
        },
    }
    let usage = send(input, &json!({"method":"account/rateLimits/read","id":3}))
        .and_then(|()| result(output, 3, deadline))
        .unwrap_or_default();
    let account_id = stable_account_id(&account, &usage).map(str::to_owned);
    let windows = if account_id.is_some() {
        codex_windows(&usage)
    } else {
        vec![]
    };
    Some(NativeProbe::Ready(CodexReading {
        account_id,
        user_id: clean_text(&account["userId"]).map(str::to_owned),
        email: clean_text(&account["account"]["email"]).map(str::to_owned),
        workspace_name: clean_text(&account["account"]["workspaceName"]).map(str::to_owned),
        reading: Reading {
            observed_at_ms: now_ms(),
            windows,
            stale: false,
        },
    }))
}

fn stable_account_id<'a>(account: &'a Value, usage: &'a Value) -> Option<&'a str> {
    // workspaceRouting is the active account identity in the app-server protocol.
    // Older clients omit it and may supply a legacy alias or an ID on the usage
    // response. A malformed descriptor or conflicting IDs cannot identify a workspace.
    let workspace_id = match account.get("workspaceRouting") {
        None | Some(Value::Null) => &Value::Null,
        Some(descriptor) => descriptor
            .get("chatgptAccountId")
            .filter(|id| !id.is_null())?,
    };
    let ids = [
        workspace_id,
        &account["accountId"],
        &account["account"]["accountId"],
        &usage["accountId"],
    ];
    let mut known = None;
    for value in ids.into_iter().filter(|value| !value.is_null()) {
        let id = clean_text(value).filter(|id| !id.chars().any(char::is_whitespace))?;
        match known {
            Some(previous) if previous != id => return None,
            None => known = Some(id),
            _ => {}
        }
    }
    known
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn app_server_uses_stable_account_identity_and_rejects_an_ambiguous_reading() {
        const FIXTURE: &str = r#"
read -r line
printf '%s\n' '{"id":1,"result":{}}'
read -r line
read -r line
printf '%s\n' "$1"
read -r line
printf '%s\n' "$2"
"#;
        let fixture = |account, usage| {
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", FIXTURE, "fixture", account, usage])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped());
            let Some(NativeProbe::Ready(reading)) = run(command) else {
                panic!("Expected a signed-in Codex account");
            };
            reading
        };
        let identified = r#"{"id":2,"result":{"requiresOpenaiAuth":true,"userId":"same-user","account":{"type":"chatgpt","email":"fixture@example.invalid","planType":"business","workspaceName":"Team"},"workspaceRouting":{"accountRoutingOverride":"NO_CONSTRAINT","backendOrigin":"https://chatgpt.com","chatgptAccountId":"workspace-a"}}}"#;
        let legacy = r#"{"id":2,"result":{"requiresOpenaiAuth":true,"userId":"same-user","account":{"type":"chatgpt","email":"fixture@example.invalid","planType":"business","workspaceName":"Team"},"workspaceRouting":null}}"#;
        let legacy_top =
            r#"{"id":2,"result":{"accountId":"workspace-a","account":{"type":"chatgpt"}}}"#;
        let legacy_nested =
            r#"{"id":2,"result":{"account":{"type":"chatgpt","accountId":"workspace-a"}}}"#;
        let invalid_routing = r#"{"id":2,"result":{"accountId":"workspace-b","account":{"type":"chatgpt"},"workspaceRouting":{}}}"#;
        let ambiguous_alias = r#"{"id":2,"result":{"accountId":"workspace-b","account":{"type":"chatgpt"},"workspaceRouting":{"accountRoutingOverride":"NO_CONSTRAINT","backendOrigin":"https://chatgpt.com","chatgptAccountId":"workspace-a"}}}"#;
        let without_id = r#"{"id":3,"result":{"rateLimits":{"primary":{"usedPercent":25}}}}"#;
        let fallback = r#"{"id":3,"result":{"accountId":"workspace-b","rateLimits":{"primary":{"usedPercent":25}}}}"#;
        let failure = r#"{"id":3,"error":{"message":"Temporary usage failure"}}"#;

        for account in [identified, legacy_top, legacy_nested] {
            let reading = fixture(account, without_id);
            assert_eq!(reading.account_id.as_deref(), Some("workspace-a"));
            assert_eq!(reading.reading.windows.len(), 1);
        }

        let reading = fixture(identified, failure);
        assert_eq!(reading.account_id.as_deref(), Some("workspace-a"));
        assert!(reading.reading.windows.is_empty());

        let reading = fixture(legacy, fallback);
        assert_eq!(reading.account_id.as_deref(), Some("workspace-b"));
        assert_eq!(reading.reading.windows.len(), 1);

        for reading in [
            fixture(legacy, without_id),
            fixture(identified, fallback),
            fixture(invalid_routing, fallback),
            fixture(ambiguous_alias, fallback),
        ] {
            assert!(reading.account_id.is_none());
            assert!(reading.reading.windows.is_empty());
        }

        let mut cached = Some(fixture(identified, without_id));
        let update = |cached: &mut Option<CodexReading>, reading| {
            super::super::update_native(
                cached,
                NativeProbe::Ready(reading),
                |native| &mut native.reading,
                super::super::same_codex_account,
            );
        };
        update(&mut cached, fixture(identified, failure));
        let current = cached.as_ref().unwrap();
        assert_eq!(current.account_id.as_deref(), Some("workspace-a"));
        assert!(current.reading.stale);
        assert_eq!(current.reading.windows.len(), 1);

        update(&mut cached, fixture(identified, fallback));
        let current = cached.as_ref().unwrap();
        assert!(current.account_id.is_none());
        assert!(current.reading.windows.is_empty());
    }

    #[test]
    fn app_server_distinguishes_signed_out_from_a_failed_account_read() {
        const FIXTURE: &str = r#"
read -r line
printf '%s\n' '{"id":1,"result":{}}'
read -r line
read -r line
printf '%s\n' "$1"
"#;
        let run_fixture = |response| {
            let mut command = Command::new("/bin/sh");
            command
                .args(["-c", FIXTURE, "fixture", response])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped());
            run(command)
        };
        for response in [
            r#"{"id":2,"result":{"account":null}}"#,
            r#"{"id":2,"result":{"account":{"type":"apiKey"}}}"#,
        ] {
            assert!(matches!(
                run_fixture(response),
                Some(NativeProbe::SignedOut)
            ));
        }
        for response in [
            r#"{"id":2,"error":{"message":"Account state unavailable"}}"#,
            r#"{"id":2,"result":{}}"#,
        ] {
            assert!(run_fixture(response).is_none());
        }
    }

    #[test]
    fn app_server_reads_account_and_quota_without_starting_a_thread() {
        const FIXTURE: &str = r#"
read -r line
case "$line" in *'"method":"initialize"'*) ;; *) exit 1;; esac
case "$line" in *'"experimentalApi":true'*) ;; *) exit 1;; esac
printf '%s\n' '{"id":1,"result":{}}'
read -r line
case "$line" in *'"method":"initialized"'*) ;; *) exit 1;; esac
read -r line
case "$line" in *'"method":"account/read"'*) ;; *) exit 1;; esac
printf '%s\n' '{"id":2,"result":{"account":{"type":"chatgpt","email":"test@example.invalid"}}}'
read -r line
case "$line" in *'"method":"account/rateLimits/read"'*) ;; *) exit 1;; esac
printf '%s\n' '{"method":"account/updated","params":{}}'
printf '%s\n' '{"id":3,"result":{"accountId":"workspace-test","rateLimits":{"primary":{"usedPercent":25,"windowDurationMins":300}}}}'
"#;
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", FIXTURE])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let Some(NativeProbe::Ready(report)) = run(command) else {
            panic!("Expected a Codex account and allowance");
        };
        assert_eq!(report.account_id.as_deref(), Some("workspace-test"));
        assert_eq!(report.reading.windows[0].remaining_percent, 75.0);
        assert_eq!(report.reading.windows[0].label, "5 h");
    }
}
