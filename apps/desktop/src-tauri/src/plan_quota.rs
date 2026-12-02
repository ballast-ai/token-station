//! Account allowance for the desktop Usage page.
use crate::views::{AppRuntime, ServeView};
use crate::{AppStateManaged, PathBuf, State};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    sync::{LazyLock, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use token_station_cli::{local_subscriptions, quota_fetch, quota_tracker::AUTHORITATIVE_TTL_MS};
use token_station_private_fs::{ensure_private_dir, verify_private_file, write_atomic_private};

mod codex;
#[cfg(test)]
mod tests;

const GROK_USAGE_URL: &str = "https://grok.com/dashboard/usage";
const PLAN_SETTINGS_DIR: &str = "plan-quota";
const GROK_LINK_FILE: &str = "grok-linked";
const READ_INTERVAL_MS: u64 = 60_000;
const MIN_REFRESH_MS: u64 = 10_000;
const MINUTE_MS: u64 = 60_000;
const HOUR_MS: u64 = 60 * MINUTE_MS;
const DAY_MS: u64 = 24 * HOUR_MS;
const MAX_DISPLAY_TIMESTAMP_MS: u64 = 8_640_000_000_000_000;

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PlanWindow {
    label: String,
    remaining_percent: f64,
    reset_at_ms: Option<u64>,
}

#[derive(Debug, Serialize)]
pub(crate) struct PlanAccount {
    id: String,
    label: String,
    provider: &'static str,
    status: &'static str,
    checked_at_ms: Option<u64>,
    windows: Vec<PlanWindow>,
    usage_url: Option<&'static str>,
}

#[derive(Debug, Serialize)]
pub(crate) struct PlanQuotaReport {
    accounts: Vec<PlanAccount>,
    grok_plan_linked: bool,
}

#[derive(Debug, Clone)]
struct Reading {
    observed_at_ms: u64,
    windows: Vec<PlanWindow>,
    stale: bool,
}

enum NativeProbe<T> {
    Ready(T),
    SignedOut,
    Unavailable,
}

type GatewayTarget = (String, Option<String>);
type ClaudeReading = (local_subscriptions::AccountView, Reading);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Plan {
    id: String,
    label: String,
    provider: &'static str,
    upstreams: Vec<String>,
    account_ref: Option<String>,
    codex_account_id: Option<String>,
    project: Option<String>,
    requires_reading: bool,
    usage_url: Option<&'static str>,
}

#[derive(Default)]
struct ReadCache {
    data_dir: PathBuf,
    revision: u64,
    last_attempt_ms: Option<u64>,
    codex: Option<codex::CodexReading>,
    claude: Option<ClaudeReading>,
    google: BTreeMap<String, Reading>,
    previous: BTreeMap<String, Reading>,
}

static READ_CACHE: LazyLock<Mutex<ReadCache>> = LazyLock::new(|| Mutex::new(ReadCache::default()));

#[tauri::command]
pub(crate) async fn get_plan_quotas(
    state: State<'_, AppStateManaged>,
    refresh: bool,
) -> Result<PlanQuotaReport, String> {
    let (data_dir, revision, plans, gateway) = {
        let inner = state.0.lock().map_err(|_| "Plan quotas are unavailable.")?;
        let serve = inner.serve_view();
        let revision = inner.config_state.draft_revision();
        let gateway = gateway_target(serve, revision);
        (
            inner.data_dir(),
            revision,
            configured_plans(&inner.draft["upstreams"]),
            gateway,
        )
    };
    tauri::async_runtime::spawn_blocking(move || {
        collect(data_dir, revision, plans, gateway, refresh)
    })
    .await
    .map_err(|_| "Plan quotas are unavailable.".to_owned())?
}

fn gateway_target(serve: ServeView, revision: u64) -> Option<GatewayTarget> {
    // A running gateway can still hold an older definition of this upstream.
    (serve.app_runtime == AppRuntime::Running
        && serve.listener_reachable
        && serve.running_revision == Some(revision))
    .then_some((serve.listen, serve.virtual_key))
}

#[tauri::command]
pub(crate) fn set_grok_plan_linked(
    state: State<'_, AppStateManaged>,
    linked: bool,
) -> Result<(), String> {
    let inner = state
        .0
        .lock()
        .map_err(|_| "Plan settings are unavailable.")?;
    inner.ensure_editable()?;
    let settings_dir = inner.data_dir().join(PLAN_SETTINGS_DIR);
    if linked {
        ensure_private_dir(&settings_dir).map_err(|_| "Cannot access plan settings.")?;
        write_atomic_private(&settings_dir.join(GROK_LINK_FILE), b"1\n")
            .map_err(|_| "Cannot save plan settings.".into())
    } else {
        match fs::remove_file(settings_dir.join(GROK_LINK_FILE)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err("Cannot save plan settings.".into()),
        }
    }
}

fn grok_plan_linked(data_dir: &Path) -> bool {
    let path = data_dir.join(PLAN_SETTINGS_DIR).join(GROK_LINK_FILE);
    verify_private_file(&path).is_ok()
        && fs::metadata(&path).is_ok_and(|metadata| metadata.len() == 2)
        && fs::read(path).is_ok_and(|bytes| bytes == b"1\n")
}

fn grok_plan() -> Plan {
    Plan {
        id: "grok:local".into(),
        label: "Grok Build".into(),
        provider: "grok-build",
        upstreams: vec![],
        account_ref: None,
        codex_account_id: None,
        project: None,
        requires_reading: false,
        usage_url: Some(GROK_USAGE_URL),
    }
}

fn configured_plans(upstreams: &Value) -> Vec<Plan> {
    let Some(upstreams) = upstreams.as_object() else {
        return vec![];
    };
    let mut result = BTreeMap::<String, Plan>::new();
    for (name, upstream) in upstreams {
        let auth = &upstream["auth"];
        let provider = upstream["provider"].as_str().unwrap_or_default();
        let local_ref = auth["local_subscription"]["id"].as_str();
        let managed = match provider {
            "codex-plan" => auth["codex_account"].as_str().map(|id| ("codex", id)),
            "chatgpt-plan" => auth["chatgpt_account"].as_str().map(|id| ("chatgpt", id)),
            "claude-plan" => local_ref.map(|id| ("claude-code", id)),
            "copilot-plan" => local_ref.map(|id| ("copilot", id)),
            "gemini-cli-plan" => local_ref.map(|id| ("gemini-cli", id)),
            "antigravity-plan" => local_ref.map(|id| ("antigravity", id)),
            _ => None,
        };
        let plan = if let Some((provider, reference)) = managed {
            Plan {
                id: format!("{provider}:{reference}"),
                label: service_label(provider).into(),
                provider,
                upstreams: vec![name.clone()],
                account_ref: Some(reference.into()),
                codex_account_id: upstream["codex_identity"]["account_id"]
                    .as_str()
                    .map(str::to_owned),
                project: upstream["subscription_identity"]["google_project"]
                    .as_str()
                    .map(str::to_owned),
                requires_reading: false,
                usage_url: usage_url(provider),
            }
        } else if let Some(plan) = gateway_plan(name, upstream) {
            plan
        } else {
            continue;
        };
        if let Some(other) = result.get_mut(&plan.id) {
            other.upstreams.push(name.clone());
            if other.codex_account_id.is_none() {
                other.codex_account_id = plan.codex_account_id;
            }
            if other.project.is_none() {
                other.project = plan.project;
            }
        } else {
            result.insert(plan.id.clone(), plan);
        }
    }
    result.into_values().collect()
}

fn gateway_plan(name: &str, upstream: &Value) -> Option<Plan> {
    let declared = upstream["quota_plan"]["windows"]
        .as_array()
        .is_some_and(|windows| !windows.is_empty());
    let models = upstream["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|model| model["model"].as_str());
    let provider = upstream["auth"]
        .is_object()
        .then_some(())
        .and_then(|()| quota_fetch::quota_endpoint(upstream["base_url"].as_str()?))
        .filter(|endpoint| endpoint.accepts_models(models))
        .and_then(|endpoint| endpoint.subscription_provider());
    let provider = provider.or(declared.then_some("configured"))?;
    Some(Plan {
        id: format!("upstream:{name}"),
        label: name.into(),
        provider,
        upstreams: vec![name.into()],
        account_ref: None,
        codex_account_id: None,
        project: None,
        // MiniMax's regular API and subscription share the same base URL.
        requires_reading: provider == "minimax" && !declared,
        usage_url: usage_url(provider),
    })
}

fn service_label(provider: &str) -> &'static str {
    match provider {
        "codex" => "Codex",
        "chatgpt" => "ChatGPT",
        "claude-code" => "Claude Code",
        "copilot" => "GitHub Copilot",
        "gemini-cli" => "Gemini CLI",
        "antigravity" => "Antigravity",
        _ => "Plan",
    }
}

fn usage_url(provider: &str) -> Option<&'static str> {
    match provider {
        "codex" => Some("https://chatgpt.com/codex/settings/usage"),
        "chatgpt" => Some("https://chatgpt.com/settings/usage"),
        "claude-code" => Some("https://claude.ai/settings/usage"),
        "copilot" => Some("https://github.com/settings/billing"),
        _ => None,
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| duration.as_millis().try_into().ok())
        .unwrap_or_default()
}

fn duration_label(period_ms: u64) -> Option<String> {
    for (unit, period) in [
        ("d", DAY_MS),
        ("h", HOUR_MS),
        ("min", MINUTE_MS),
        ("s", 1000),
    ] {
        if period_ms > 0 && period_ms.is_multiple_of(period) {
            return Some(format!("{} {unit}", period_ms / period));
        }
    }
    None
}

fn gateway_snapshot(gateway: &GatewayTarget) -> Option<Value> {
    let (listen, key) = gateway;
    let listen = listen
        .parse::<std::net::SocketAddr>()
        .ok()
        .filter(|addr| addr.ip().is_loopback())?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(3)))
        .max_redirects(0)
        .proxy(None)
        .build()
        .into();
    let request = agent.get(format!("http://{listen}/admin/quota"));
    let request = if let Some(key) = key {
        request.header("authorization", &format!("Bearer {key}"))
    } else {
        request
    };
    let body = request
        .call()
        .ok()?
        .into_body()
        .into_with_config()
        .limit(2 << 20)
        .read_to_string()
        .ok()?;
    serde_json::from_str(&body).ok()
}

fn gateway_reading(snapshot: &Value, upstream: &str) -> Option<Reading> {
    let snapshot_at = snapshot["now_ms"].as_u64()?;
    let report = snapshot["accounts"]
        .as_array()?
        .iter()
        .find(|account| account["upstream"] == upstream)?;
    let stale = match report["source"].as_str()? {
        "authoritative" => false,
        "stale" => true,
        _ => return None,
    };
    let observed_at_ms = report["provider_observed_at_ms"].as_u64()?;
    let windows: Vec<_> = report["windows"]
        .as_array()?
        .iter()
        .filter_map(|window| {
            // A duration-less report can be an API balance or a generic rate limit.
            let label = duration_label(window["len_ms"].as_u64()?)?;
            let remaining = window["remaining_permille"]
                .as_u64()
                .and_then(|value| u16::try_from(value).ok())
                .filter(|value| *value <= 1000)?;
            let reset_at_ms = window["ms_until_reset"]
                .as_u64()
                .filter(|delta| *delta > 0 && *delta != u64::MAX)
                .and_then(|delta| snapshot_at.checked_add(delta))
                .filter(valid_display_timestamp);
            Some(PlanWindow {
                label,
                remaining_percent: f64::from(remaining) / 10.0,
                reset_at_ms,
            })
        })
        .collect();
    (!windows.is_empty()).then_some(Reading {
        observed_at_ms,
        windows,
        stale,
    })
}

fn from_native_windows(windows: Vec<local_subscriptions::UsageWindow>) -> Reading {
    Reading {
        observed_at_ms: windows
            .iter()
            .map(|window| window.observed_at_ms)
            .max()
            .unwrap_or(0),
        windows: windows
            .into_iter()
            .map(|window| PlanWindow {
                label: window.label,
                remaining_percent: window.remaining_percent,
                reset_at_ms: window.reset_at_ms.filter(valid_display_timestamp),
            })
            .collect(),
        stale: false,
    }
}

fn google_readings(data_dir: &Path, plans: &[Plan]) -> BTreeMap<String, Reading> {
    plans
        .iter()
        .filter_map(|plan| {
            let kind = match plan.provider {
                "gemini-cli" => local_subscriptions::Kind::GeminiCli,
                "antigravity" => local_subscriptions::Kind::Antigravity,
                _ => return None,
            };
            let manager = local_subscriptions::google::AccountManager::new(data_dir, kind);
            let windows = manager
                .usage_windows(plan.account_ref.as_deref()?, plan.project.as_deref()?)
                .ok()?;
            (!windows.is_empty()).then(|| (plan.id.clone(), from_native_windows(windows)))
        })
        .collect()
}

fn native_codex_matches(plan: &Plan, native: &codex::CodexReading) -> bool {
    plan.provider == "codex"
        && native
            .account_id
            .as_ref()
            .is_some_and(|id| plan.codex_account_id.as_ref() == Some(id))
}

fn read_native_claude(data_dir: &Path) -> NativeProbe<ClaudeReading> {
    match local_subscriptions::claude::AccountManager::new(data_dir).native_usage() {
        Ok((account, windows)) => NativeProbe::Ready((account, from_native_windows(windows))),
        Err(state) if matches!(state.as_str(), "signed_out" | "api_key_only") => {
            NativeProbe::SignedOut
        }
        Err(_) => NativeProbe::Unavailable,
    }
}

fn same_codex_account(left: &codex::CodexReading, right: &codex::CodexReading) -> bool {
    left.account_id
        .as_ref()
        .is_some_and(|id| right.account_id.as_ref() == Some(id))
}

fn update_native<T>(
    cached: &mut Option<T>,
    probe: NativeProbe<T>,
    reading: impl Fn(&mut T) -> &mut Reading,
    same_account: impl Fn(&T, &T) -> bool,
) {
    match probe {
        NativeProbe::Unavailable => {
            if let Some(previous) = cached.as_mut() {
                reading(previous).stale = true;
            }
        }
        NativeProbe::SignedOut => *cached = None,
        NativeProbe::Ready(mut current) => {
            if reading(&mut current).windows.is_empty() {
                if let Some(previous) = cached.as_mut().filter(|old| same_account(old, &current)) {
                    let mut stale = reading(previous).clone();
                    stale.stale = true;
                    *reading(&mut current) = stale;
                }
            }
            *cached = Some(current);
        }
    }
}

fn native_plan(provider: &'static str, reference: Option<&str>, email: Option<&str>) -> Plan {
    let id = reference.map_or_else(
        || format!("{provider}:local"),
        |reference| format!("{provider}:{reference}"),
    );
    let title = service_label(provider);
    Plan {
        id,
        label: email.map_or_else(|| title.into(), |email| format!("{title} · {email}")),
        provider,
        upstreams: vec![],
        account_ref: reference.map(str::to_owned),
        codex_account_id: None,
        project: None,
        requires_reading: false,
        usage_url: usage_url(provider),
    }
}

fn native_codex_plan(native: &codex::CodexReading) -> Plan {
    let opaque = if let Some(account_id) = native.account_id.as_ref() {
        Some(format!("local-{:x}", Sha256::digest(account_id.as_bytes())))
    } else {
        native
            .user_id
            .as_ref()
            .or(native.email.as_ref())
            .map(|principal| {
                let mut key = Sha256::new();
                key.update(b"workspace\0");
                key.update(principal.as_bytes());
                key.update([0]);
                key.update(native.workspace_name.as_deref().unwrap_or("").as_bytes());
                format!("local-{:x}", key.finalize())
            })
    };
    let mut plan = native_plan("codex", opaque.as_deref(), native.email.as_deref());
    plan.codex_account_id.clone_from(&native.account_id);
    if let Some(workspace) = native.workspace_name.as_deref() {
        plan.label = format!("{} · {workspace}", plan.label);
    }
    plan
}

fn add_native_plans(plans: &mut Vec<Plan>, cache: &ReadCache) {
    if let Some(native) = &cache.codex {
        let title = native
            .email
            .as_ref()
            .map(|email| format!("Codex · {email}"));
        if let Some(plan) = plans
            .iter_mut()
            .find(|plan| native_codex_matches(plan, native))
        {
            if let Some(title) = title {
                plan.label = title;
            }
        } else if native.account_id.is_some()
            || (native.user_id.is_some() && native.workspace_name.is_some())
            || !plans.iter().any(|plan| plan.provider == "codex")
        {
            plans.push(native_codex_plan(native));
        }
    }
    if let Some((native, _reading)) = &cache.claude {
        let local = native_plan("claude-code", Some(&native.id), native.email.as_deref());
        if let Some(plan) = plans.iter_mut().find(|plan| plan.id == local.id) {
            plan.label = local.label;
        } else {
            plans.push(local);
        }
    }
}

fn prefer_native_reading(plan: &Plan, cache: &ReadCache) -> Option<Reading> {
    match plan.provider {
        "codex" => {
            let native = cache.codex.as_ref()?;
            native.account_id.as_ref()?;
            let matches = native_codex_matches(plan, native)
                || (plan.upstreams.is_empty() && plan.id == native_codex_plan(native).id);
            matches.then(|| native.reading.clone())
        }
        "claude-code" => {
            let (native, reading) = cache.claude.as_ref()?;
            (plan.account_ref.as_deref() == Some(&native.id)).then(|| reading.clone())
        }
        "gemini-cli" | "antigravity" => cache.google.get(&plan.id).cloned(),
        _ => None,
    }
    .filter(|reading| !reading.windows.is_empty())
}

fn collect(
    data_dir: PathBuf,
    revision: u64,
    mut plans: Vec<Plan>,
    gateway: Option<GatewayTarget>,
    refresh: bool,
) -> Result<PlanQuotaReport, String> {
    let mut cache = READ_CACHE
        .lock()
        .map_err(|_| "Plan quotas are unavailable.")?;
    if cache.data_dir != data_dir || cache.revision != revision {
        *cache = ReadCache {
            data_dir: data_dir.clone(),
            revision,
            ..ReadCache::default()
        };
    }
    let started_at_ms = now_ms();
    let interval = if refresh {
        MIN_REFRESH_MS
    } else {
        READ_INTERVAL_MS
    };
    let due = cache
        .last_attempt_ms
        .is_none_or(|at| started_at_ms.saturating_sub(at) >= interval);
    let snapshot = std::thread::scope(|scope| {
        let gateway = scope.spawn(|| gateway.as_ref().and_then(gateway_snapshot));
        if due {
            let codex = scope.spawn(|| codex::read().unwrap_or(NativeProbe::Unavailable));
            let claude = scope.spawn(|| read_native_claude(&data_dir));
            let google = scope.spawn(|| google_readings(&data_dir, &plans));
            update_native(
                &mut cache.codex,
                codex.join().unwrap_or(NativeProbe::Unavailable),
                |native| &mut native.reading,
                same_codex_account,
            );
            update_native(
                &mut cache.claude,
                claude.join().unwrap_or(NativeProbe::Unavailable),
                |native| &mut native.1,
                |left, right| left.0.id == right.0.id,
            );
            cache.google = google.join().unwrap_or_default();
            cache.last_attempt_ms = Some(started_at_ms);
        }
        gateway.join().ok().flatten()
    });
    add_native_plans(&mut plans, &cache);
    let grok_plan_linked = grok_plan_linked(&data_dir);
    if grok_plan_linked {
        plans.push(grok_plan());
    }
    let observed_now_ms = now_ms();
    let mut accounts = Vec::new();
    for plan in &plans {
        let native = prefer_native_reading(plan, &cache);
        let gateway = snapshot.as_ref().and_then(|snapshot| {
            plan.upstreams
                .iter()
                .filter_map(|upstream| gateway_reading(snapshot, upstream))
                .max_by_key(|reading| reading.observed_at_ms)
        });
        let mut fresh = native
            .into_iter()
            .chain(gateway.iter().cloned())
            .max_by_key(|reading| reading.observed_at_ms);
        let previous = if plan.upstreams.is_empty() {
            None
        } else {
            cache.previous.get(&plan.id).cloned()
        };
        if let Some(reading) = &mut fresh {
            reading.stale |=
                observed_now_ms.saturating_sub(reading.observed_at_ms) >= AUTHORITATIVE_TTL_MS;
        }
        // Codex and Claude already retain native readings inside their identity
        // cache. Keep this fallback for independent gateway and Google reads.
        let fallback = if plan.upstreams.is_empty() {
            None
        } else if matches!(plan.provider, "codex" | "claude-code") {
            gateway
        } else {
            fresh.clone()
        };
        if let Some(reading) = fallback {
            if previous
                .as_ref()
                .is_none_or(|last| last.observed_at_ms <= reading.observed_at_ms)
            {
                cache.previous.insert(plan.id.clone(), reading);
            }
        }
        let previous = previous.map(|mut reading| {
            reading.stale = true;
            reading
        });
        if let Some(account) = make_account(plan, fresh, previous) {
            accounts.push(account);
        }
    }
    cache.previous.retain(|id, _| {
        plans
            .iter()
            .any(|plan| &plan.id == id && !plan.upstreams.is_empty())
    });
    let mut label_counts = BTreeMap::<_, usize>::new();
    for account in &accounts {
        *label_counts.entry(account.label.clone()).or_default() += 1;
    }
    for account in &mut accounts {
        if label_counts[&account.label] > 1 {
            let upstream = plans
                .iter()
                .find(|plan| plan.id == account.id)
                .and_then(|plan| plan.upstreams.first())
                .filter(|name| name.len() <= 48);
            let suffix_at = account
                .id
                .char_indices()
                .rev()
                .nth(5)
                .map_or(0, |(index, _)| index);
            let detail = upstream.map_or(&account.id[suffix_at..], String::as_str);
            account.label = format!("{} · {detail}", account.label);
        }
    }
    accounts.sort_by_key(|account| account.label.to_lowercase());
    Ok(PlanQuotaReport {
        accounts,
        grok_plan_linked,
    })
}

fn make_account(
    plan: &Plan,
    fresh: Option<Reading>,
    previous: Option<Reading>,
) -> Option<PlanAccount> {
    let fresh = fresh.filter(|reading| !reading.windows.is_empty());
    let previous = previous.filter(|reading| !reading.windows.is_empty());
    let reading = if plan.provider == "antigravity" {
        fresh.filter(|reading| !reading.stale)
    } else {
        previous
            .into_iter()
            .chain(fresh)
            .max_by_key(|reading| reading.observed_at_ms)
    };
    if reading.is_none() && (plan.provider == "antigravity" || plan.requires_reading) {
        return None;
    }
    let status = match &reading {
        Some(reading) if reading.stale => "stale",
        Some(_) => "available",
        None => "unavailable",
    };
    Some(PlanAccount {
        id: plan.id.clone(),
        label: plan.label.clone(),
        provider: plan.provider,
        status,
        checked_at_ms: reading.as_ref().map(|reading| reading.observed_at_ms),
        windows: reading.map_or_else(Vec::new, |reading| reading.windows),
        usage_url: plan.usage_url,
    })
}

fn codex_windows(result: &Value) -> Vec<PlanWindow> {
    let buckets = result["rateLimitsByLimitId"].as_object();
    let mut windows = Vec::new();
    if let Some(buckets) = buckets.filter(|map| !map.is_empty()) {
        if let Some(primary) = buckets.get("codex") {
            windows.extend(codex_bucket(primary, None));
        }
        for (id, bucket) in buckets {
            if id != "codex" {
                windows.extend(codex_bucket(
                    bucket,
                    clean_text(&bucket["limitName"]).or(Some(id)),
                ));
            }
        }
    } else {
        windows.extend(codex_bucket(&result["rateLimits"], None));
    }
    windows
}

fn clean_text(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| {
        !text.trim().is_empty() && text.len() <= 320 && !text.chars().any(char::is_control)
    })
}

fn valid_display_timestamp(value: &u64) -> bool {
    (1..=MAX_DISPLAY_TIMESTAMP_MS).contains(value)
}

fn codex_bucket<'a>(
    bucket: &'a Value,
    name: Option<&'a str>,
) -> impl Iterator<Item = PlanWindow> + 'a {
    ["primary", "secondary"].into_iter().filter_map(move |key| {
        let window = &bucket[key];
        let used = window["usedPercent"]
            .as_f64()
            .filter(|value| (0.0..=100.0).contains(value))?;
        let label = window["windowDurationMins"]
            .as_u64()
            .and_then(|minutes| minutes.checked_mul(MINUTE_MS))
            .and_then(duration_label)
            .unwrap_or_else(|| {
                if key == "primary" {
                    "Primary allowance".into()
                } else {
                    "Secondary allowance".into()
                }
            });
        Some(PlanWindow {
            label: name.map_or_else(|| label.clone(), |name| format!("{name} · {label}")),
            remaining_percent: 100.0 - used,
            reset_at_ms: window["resetsAt"]
                .as_u64()
                .filter(|seconds| *seconds > 0)
                .and_then(|secs| secs.checked_mul(1000))
                .filter(valid_display_timestamp),
        })
    })
}
