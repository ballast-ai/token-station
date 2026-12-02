use super::*;
use serde_json::json;

#[test]
fn running_loopback_gateway_is_read_with_or_without_virtual_key_auth() {
    use crate::views::ServePhase;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
    };

    for key in [None, Some("fixture-admin-key".to_owned())] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let serve = ServeView {
            phase: ServePhase::Running,
            app_runtime: AppRuntime::Running,
            listener_reachable: true,
            agent_connected: false,
            running_revision: Some(3),
            instance_id: None,
            listen: listener.local_addr().unwrap().to_string(),
            virtual_key: key.clone(),
            error: None,
            model_test_uses_running_gateway: false,
        };
        assert!(gateway_target(serve.clone(), 4).is_none());
        assert!(gateway_target(
            ServeView {
                listener_reachable: false,
                ..serve.clone()
            },
            3
        )
        .is_none());
        assert!(gateway_target(
            ServeView {
                app_runtime: AppRuntime::Stopped,
                ..serve.clone()
            },
            3
        )
        .is_none());
        let target = gateway_target(serve, 3).unwrap();
        std::thread::scope(|scope| {
            let server = scope.spawn(|| {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut reader = BufReader::new(&stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                assert!(line.starts_with("GET /admin/quota "));
                let mut authorization = None;
                loop {
                    line.clear();
                    let count = reader.read_line(&mut line).unwrap();
                    if count == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("authorization") {
                            authorization = Some(value.trim().to_owned());
                        }
                    }
                }
                assert_eq!(authorization, key.as_ref().map(|key| format!("Bearer {key}")));
                let reply = r#"{"now_ms":25,"accounts":[]}"#;
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).unwrap();
            });
            let snapshot = gateway_snapshot(&target).unwrap();
            server.join().unwrap();
            assert_eq!(snapshot["now_ms"], 25);
        });
    }
}

#[test]
fn transient_native_failure_keeps_the_same_codex_workspace_stale_until_it_changes() {
    let native = |id: &str, windows| codex::CodexReading {
        account_id: Some(id.into()),
        user_id: Some("same-user".into()),
        email: Some("same@example.invalid".into()),
        workspace_name: Some("Workspace".into()),
        reading: Reading {
            observed_at_ms: 1000,
            windows,
            stale: false,
        },
    };
    let windows = vec![PlanWindow {
        label: "5 h".into(),
        remaining_percent: 54.0,
        reset_at_ms: None,
    }];
    let mut cache = ReadCache::default();
    let update = |cache: &mut ReadCache, probe| {
        update_native(
            &mut cache.codex,
            probe,
            |native| &mut native.reading,
            same_codex_account,
        )
    };
    update(
        &mut cache,
        NativeProbe::Ready(native("first", windows.clone())),
    );
    update(&mut cache, NativeProbe::Unavailable);
    let mut plans = vec![];
    add_native_plans(&mut plans, &cache);
    assert_eq!(plans.len(), 1);
    let old_id = plans[0].id.clone();
    let observed = make_account(&plans[0], prefer_native_reading(&plans[0], &cache), None).unwrap();
    assert_eq!(observed.status, "stale");
    assert_eq!(observed.checked_at_ms, Some(1000));
    update(&mut cache, NativeProbe::Ready(native("first", vec![])));
    assert!(cache.codex.as_ref().unwrap().reading.stale);
    assert_eq!(cache.codex.as_ref().unwrap().reading.windows.len(), 1);
    update(&mut cache, NativeProbe::Ready(native("second", vec![])));
    plans.clear();
    add_native_plans(&mut plans, &cache);
    assert_eq!(plans.len(), 1);
    assert_ne!(plans[0].id, old_id);
    assert!(prefer_native_reading(&plans[0], &cache).is_none());
    update(&mut cache, NativeProbe::SignedOut);
    plans.clear();
    add_native_plans(&mut plans, &cache);
    assert!(plans.is_empty());
}

#[test]
fn codex_without_workspace_id_never_reuses_another_workspaces_reading() {
    let native = |workspace: &str, windows| codex::CodexReading {
        account_id: None,
        user_id: Some("same-user".into()),
        email: Some("same@example.invalid".into()),
        workspace_name: Some(workspace.into()),
        reading: Reading {
            observed_at_ms: 1000,
            windows,
            stale: false,
        },
    };
    let mut cache = ReadCache::default();
    let mut plans = configured_plans(&json!({
        "bound": {"provider":"codex-plan", "auth":{"codex_account":"saved-reference"},
                  "codex_identity":{"account_id":"exact-workspace-id"}}
    }));
    let windows = vec![PlanWindow {
        label: "5 h".into(),
        remaining_percent: 54.0,
        reset_at_ms: None,
    }];
    update_native(
        &mut cache.codex,
        NativeProbe::Ready(native("workspace alpha", windows)),
        |native| &mut native.reading,
        same_codex_account,
    );
    assert!(prefer_native_reading(&plans[0], &cache).is_none());
    add_native_plans(&mut plans, &cache);
    let old = plans.pop().unwrap();
    assert!(prefer_native_reading(&old, &cache).is_none());
    // An identical user, email, and workspace name still cannot prove that
    // another native read came from the same workspace.
    update_native(
        &mut cache.codex,
        NativeProbe::Ready(native("workspace alpha", vec![])),
        |native| &mut native.reading,
        same_codex_account,
    );
    assert!(cache.codex.as_ref().unwrap().reading.windows.is_empty());
    update_native(
        &mut cache.codex,
        NativeProbe::Ready(native("workspace beta", vec![])),
        |native| &mut native.reading,
        same_codex_account,
    );
    add_native_plans(&mut plans, &cache);
    let new = plans.pop().unwrap();
    assert_ne!(old.id, new.id);
    assert!(prefer_native_reading(&old, &cache).is_none());
    assert!(prefer_native_reading(&new, &cache).is_none());
    assert!(prefer_native_reading(&plans[0], &cache).is_none());
}

#[test]
fn transient_native_failure_keeps_claude_readings_stale_and_sign_out_clears_them() {
    let native = |id: &str| {
        (
            local_subscriptions::AccountView {
                id: id.into(),
                label: "Fixture Claude".into(),
                email: None,
                state: "ready".into(),
            },
            Reading {
                observed_at_ms: 2000,
                windows: vec![PlanWindow {
                    label: "5 h".into(),
                    remaining_percent: 40.0,
                    reset_at_ms: None,
                }],
                stale: false,
            },
        )
    };
    let mut cache = ReadCache::default();
    let update = |cache: &mut ReadCache, probe| {
        update_native(
            &mut cache.claude,
            probe,
            |native| &mut native.1,
            |a, b| a.0.id == b.0.id,
        )
    };
    update(&mut cache, NativeProbe::Ready(native("first")));
    update(&mut cache, NativeProbe::Unavailable);
    let mut plans = vec![];
    add_native_plans(&mut plans, &cache);
    let reading = prefer_native_reading(&plans[0], &cache).unwrap();
    assert!(reading.stale);
    assert_eq!(reading.observed_at_ms, 2000);
    let mut changed = native("second");
    changed.1.windows.clear();
    update(&mut cache, NativeProbe::Ready(changed));
    assert!(prefer_native_reading(&plans[0], &cache).is_none());
    update(&mut cache, NativeProbe::SignedOut);
    assert!(cache.claude.is_none());
}

#[test]
fn only_configured_or_confirmed_subscriptions_appear() {
    let draft = json!({
        "codex_login": { "provider": "codex-plan", "auth": { "codex_account": "binding" },
                         "codex_identity": { "account_id": "current-workspace" }},
        "duplicate_alias": { "provider": "codex-plan", "auth": { "codex_account": "binding" }},
        "kimi": {"provider":"openai-compatible", "base_url":"https://api.kimi.com/coding/v1", "auth":{}},
        "zhipu": {"provider":"openai-compatible", "base_url":"https://api.z.ai/api/coding/paas/v4", "auth":{}},
        "minimax": {"provider":"openai-compatible", "base_url":"https://api.minimax.io/v1", "auth":{}, "models":[{"model":"MiniMax-M2.7"}]},
        "openrouter": {"provider":"openai-compatible", "base_url":"https://openrouter.ai/api/v1", "auth":{}},
        "xai_api": {"provider":"openai-compatible", "base_url":"https://api.x.ai/v1", "auth":{}},
        "not_a_token_plan": {"provider":"openai-compatible", "base_url":"https://api.kimi.com/v1", "auth":{}},
        "custom_plan": {"provider":"openai-compatible", "base_url":"https://example.com/v1", "auth":{},
                        "quota_plan":{"windows":[{"len_ms":18_000_000,"limit":45}]}},
    });
    let plans = configured_plans(&draft);
    assert_eq!(plans.len(), 5);
    assert_eq!(
        plans
            .iter()
            .find(|p| p.provider == "codex")
            .unwrap()
            .upstreams
            .len(),
        2
    );
    assert!(
        plans
            .iter()
            .find(|p| p.provider == "minimax")
            .unwrap()
            .requires_reading
    );
    assert!(plans.iter().any(|p| p.provider == "configured"));
    assert!(!plans.iter().any(|p| p.provider == "grok-build"));
    assert_eq!(grok_plan().id, "grok:local");
}

#[test]
fn estimated_windows_and_provider_credit_balances_do_not_become_subscriptions() {
    let now = 3_000_000;
    let generic_account = |source: &str, len_ms: u64| {
        json!({
            "upstream": "provider-1", "source": source, "provider_observed_at_ms": now,
            "windows": [{"len_ms":len_ms,"remaining_permille":444,"ms_until_reset":2000}]
        })
    };
    let read = |sample| gateway_reading(&json!({"now_ms":now,"accounts":[sample]}), "provider-1");
    assert!(read(generic_account("estimated", 18_000_000)).is_none());
    assert!(read(generic_account("authoritative", 0)).is_none());
    let reading = read(generic_account("authoritative", 18_000_000)).unwrap();
    assert_eq!(reading.windows[0].remaining_percent, 44.4);
    assert_eq!(reading.windows[0].reset_at_ms, Some(now + 2000));
}

#[test]
fn quota_snapshot_discards_reset_timestamps_outside_the_display_range() {
    let value = json!({
        "rateLimits":{"primary":{"usedPercent":25,"resetsAt":8_640_000_000_001_u64}}
    });
    assert!(codex_windows(&value)[0].reset_at_ms.is_none());
    let value = json!({
        "now_ms":2,
        "accounts":[{
            "upstream":"account","source":"authoritative","provider_observed_at_ms":1,
            "windows":[{"len_ms":3_600_000,"remaining_permille":444,"ms_until_reset":MAX_DISPLAY_TIMESTAMP_MS}]
        }]
    });
    assert!(gateway_reading(&value, "account").unwrap().windows[0]
        .reset_at_ms
        .is_none());
    assert_eq!(
        usage_url("chatgpt"),
        Some("https://chatgpt.com/settings/usage")
    );
}

#[test]
fn only_antigravity_hides_its_row_when_the_current_read_has_no_values() {
    let mut plan = grok_plan();
    assert_eq!(
        make_account(&plan, None, None).unwrap().status,
        "unavailable"
    );
    plan.provider = "antigravity";
    let reading = Reading {
        observed_at_ms: 1000,
        windows: vec![PlanWindow {
            label: "Gemini".into(),
            remaining_percent: 54.0,
            reset_at_ms: None,
        }],
        stale: false,
    };
    assert!(make_account(&plan, None, None).is_none());
    assert!(make_account(&plan, None, Some(reading.clone())).is_none());
    assert!(make_account(
        &plan,
        Some(Reading {
            windows: vec![],
            ..reading.clone()
        }),
        None
    )
    .is_none());
    assert!(make_account(
        &plan,
        Some(Reading {
            stale: true,
            ..reading.clone()
        }),
        None
    )
    .is_none());
    let account = make_account(&plan, Some(reading), None).unwrap();
    assert_eq!(account.status, "available");
    assert_eq!(account.windows[0].remaining_percent, 54.0);
}

#[test]
fn codex_uses_all_provider_buckets_and_does_not_repeat_the_legacy_bucket() {
    let payload = json!({
        "rateLimits":{"primary":{"usedPercent":30}},
        "rateLimitsByLimitId":{
            "codex":{"primary":{"usedPercent":30,"resetsAt":200,"windowDurationMins":300},
                     "secondary":{"usedPercent":0,"resetsAt":800,"windowDurationMins":10080}},
            "model-higher":{"limitName":"High mode","primary":{"usedPercent":100,"windowDurationMins":60}},
            "incomplete":{"primary":{"usedPercent":999},"secondary":{"resetsAt":900}}
        }
    });
    let windows = codex_windows(&payload);
    assert_eq!(windows.len(), 3);
    assert_eq!(windows[0].label, "5 h");
    assert_eq!(windows[0].remaining_percent, 70.0);
    assert_eq!(windows[0].reset_at_ms, Some(200_000));
    assert_eq!(windows[1].remaining_percent, 100.0);
    assert_eq!(windows[2].label, "High mode · 1 h");
    assert_eq!(windows[2].remaining_percent, 0.0);
}

#[test]
fn expired_provider_readings_stay_stale_for_configured_accounts() {
    let stale = Reading {
        observed_at_ms: 123,
        windows: vec![PlanWindow {
            label: "7 d".into(),
            remaining_percent: 60.0,
            reset_at_ms: None,
        }],
        stale: true,
    };
    let row = make_account(&grok_plan(), None, Some(stale)).unwrap();
    assert_eq!(row.status, "stale");
    assert_eq!(row.checked_at_ms, Some(123));
    assert_eq!(row.windows[0].remaining_percent, 60.0);
}
