use crate::*;

struct BudgetSnapshot {
    db: PathBuf,
    budgets: std::collections::BTreeMap<String, AgentBudget>,
}

fn budget_snapshot(inner: &AppInner) -> Result<BudgetSnapshot, String> {
    let budgets = inner
        .draft
        .get("agent_budgets")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .map_err(|error| format!("Agent 预算配置不合法：{error}"))?
        .unwrap_or_default();
    Ok(BudgetSnapshot {
        db: inner.data_dir().join("metrics.sqlite"),
        budgets,
    })
}

fn budget_statuses(snapshot: BudgetSnapshot) -> Result<Vec<BudgetStatus>, String> {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    snapshot
        .budgets
        .iter()
        .map(|(agent_id, budget)| {
            let aggregate = if snapshot.db.exists() {
                stats::collect_budget_spend(
                    &snapshot.db,
                    agent_id,
                    budget.period_start_ms,
                    budget.period_end_ms,
                )?
            } else {
                stats::BudgetSpend::default()
            };
            let used_micros = aggregate
                .cost_micros
                .and_then(|value| u64::try_from(value).ok())
                .unwrap_or(0);
            Ok(BudgetStatus::evaluate(
                agent_id,
                budget,
                used_micros,
                aggregate.unpriced_requests,
                now_ms,
            ))
        })
        .collect()
}

#[tauri::command]
pub(crate) fn get_agent_budgets(
    state: State<'_, AppStateManaged>,
) -> Result<Vec<BudgetStatus>, String> {
    let snapshot = budget_snapshot(&state.0.lock().unwrap())?;
    budget_statuses(snapshot)
}

#[tauri::command]
#[allow(
    clippy::too_many_arguments,
    reason = "Tauri maps this stable command boundary to named form fields"
)]
pub(crate) fn set_agent_budget(
    state: State<'_, AppStateManaged>,
    agent_id: String,
    limit_micros: u64,
    warning_percent: u8,
    period_start_ms: Option<u64>,
    period_end_ms: Option<u64>,
    expiry_warning_days: u16,
) -> Result<Vec<BudgetStatus>, String> {
    ensure_known_agent_id(&agent_id)?;
    let budget = AgentBudget {
        limit_micros,
        warning_percent,
        period_start_ms,
        period_end_ms,
        expiry_warning_days,
    };
    budget.validate()?;
    let mut inner = state.0.lock().unwrap();
    inner.ensure_editable()?;
    if !inner.draft["agent_budgets"].is_object() {
        inner.draft["agent_budgets"] = json!({});
    }
    inner.draft["agent_budgets"][&agent_id] =
        serde_json::to_value(budget).map_err(|error| error.to_string())?;
    inner.observe_draft()?;
    inner.save_draft()?;
    let snapshot = budget_snapshot(&inner)?;
    drop(inner);
    budget_statuses(snapshot)
}

#[tauri::command]
pub(crate) fn remove_agent_budget(
    state: State<'_, AppStateManaged>,
    agent_id: String,
) -> Result<Vec<BudgetStatus>, String> {
    let mut inner = state.0.lock().unwrap();
    inner.ensure_editable()?;
    let budgets = inner.draft["agent_budgets"]
        .as_object_mut()
        .ok_or_else(|| format!("Agent `{agent_id}` 尚未配置预算"))?;
    if budgets.remove(&agent_id).is_none() {
        return Err(format!("Agent `{agent_id}` 尚未配置预算"));
    }
    inner.observe_draft()?;
    inner.save_draft()?;
    let snapshot = budget_snapshot(&inner)?;
    drop(inner);
    budget_statuses(snapshot)
}

/// Read-only usage aggregation. since accepts all, hours, or days; by accepts
/// agent, upstream, model, pool, status, hour, day, or empty. Return empty=true
/// rather than an error when the metrics database does not exist.
#[tauri::command]
pub(crate) fn get_stats(
    state: State<'_, AppStateManaged>,
    since: String,
    by: Option<String>,
    agent_id: Option<String>,
    source: Option<String>,
    upstream: Option<String>,
    model: Option<String>,
) -> Result<StatsView, String> {
    let db = {
        let inner = state.0.lock().unwrap();
        inner.data_dir().join("metrics.sqlite")
    };
    if !db.exists() {
        return Ok(StatsView {
            total: AggView::zero(),
            groups: vec![],
            by,
            empty: true,
        });
    }
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        });
    let cutoff = stats::cutoff_from_since(&since, now_ms)?;
    let group = parse_group(by.as_deref())?;
    let report = stats::collect_filtered(
        &db,
        cutoff,
        None,
        group,
        stats::StatsFilter {
            agent_id: agent_id.as_deref(),
            source: source.as_deref(),
            upstream: upstream.as_deref(),
            model: model.as_deref(),
        },
    )?;
    Ok(stats_view(&report, by, false))
}

fn parse_group(by: Option<&str>) -> Result<Option<stats::GroupBy>, String> {
    Ok(match by {
        None | Some("") => None,
        Some("agent") => Some(stats::GroupBy::Agent),
        Some("upstream") => Some(stats::GroupBy::Upstream),
        Some("model") => Some(stats::GroupBy::Model),
        Some("pool") => Some(stats::GroupBy::Pool),
        Some("status") => Some(stats::GroupBy::Status),
        Some("hour") => Some(stats::GroupBy::Hour),
        Some("day") => Some(stats::GroupBy::Day),
        Some("engine") => Some(stats::GroupBy::Engine),
        Some("fallback") => Some(stats::GroupBy::Fallback),
        Some(other) => return Err(format!("未知分组 `{other}`")),
    })
}

fn stats_view(report: &stats::Report, by: Option<String>, empty: bool) -> StatsView {
    StatsView {
        total: AggView::from(&report.total),
        groups: report
            .groups
            .iter()
            .map(|(k, a)| (k.clone(), AggView::from(a)))
            .collect(),
        by,
        empty,
    }
}

fn local_usage_preferences(data_dir: &Path) -> Result<Vec<String>, String> {
    let path = data_dir.join("local-usage-sources.json");
    let metadata = match std::fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        result => result.map_err(|_| "Cannot read local usage settings.".to_owned())?,
    };
    if metadata.len() > 4096 {
        return Err("Local usage settings are too large.".to_owned());
    }
    token_station_private_fs::verify_private_file(&path)
        .map_err(|_| "Cannot verify local usage settings.".to_owned())?;
    let bytes = std::fs::read(&path).map_err(|_| "Cannot read local usage settings.".to_owned())?;
    let selected: Vec<String> = serde_json::from_slice(&bytes)
        .map_err(|_| "Cannot parse local usage settings.".to_owned())?;
    Ok(local_usage::SUPPORTED_AGENTS
        .iter()
        .copied()
        .filter(|agent| selected.iter().any(|selected| selected == agent))
        .map(str::to_owned)
        .collect())
}

#[tauri::command]
pub(crate) fn get_local_usage_sources(
    state: State<'_, AppStateManaged>,
) -> Result<Vec<String>, String> {
    local_usage_preferences(&state.0.lock().unwrap().data_dir())
}

#[tauri::command]
pub(crate) fn set_local_usage_source(
    state: State<'_, AppStateManaged>,
    agent_id: String,
    enabled: bool,
) -> Result<Vec<String>, String> {
    if !local_usage::SUPPORTED_AGENTS.contains(&agent_id.as_str()) {
        return Err("Unknown local usage source.".to_owned());
    }
    let state = state.0.lock().unwrap();
    state.ensure_editable()?;
    let data_dir = state.data_dir();
    let mut selected = local_usage_preferences(&data_dir)?;
    if enabled && !selected.contains(&agent_id) {
        selected.push(agent_id);
    } else if !enabled {
        selected.retain(|source| source != &agent_id);
    }
    let content = serde_json::to_vec(&selected).map_err(|error| error.to_string())?;
    token_station_private_fs::write_atomic_private(
        &data_dir.join("local-usage-sources.json"),
        &content,
    )
    .map_err(|_| "Cannot save local usage settings.".to_owned())?;
    Ok(selected)
}

#[derive(Deserialize)]
pub(crate) struct UsageDashboardRequest {
    since: String,
    group_by: String,
    source: stats::UsageSource,
    agent_id: Option<String>,
    upstream: Option<String>,
    model: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct UsageDashboardView {
    usage: StatsView,
    trend: StatsView,
    report_as_of_ms: u64,
    upstreams: Vec<String>,
    models: Vec<String>,
    model_agents: BTreeMap<String, Vec<String>>,
    trend_agents: Vec<(u64, String, u64)>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    trend_models: Vec<(u64, String, u64)>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    codex_history_partial: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    claude_history_partial: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    antigravity_history_partial: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    claude_legacy_correlation_partial: bool,
}

#[tauri::command]
pub(crate) async fn get_usage_dashboard(
    state: State<'_, AppStateManaged>,
    request: UsageDashboardRequest,
) -> Result<UsageDashboardView, String> {
    let (data_dir, pricing, public_catalog_egress) = {
        let inner = state.0.lock().unwrap();
        let data_dir = inner.data_dir();
        let egress = draft_egress_config(&inner.draft).ok().map(|egress| {
            let secrets = secrets::SecretStore::from_egress_config(&egress, &data_dir);
            (egress, secrets)
        });
        let pricing = draft_price_table(&inner).unwrap_or_default();
        (data_dir, pricing, egress)
    };
    tauri::async_runtime::spawn_blocking(move || {
        usage_dashboard(
            &data_dir,
            request,
            &pricing,
            public_catalog_egress
                .as_ref()
                .map(|(egress, secrets)| (egress, secrets)),
        )
    })
    .await
    .map_err(|_| "Cannot read the usage dashboard.".to_owned())?
}

fn usage_dashboard(
    data_dir: &Path,
    request: UsageDashboardRequest,
    pricing: &PriceTable,
    public_catalog_egress: Option<(&EgressConfig, &secrets::SecretStore)>,
) -> Result<UsageDashboardView, String> {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            duration.as_millis().try_into().unwrap_or(u64::MAX)
        });
    let cutoff_ms = stats::cutoff_from_since(&request.since, now_ms)?;
    let until_ms = now_ms.saturating_add(1);
    let group_by = parse_group(Some(&request.group_by))?.unwrap_or(stats::GroupBy::Model);
    let trend_by = match request.since.as_str() {
        "today" | "24h" => stats::GroupBy::Hour,
        _ => stats::GroupBy::Day,
    };
    let local_report = if request.source == stats::UsageSource::Gateway {
        local_usage::LocalUsageReport::default()
    } else {
        let enabled = local_usage_preferences(data_dir).unwrap_or_default();
        let history_cutoff = stats::cutoff_from_since("calendar-30d", now_ms)?.unwrap_or(0);
        let scan_cutoff = cutoff_ms.unwrap_or(0).max(history_cutoff);
        local_usage::collect_enabled(&enabled, scan_cutoff, history_cutoff, until_ms)
    };
    let codex_history_partial = local_report.codex_history_partial
        && request
            .agent_id
            .as_deref()
            .is_none_or(|agent| agent == "codex")
        && request.upstream.is_none();
    let claude_history_partial = local_report.claude_history_partial
        && request
            .agent_id
            .as_deref()
            .is_none_or(|agent| agent == "claude-code")
        && request.upstream.is_none();
    let antigravity_history_partial = local_report.antigravity_history_partial
        && request
            .agent_id
            .as_deref()
            .is_none_or(|agent| agent == "antigravity")
        && request.upstream.is_none();
    let local: Vec<_> = local_report
        .rows
        .into_iter()
        .map(|row| stats::LocalUsageRow {
            agent_id: row.agent_id.to_owned(),
            model: row.model,
            observed_at_ms: row.observed_at_ms,
            request_id: row.request_id,
            client_message_id: row.client_message_id,
            via_gateway: row.via_gateway,
            input_tokens: row.input_tokens,
            output_tokens: row.output_tokens,
            cache_read_tokens: row.cache_read_tokens,
            cache_write_tokens: row.cache_write_tokens,
            cache_write_5m_tokens: row.cache_write_5m_tokens,
            cache_write_1h_tokens: row.cache_write_1h_tokens,
            reasoning_tokens: row.reasoning_tokens,
        })
        .collect();
    let local_prices = pricing_catalog::local_reference_prices(
        data_dir,
        pricing,
        local
            .iter()
            .filter(|row| !row.via_gateway)
            .filter_map(|row| row.model.as_deref())
            .collect(),
        public_catalog_egress,
    );
    let report = stats::collect_dashboard(
        &data_dir.join("metrics.sqlite"),
        stats::DashboardQuery {
            cutoff_ms,
            until_ms,
            group_by,
            trend_by,
            source: request.source,
            local_prices: &local_prices,
            filter: stats::StatsFilter {
                agent_id: request.agent_id.as_deref(),
                upstream: request.upstream.as_deref(),
                model: request.model.as_deref(),
                ..Default::default()
            },
        },
        local,
    )?;
    Ok(UsageDashboardView {
        report_as_of_ms: now_ms,
        usage: stats_view(
            &report.usage,
            Some(group_by.label().into()),
            report.usage.total.requests == 0,
        ),
        trend: stats_view(
            &report.trend,
            Some(trend_by.label().into()),
            report.trend.total.requests == 0,
        ),
        upstreams: report.providers,
        models: report.models,
        model_agents: report.model_agents,
        trend_agents: report.trend_agents,
        trend_models: report.trend_models,
        codex_history_partial,
        claude_history_partial,
        antigravity_history_partial,
        claude_legacy_correlation_partial: report.claude_legacy_correlation_partial,
    })
}

/// Return the five most recent body-free Request Receipts for the home page.
/// Return an empty array if the metrics database does not exist, including when
/// metrics are disabled. The read layer enforces the five-item limit.
#[tauri::command]
pub(crate) fn get_recent_receipts(
    state: State<'_, AppStateManaged>,
    limit: usize,
) -> Result<Vec<ReceiptView>, String> {
    let db = {
        let inner = state.0.lock().unwrap();
        inner.data_dir().join("metrics.sqlite")
    };
    SqliteStore::recent_receipts(&db, limit)
}

/// Read the complete body-free Request Receipt ledger with pagination for the usage page.
#[tauri::command]
#[allow(
    clippy::too_many_arguments,
    reason = "Tauri maps the dashboard filters to named command fields"
)]
pub(crate) fn get_request_receipts(
    state: State<'_, AppStateManaged>,
    since: String,
    agent_id: Option<String>,
    upstream: Option<String>,
    model: Option<String>,
    status: Option<String>,
    page: usize,
    page_size: usize,
) -> Result<ReceiptPageView, String> {
    let (data_dir, now_ms) = {
        let inner = state.0.lock().unwrap();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| {
                u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
            });
        (inner.data_dir(), now_ms)
    };
    let since_ms = stats::cutoff_from_since(&since, now_ms)?;
    let bounded_page_size = page_size.clamp(1, 50);
    let bounded_page = page.max(1);
    let offset = bounded_page
        .saturating_sub(1)
        .saturating_mul(bounded_page_size);
    let result = SqliteStore::receipt_page(
        &data_dir.join("metrics.sqlite"),
        &ReceiptQuery {
            since_ms,
            agent_id,
            upstream,
            model,
            status,
        },
        bounded_page_size,
        offset,
    )?;
    let mut plaintext_by_request_id = BTreeMap::new();
    let mut plaintext_errors_by_request_id = BTreeMap::new();
    match BodyLog::open(&data_dir) {
        Ok(body_log) => {
            for receipt in &result.items {
                if !valid_request_id(&receipt.request_id) {
                    continue;
                }
                match body_log.read(&receipt.request_id) {
                    Ok(Some(exchange)) => {
                        plaintext_by_request_id.insert(receipt.request_id.clone(), exchange);
                    }
                    Ok(None) => {}
                    Err(error) => {
                        plaintext_errors_by_request_id.insert(receipt.request_id.clone(), error);
                    }
                }
            }
        }
        Err(error) => {
            for receipt in &result.items {
                if valid_request_id(&receipt.request_id) {
                    plaintext_errors_by_request_id
                        .insert(receipt.request_id.clone(), error.clone());
                }
            }
        }
    }
    Ok(ReceiptPageView {
        items: result.items,
        plaintext_by_request_id,
        plaintext_errors_by_request_id,
        total: result.total,
        page: bounded_page,
        page_size: bounded_page_size,
    })
}

/// Convert the draft's rules, hints, heuristic tiers, and fallback into a read-only routing-table view with no API calls.
#[tauri::command]
pub(crate) fn get_router_table(state: State<'_, AppStateManaged>) -> RouterTableView {
    let inner = state.0.lock().unwrap();
    let r = &inner.draft["router"];

    let rules = r["rules"].as_array().cloned().unwrap_or_default();
    let hint_routes = r["hint_routes"].as_array().cloned().unwrap_or_default();
    let threshold = r["heuristic"]["threshold"].as_u64().map(|v| v as u32);

    let bands = r["heuristic"]["bands"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|b| {
                    let pool = b["pool"].as_str().unwrap_or_default().to_string();
                    let (upstream, model) = inner.pool_member(&pool);
                    BandView {
                        at_least: b["at_least"].as_u64().unwrap_or(0) as u32,
                        pool,
                        upstream,
                        model,
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    let pools = r["pools"]
        .as_object()
        .map(|obj| {
            obj.keys()
                .map(|pool| {
                    let (upstream, model) = inner.pool_member(pool);
                    PoolView {
                        pool: pool.clone(),
                        upstream,
                        model,
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    RouterTableView {
        default_pool: r["default_pool"].as_str().unwrap_or_default().to_string(),
        assumed_context_window: r["assumed_context_window"].as_u64().unwrap_or(0),
        threshold,
        rules,
        hint_routes,
        bands,
        pools,
    }
}

/// Discover the plugin directory and reuse core render_list() for a monospace
/// listing shared with CLI `plugin list`. This works even with incomplete tiers.
#[tauri::command]
pub(crate) fn get_plugins(state: State<'_, AppStateManaged>) -> Result<PluginsView, String> {
    let (plugins_cfg, data_dir) = {
        let inner = state.0.lock().unwrap();
        let cfg: PluginsConfig = serde_json::from_value(inner.draft["plugins"].clone())
            .map_err(|e| format!("plugins 配置不合法: {e}"))?;
        (cfg, inner.data_dir())
    };
    let receipts = Receipts::load(&data_dir)?;
    let registry = PluginRegistry::discover(&plugins_cfg, &receipts)?;
    let approved = south_approved_dialects(&registry);
    {
        let mut inner = state.0.lock().unwrap();
        let current_plugins_dir = inner.draft["plugins"]["dir"].as_str().map(Path::new);
        if current_plugins_dir == Some(plugins_cfg.dir.as_path()) && inner.data_dir() == data_dir {
            inner.south_approved_dialects = approved;
        }
    }
    Ok(PluginsView {
        dir: plugins_cfg.dir.display().to_string(),
        agent: plugins_cfg.effective_agents().join(", "),
        dialects: registry
            .provider_dialects()
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        listing: registry.render_list(),
    })
}
