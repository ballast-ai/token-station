import { upstreamDisplayName } from "../providerPresentation";
import type { ProviderView } from "../api";
import { useCallback, useEffect, useId, useMemo, useRef, useState, type KeyboardEvent } from "react";
import {
  AgentUiMetadataView,
  AggView,
  BudgetStatus,
  StatsView,
  getAgentBudgets,
  getLocalUsageSources,
  getStats,
  getUsageDashboard,
  listAgentRegistry,
  setLocalUsageSource,
  type NativeUsageAgent,
  type UsageSource,
} from "../api";
import PageBackButton from "../components/PageBackButton";
import CompactCombobox from "../components/CompactCombobox";
import UsageTrendChart, { type UsageTrendRange } from "../components/UsageTrendChart";
import UsageStackedTrend from "../components/UsageStackedTrend";
import { useLocalizedCopy, type LocalizedCopy } from "../components/LanguageProvider";
import { humanizeAppError } from "../errors";
import { useErrorToast } from "../components/ErrorToast";
import { Database, RefreshCw, SlidersHorizontal } from "lucide-react";
import { cacheMetric, costCoverage, formatUsd, tokenMetric, formatUsageValue, usageCoverageLabel, type TokenMetricKey, type CacheMetricKey } from "../usagePresentation";
import { Button } from "../components/ui/button";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle, DialogTrigger } from "../components/ui/dialog";

export function formatBudgetAmount(micros: number): string {
  if (micros === 0) return "0.00";
  const amount = micros / 1_000_000;
  if (Math.abs(amount) >= 0.01) return amount.toFixed(2);
  return amount.toFixed(6).replace(/0+$/, "").replace(/\.$/, "");
}

type GroupValue = "agent" | "upstream" | "model" | "status" | "engine" | "fallback";
const NATIVE_USAGE_AGENTS: { id: NativeUsageAgent; label: string }[] = [
  { id: "codex", label: "Codex" },
  { id: "claude-code", label: "Claude Code" },
  { id: "grok-build", label: "Grok Build" },
  { id: "antigravity", label: "Antigravity" },
];

const EMPTY_AGG: AggView = {
  requests: 0,
  errors: 0,
  p50_latency_ms: 0,
  p95_latency_ms: 0,
  input_tokens: 0,
  legacy_input_requests: 0,
  output_tokens: 0,
  cache_read_tokens: 0,
  cache_write_tokens: 0,
  reasoning_tokens: 0,
  cost_micros: null,
  priced_requests: 0,
  unpriced_requests: 0,
};

type ModelInteraction = { model: string; kind: "pointer" | "focus" };

function compact(value: number, locale: string, digits = 1): string {
  return new Intl.NumberFormat(locale, {
    notation: "compact",
    maximumFractionDigits: digits,
  }).format(value);
}

function overviewTokenCount(value: number, locale: string): string {
  if (value < 1_000_000) return value.toLocaleString(locale);
  const millions = (value / 1_000_000).toLocaleString(locale, { maximumFractionDigits: 2 });
  return `${millions}M`;
}

function usageCost(aggregate: AggView): string {
  const micros = aggregate.cost_micros;
  const estimated = micros != null && (aggregate.estimated_cost_requests ?? 0) > 0;
  return (estimated ? "≈ " : "") + formatUsd(micros, estimated && micros >= 10_000);
}

function successRate(aggregate: AggView): string {
  const gatewayRequests = aggregate.requests - (aggregate.local_session_requests ?? 0);
  if (!gatewayRequests) return "—";
  return `${(((gatewayRequests - aggregate.errors) / gatewayRequests) * 100).toFixed(1)}%`;
}

function cacheRate(aggregate: AggView): string {
  if (!aggregate.input_tokens || aggregate.legacy_input_requests > 0 || !tokenMetric(aggregate, "input_tokens").complete || !cacheMetric(aggregate, "cache_read_tokens").complete) return "—";
  return `${((aggregate.cache_read_tokens / aggregate.input_tokens) * 100).toFixed(1)}%`;
}

function latency(ms: number): string {
  if (ms >= 1000) return `${(ms / 1000).toFixed(ms >= 10_000 ? 0 : 1)}s`;
  return `${ms}ms`;
}

function groupDisplayName(name: string, group: GroupValue, copy: LocalizedCopy): string {
  if (name === "(unknown-model)") return copy("Unknown model", "模型未知", "模型未知", "モデル不明");
  if (name === "(unknown-status)") return copy("Unknown status", "状态未知", "狀態未知", "状態不明");
  if (name === "(local-session)") return copy("Local sessions", "本机会话", "本機工作階段", "ローカルセッション");
  if (name !== "(unrouted)") return name;
  if (group === "agent") {
    return copy("Model test", "模型测试", "模型測試", "モデルテスト");
  }
  return copy("Routing not completed", "未完成路由", "未完成路由", "ルーティング未完了");
}

function inputLabel(aggregate: AggView, copy: LocalizedCopy): string {
  return aggregate.legacy_input_requests > 0
    ? copy("Input reported", "上游输入", "上游輸入", "報告された入力")
    : copy("Input total", "输入总量", "輸入總量", "入力合計");
}

function usageText(aggregate: AggView, key: TokenMetricKey | CacheMetricKey, language: string, copy: LocalizedCopy, exact = false): string {
  return formatUsageValue(
    key === "cache_read_tokens" || key === "cache_write_tokens" ? cacheMetric(aggregate, key) : tokenMetric(aggregate, key),
    (value) => exact ? value.toLocaleString(language) : compact(value, language), copy,
  );
}

function budgetWarning(
  status: BudgetStatus,
  name: string,
  copy: LocalizedCopy,
): string {
  const parts: string[] = [];
  if (status.usage_level === "approaching") {
    parts.push(copy(
      `${name} has used ${status.usage_percent.toFixed(1)}% and is approaching the budget limit`,
      `${name} 已使用 ${status.usage_percent.toFixed(1)}%，接近预算上限`, `${name} 已使用 ${status.usage_percent.toFixed(1)}%，接近預算上限`, `${name} は ${status.usage_percent.toFixed(1)}% 使用しており、予算上限に近づいています`
    ));
  } else if (status.usage_level === "exceeded") {
    parts.push(copy(
      `${name} has used ${status.usage_percent.toFixed(1)}% and exceeded the budget limit`,
      `${name} 已使用 ${status.usage_percent.toFixed(1)}%，已超过预算上限`, `${name} 已使用 ${status.usage_percent.toFixed(1)}%，已超過預算上限`, `${name} は ${status.usage_percent.toFixed(1)}% 使用しており、予算上限を超過しています`
    ));
  } else if (status.usage_level === "unknown") {
    parts.push(copy(
      `${name} has ${status.unpriced_requests} unpriced requests, so budget usage is incomplete`,
      `${name} 有 ${status.unpriced_requests} 个请求未定价，预算用量不完整`, `${name} 有 ${status.unpriced_requests} 個未計價請求，預算用量不完整`, `${name} には ${status.unpriced_requests} 個の未価格リクエストがあり、予算使用量が不完全です`
    ));
  } else {
    parts.push(copy(
      `${name} has used ${status.usage_percent.toFixed(1)}%`,
      `${name} 已使用 ${status.usage_percent.toFixed(1)}%`, `${name} 已使用 ${status.usage_percent.toFixed(1)}%`, `${name} は ${status.usage_percent.toFixed(1)}% 使用しています`
    ));
  }
  if (status.expiry_level === "expiring") parts.push(copy("Budget period expires soon", "预算周期即将到期", "預算週期即將到期", "予算期間が間もなく終了します"));
  if (status.expiry_level === "expired") parts.push(copy("Budget period expired", "预算周期已到期", "預算週期已到期", "予算期間がすでに終了しています"));
  return parts.join(" · ");
}

function ToneIcon({ type }: { type: "token" | "request" | "cost" }) {
  const paths = {
    token: <path d="M11 2 4.5 11H10l-1 7 6.5-9H10l1-7Z" />,
    request: <><path d="M3 10h4l2-6 3 12 2-6h4" /><path d="M3 18h15" /></>,
    cost: <><circle cx="11" cy="11" r="8" /><path d="M13.8 7.7c-.7-.6-1.6-.9-2.7-.9-1.5 0-2.5.7-2.5 1.8 0 2.8 5.3 1.2 5.3 4 0 1.1-1 2-2.7 2-1.2 0-2.3-.4-3.1-1.1M11 5.2v11.6" /></>,
  };
  return <svg className={`usage-tone-icon ${type}`} viewBox="0 0 22 22" aria-hidden="true">{paths[type]}</svg>;
}

function TokenRail({ aggregate }: { aggregate: AggView }) {
  const { language, copy } = useLocalizedCopy();
  const total = aggregate.input_tokens + aggregate.output_tokens;
  const complete = tokenMetric(aggregate, "total").complete;
  const inputPercent = complete && total ? (aggregate.input_tokens / total) * 100 : 0;
  const outputPercent = complete && total ? 100 - inputPercent : 0;
  const cachePercent = complete && tokenMetric(aggregate, "input_tokens").complete && cacheMetric(aggregate, "cache_read_tokens").complete && aggregate.input_tokens
    ? Math.min(100, (aggregate.cache_read_tokens / aggregate.input_tokens) * 100)
    : 0;
  return (
    <div
      className="usage-token-rail"
      role="group"
      aria-label={copy("Token composition", "Token 构成", "Token 組成", "トークンの構成")}
    >
      <div className="usage-composition-head">
        <div>
          <span>{copy("Token composition", "Token 构成", "Token 組成", "トークンの構成")}</span>
          <small>{aggregate.legacy_input_requests > 0
            ? copy(
                `${aggregate.legacy_input_requests} historical requests use provider-reported input`,
                `${aggregate.legacy_input_requests} 个历史请求使用上游原始输入`,
                `${aggregate.legacy_input_requests} 個歷史請求使用上游原始輸入`,
                `${aggregate.legacy_input_requests} 件の履歴リクエストはプロバイダー報告の入力を使用します`,
              )
            : copy("Input and output form the total", "输入与输出组成总量", "輸入與輸出組成總量", "入力と出力が総量を形成します")}</small>
        </div>
        <p>{aggregate.legacy_input_requests > 0
          ? copy(
              "Reported Tokens = reported input + output. Historical input may exclude cache subsets.",
              "上报 Token = 上游输入 + 输出。历史输入可能不包含缓存子项。",
              "回報 Token = 上游輸入 + 輸出。歷史輸入可能不包含快取子項。",
              "報告トークン = 報告された入力 + 出力。履歴入力にはキャッシュ項目が含まれない場合があります。",
            )
          : copy(
              "Total Tokens = input + output; cache and reasoning are nested and are not counted twice.",
              "总 Token = 输入 + 输出；缓存和推理为子项，不重复计数。",
              "總 Token = 輸入 + 輸出；快取和推理為子項，不重複計數。",
              "総トークン = 入力 + 出力；キャッシュと推論はサブ項目で、重複してカウントされません。",
            )}</p>
      </div>
      <div className="usage-rail-labels">
        <span><i className="tone-input" /><em>{inputLabel(aggregate, copy)}</em><strong>{usageText(aggregate, "input_tokens", language, copy)}</strong></span>
        <span><i className="tone-output" /><em>{copy("Output", "输出", "輸出", "出力")}</em><strong>{usageText(aggregate, "output_tokens", language, copy)}</strong></span>
      </div>
      <div
        className="usage-rail-track"
        aria-label={!complete
          ? copy("Usage is incomplete; proportions are unavailable", "用量不完整，无法计算占比", "用量不完整，無法計算佔比", "使用量が不完全なため割合は不明です")
          : total
          ? copy(
              `Input ${inputPercent.toFixed(1)}%, output ${outputPercent.toFixed(1)}%`,
              `输入占 ${inputPercent.toFixed(1)}%，输出占 ${outputPercent.toFixed(1)}%`, `輸入 ${inputPercent.toFixed(1)}%，輸出 ${outputPercent.toFixed(1)}%`, `入力 ${inputPercent.toFixed(1)}%，出力 ${outputPercent.toFixed(1)}%`
            )
          : copy("No token data", "暂无 Token 数据", "暫無 Token 資料", "トークンデータはありません")}
      >
        <div className="usage-rail-input" style={{ width: `${inputPercent}%` }}>
          <span className="usage-rail-cache" style={{ width: `${cachePercent}%` }} />
        </div>
        <div className="usage-rail-output" style={{ width: `${outputPercent}%` }} />
      </div>
      <div className="usage-token-details">
        <div>
          <span><i className="tone-cache" />{copy("Cache read", "缓存读", "快取讀取", "キャッシュ読み込み")}</span>
          <strong>{usageText(aggregate, "cache_read_tokens", language, copy)}</strong>
        </div>
        <div>
          <span><i className="tone-cache-write" />{copy("Cache write", "缓存写", "快取寫入", "キャッシュ書き込み")}</span>
          <strong>{usageText(aggregate, "cache_write_tokens", language, copy)}</strong>
        </div>
        <div>
          <span><i className="tone-reasoning" />{copy("Reasoning", "推理", "推理", "推論")}</span>
          <strong>{compact(aggregate.reasoning_tokens, language)}</strong>
        </div>
        <div className="usage-cache-rate">
          <span>{copy("Cache reuse rate", "缓存复用率", "快取復用率", "キャッシュ再利用率")}</span>
          <strong>{cacheRate(aggregate)}</strong>
        </div>
      </div>
    </div>
  );
}

export default function Stats({ onBack, embedded = false, onOpenManagement, providers = [] }: { onBack?: () => void; embedded?: boolean; onOpenManagement?: () => void; providers?: ProviderView[] }) {
  const { language, copy } = useLocalizedCopy();
  const { showError } = useErrorToast();
  const sinceOptions = [
    embedded
      ? { value: "today", label: copy("Today", "今天", "今天", "今日") }
      : { value: "24h", label: copy("Last 24 hours", "近 24 小时", "近 24 小時", "過去 24 時間") },
    { value: embedded ? "calendar-7d" : "7d", label: copy("Last 7 days", "近 7 天", "近 7 天", "過去 7 日間") },
    { value: embedded ? "calendar-30d" : "30d", label: copy("Last 30 days", "近 30 天", "近 30 天", "過去 30 日間") },
    { value: "all", label: copy("All time", "全部历史", "全部歷史", "すべての履歴") },
  ];
  const groups: Array<{ value: GroupValue; label: string; shortLabel: string }> = [
    { value: "agent", label: copy("By Agent", "按 Agent", "按 Agent", "Agent ごと"), shortLabel: "Agent" },
    { value: "upstream", label: copy("By provider", "按供应商", "按供應商", "プロバイダーごと"), shortLabel: copy("Provider", "供应商", "供應商", "プロバイダー") },
    { value: "model", label: copy("By model", "按模型", "按模型", "モデルごと"), shortLabel: copy("Model", "模型", "模型", "モデル") },
    { value: "status", label: copy("By status", "按状态", "按狀態", "ステータスごと"), shortLabel: copy("Status", "状态", "狀態", "ステータス") },
    // Which transport carried each attempt, and — when one did not use South —
    // why. Together they answer "is my traffic actually on the new path", which
    // the totals alone cannot.
    { value: "engine", label: copy("By engine", "按引擎", "按引擎", "エンジンごと"), shortLabel: copy("Engine", "引擎", "引擎", "エンジン") },
    { value: "fallback", label: copy("By fallback reason", "按回退原因", "按回退原因", "フォールバック理由ごと"), shortLabel: copy("Fallback", "回退原因", "回退原因", "フォールバック") },
  ];
  const [since, setSince] = useState(embedded ? "today" : "24h");
  const [activeGroup, setActiveGroup] = useState<GroupValue>(embedded ? "model" : "agent");
  const [agentFilter, setAgentFilter] = useState("");
  const [upstreamFilter, setUpstreamFilter] = useState("");
  const [modelFilter, setModelFilter] = useState("");
  const [source, setSource] = useState<UsageSource>("combined");
  const [nativeSources, setNativeSources] = useState<NativeUsageAgent[] | null>(null);
  const [savingSource, setSavingSource] = useState(false);
  const [sourceError, setSourceError] = useState("");
  const [refreshInterval, setRefreshInterval] = useState(0);
  const [filtersOpen, setFiltersOpen] = useState(false);
  const [lastData, setData] = useState<StatsView | null>(null);
  const [trend, setTrend] = useState<StatsView | null>(null);
  const [trendAsOfMs, setTrendAsOfMs] = useState(Date.now);
  const [upstreams, setUpstreams] = useState<string[]>([]);
  const [models, setModels] = useState<string[]>([]);
  const [modelAgents, setModelAgents] = useState<Record<string, string[]>>({});
  const [agentTrend, setAgentTrend] = useState<[number, string, number][]>([]);
  const [modelTrend, setModelTrend] = useState<[number, string, number][]>([]);
  const [modelInteraction, setModelInteraction] = useState<ModelInteraction | null>(null);
  const [loadedDashboardKey, setLoadedDashboardKey] = useState("");
  const [sourceRevision, setSourceRevision] = useState(0);
  const modelShareId = useId();
  const [codexHistoryPartial, setCodexHistoryPartial] = useState(false);
  const [claudeHistoryPartial, setClaudeHistoryPartial] = useState(false);
  const [antigravityHistoryPartial, setAntigravityHistoryPartial] = useState(false);
  const [claudeLegacyCorrelationPartial, setClaudeLegacyCorrelationPartial] = useState(false);
  const [failure, setFailure] = useState<{ key: string; message: string } | null>(null);
  const [refreshing, setRefreshing] = useState(false);
  const refreshButton = useRef<HTMLButtonElement>(null);
  const retryButton = useRef<HTMLButtonElement>(null);
  const requestGeneration = useRef(0);
  const dashboardInFlight = useRef(false);
  const dashboardQueued = useRef(false);
  const activeDashboardKey = useRef("");
  const currentDashboardKey = useRef("");
  const dashboardMounted = useRef(true);
  const latestDashboardLoader = useRef<() => Promise<void>>(async () => undefined);

  const handleGroupKeyDown = (event: KeyboardEvent<HTMLButtonElement>, index: number) => {
    let nextIndex: number | null = null;
    if (event.key === "ArrowRight") nextIndex = (index + 1) % groups.length;
    if (event.key === "ArrowLeft") nextIndex = (index - 1 + groups.length) % groups.length;
    if (event.key === "Home") nextIndex = 0;
    if (event.key === "End") nextIndex = groups.length - 1;
    if (nextIndex === null) return;

    event.preventDefault();
    setActiveGroup(groups[nextIndex].value);
    event.currentTarget.parentElement
      ?.querySelectorAll<HTMLButtonElement>('[role="tab"]')
      [nextIndex]?.focus();
  };

  const [agents, setAgents] = useState<AgentUiMetadataView[]>([]);
  const [budgets, setBudgets] = useState<BudgetStatus[]>([]);

  useEffect(() => {
    dashboardMounted.current = true;
    return () => {
      dashboardMounted.current = false;
      dashboardQueued.current = false;
      requestGeneration.current += 1;
    };
  }, []);

  useEffect(() => {
    Promise.all([listAgentRegistry(), getAgentBudgets()])
      .then(([registry, statuses]) => {
        const supported = registry.filter((agent) => agent.admission === "supported");
        setAgents(supported);
        setBudgets(statuses);
      })
      .catch((error) => showError(humanizeAppError(error), "usage-budget-status"));
  }, [showError]);

  useEffect(() => {
    if (!embedded) return;
    let cancelled = false;
    getLocalUsageSources().then((sources) => {
      if (!cancelled) setNativeSources(sources);
    }).catch((error) => {
      if (!cancelled) showError(humanizeAppError(error), "usage-local-sources");
    });
    return () => { cancelled = true; };
  }, [embedded, showError]);

  const requestKey = JSON.stringify([since, activeGroup, agentFilter, upstreamFilter, modelFilter, source, sourceRevision]);
  currentDashboardKey.current = requestKey;
  const loadDashboard = useCallback(async () => {
    if (dashboardInFlight.current) {
      dashboardQueued.current = true;
      if (requestKey !== activeDashboardKey.current) requestGeneration.current += 1;
      return;
    }
    const generation = ++requestGeneration.current;
    dashboardInFlight.current = true;
    activeDashboardKey.current = requestKey;
    setRefreshing(true);
    const requestStartedAt = Date.now();
    const finishReport = (asOfMs: number) => {
      if (document.activeElement === retryButton.current) refreshButton.current?.focus();
      setTrendAsOfMs(Number.isFinite(new Date(asOfMs).getTime()) ? asOfMs : requestStartedAt);
      setFailure(null);
    };
    const isCurrent = () => dashboardMounted.current
      && generation === requestGeneration.current && currentDashboardKey.current === requestKey;
    const trendBy = since === "24h" || since === "today" ? "hour" : "day";
    try {
      if (embedded) {
        const next = await getUsageDashboard({
          since, group_by: activeGroup, source, agent_id: agentFilter || null,
          upstream: upstreamFilter || null, model: modelFilter || null,
        });
        if (!isCurrent()) return;
        finishReport(next.report_as_of_ms ?? requestStartedAt);
        setData(next.usage);
        setTrend(next.trend);
        setUpstreams(next.upstreams);
        setModels(next.models);
        setModelAgents(next.model_agents ?? {});
        setAgentTrend(next.trend_agents ?? []);
        setModelTrend(next.trend_models ?? []);
        setLoadedDashboardKey(requestKey);
        setCodexHistoryPartial(next.codex_history_partial === true);
        setClaudeHistoryPartial(next.claude_history_partial === true);
        setAntigravityHistoryPartial(next.antigravity_history_partial === true);
        setClaudeLegacyCorrelationPartial(next.claude_legacy_correlation_partial === true);
        if (upstreamFilter && !next.upstreams.includes(upstreamFilter)) {
          setUpstreamFilter("");
          setModelFilter("");
        } else if (modelFilter && !next.models.includes(modelFilter)) {
          setModelFilter("");
        }
        return;
      }
      const settled = await Promise.allSettled([
        getStats(since, activeGroup, agentFilter || null, null, upstreamFilter || null, modelFilter || null),
        getStats(since, trendBy, agentFilter || null, null, upstreamFilter || null, modelFilter || null),
        getStats(since, "upstream", agentFilter || null, null, null, null),
        getStats(since, "model", agentFilter || null, null, upstreamFilter || null, null),
      ]);
      const failure = settled.find(
        (result): result is PromiseRejectedResult => result.status === "rejected",
      );
      if (failure) throw failure.reason;
      const [nextData, nextTrend, upstreamData, modelData] = settled.map(
        (result) => (result as PromiseFulfilledResult<StatsView>).value,
      );
      if (!isCurrent()) return;
      finishReport(requestStartedAt);
      const nextUpstreams = upstreamData.groups.map(([name]) => name).filter((name) => name !== "(unrouted)");
      const nextModels = modelData.groups.map(([name]) => name).filter((name) => name !== "(unrouted)");
      setData(nextData);
      setTrend(nextTrend);
      setUpstreams(nextUpstreams);
      setModels(nextModels);
      setLoadedDashboardKey(requestKey);
      if (upstreamFilter && !nextUpstreams.includes(upstreamFilter)) {
        setUpstreamFilter("");
        setModelFilter("");
      } else if (modelFilter && !nextModels.includes(modelFilter)) {
        setModelFilter("");
      }
    } catch (error) {
      if (isCurrent()) setFailure({ key: requestKey, message: humanizeAppError(error) });
    } finally {
      if (isCurrent()) setRefreshing(false);
      dashboardInFlight.current = false;
      if (dashboardMounted.current && dashboardQueued.current) {
        dashboardQueued.current = false;
        queueMicrotask(() => {
          if (dashboardMounted.current) void latestDashboardLoader.current();
        });
      }
    }
  }, [activeGroup, agentFilter, embedded, modelFilter, requestKey, since, source, upstreamFilter]);
  latestDashboardLoader.current = loadDashboard;

  useEffect(() => {
    setModelInteraction(null);
    void loadDashboard();
  }, [loadDashboard]);

  useEffect(() => {
    if (!refreshInterval) return undefined;
    const timer = window.setInterval(() => void loadDashboard(), refreshInterval);
    return () => window.clearInterval(timer);
  }, [loadDashboard, refreshInterval]);

  const data = loadedDashboardKey === requestKey ? lastData : null;
  const err = failure?.key === requestKey ? failure.message : "";
  const loading = !data && !err;
  const aggregate = data?.total ?? EMPTY_AGG;
  const tokenTotal = tokenMetric(aggregate, "total");
  const totalTokens = tokenTotal.value;
  const hasFilters = Boolean(agentFilter || upstreamFilter || modelFilter);
  const displayName = (id: string) =>
    id === "(unrouted)" ? groupDisplayName(id, "agent", copy)
      : agents.find((agent) => agent.agent_id === id)?.display_name
      ?? NATIVE_USAGE_AGENTS.find((agent) => agent.id === id)?.label ?? id;
  const selectedBudgets = agentFilter
    ? budgets.filter((budget) => budget.agent_id === agentFilter)
    : budgets;
  const groupLabel = groups.find((group) => group.value === activeGroup)?.label
    ?? copy("Details", "明细", "明細", "詳細");
  const visibleUpstreams = useMemo(() => upstreams, [upstreams]);
  const visibleModels = useMemo(() => models, [models]);
  const agentOptions = agents.map((agent) => ({ value: agent.agent_id, label: agent.display_name }));
  for (const agent of NATIVE_USAGE_AGENTS) {
    if (nativeSources?.includes(agent.id) && !agentOptions.some((option) => option.value === agent.id)) {
      agentOptions.push({ value: agent.id, label: agent.label });
    }
  }
  const compactModelRanking = embedded && activeGroup === "model";
  const detailGroups = useMemo(() => compactModelRanking
    ? [...(data?.groups ?? [])].sort(([, left], [, right]) =>
      right.input_tokens + right.output_tokens - left.input_tokens - left.output_tokens)
    : data?.groups ?? [], [compactModelRanking, data]);
  const modelTones = useMemo(() => new Map(detailGroups.map(([name], index) => [name, index % 6])), [detailGroups]);
  const hasModelRanking = compactModelRanking && data?.by === "model";
  const highlightedModel = hasModelRanking ? modelInteraction?.model ?? null : null;
  const byModelTrend = hasModelRanking && modelTrend.length > 0;
  const byAgentTrend = !byModelTrend && embedded && since !== "all" && agentTrend.length > 0;
  const stackedTrend = byModelTrend || byAgentTrend;
  const shareLabel = copy("Recorded Token share", "已记录 Token 占比", "已記錄 Token 占比", "記録されたトークンの割合");
  const shareFormat = useMemo(() => new Intl.NumberFormat(language, { style: "percent", maximumFractionDigits: 1 }), [language]);

  const highlight = (model: string, kind: ModelInteraction["kind"]) => {
    setModelInteraction((current) => current?.model === model && current.kind === kind ? current : { model, kind });
  };
  const clearHighlight = (model: string, kind: ModelInteraction["kind"]) => {
    setModelInteraction((current) => current?.model === model && current.kind === kind ? null : current);
  };

  async function updateSource(agentId: NativeUsageAgent, enabled: boolean) {
    setSavingSource(true);
    setSourceError("");
    try {
      const next = await setLocalUsageSource(agentId, enabled);
      setNativeSources(next);
      if (!enabled && agentFilter === agentId && !agents.some((agent) => agent.agent_id === agentId)) {
        setAgentFilter("");
      }
      setSourceRevision((revision) => revision + 1);
    } catch (error) {
      setSourceError(humanizeAppError(error));
    } finally {
      setSavingSource(false);
    }
  }

  const trendSection = (
    <section className="usage-trend-panel">
      <header>
        <div>
          <div>
            <h2>{stackedTrend ? copy("Token trend", "Token 趋势", "Token 趨勢", "トークンの推移") : copy("Usage trend", "使用趋势", "使用趨勢", "使用トレンド")}</h2>
            <p>{sinceOptions.find((range) => range.value === since)?.label} · {since === "24h" || since === "today"
              ? copy("Hourly", "按小时", "按小時", "時間単位")
              : copy("Daily", "按天", "按天", "日単位")}
              {byModelTrend && copy(" · By model", " · 按模型", " · 按模型", " · モデル別")}</p>
          </div>
        </div>
        {!stackedTrend && <span className="usage-dual-axis-note">{copy("Left: tokens · Right: cost", "左轴 Token · 右轴成本", "左軸 Token · 右軸成本", "左軸 Token · 右軸コスト")}</span>}
      </header>
      {stackedTrend ? <UsageStackedTrend
        key={byModelTrend ? "model" : "agent"}
        groups={trend?.groups ?? []}
        points={byModelTrend ? modelTrend : agentTrend}
        range={since as UsageTrendRange}
        nowMs={trendAsOfMs}
        displayName={byModelTrend ? (name) => groupDisplayName(name, "model", copy) : displayName}
        modelView={byModelTrend ? { tones: modelTones, highlight: highlightedModel } : undefined}
      /> : <>
        <div className="usage-chart-legend">
        <span><i className="tone-input" />{inputLabel(aggregate, copy)}</span>
        <span><i className="tone-output" />{copy("Output", "输出", "輸出", "出力")}</span>
        <span><i className="tone-cache-write" />{copy("Cache write", "缓存写入", "快取寫入", "キャッシュ書き込み")}</span>
        <span><i className="tone-cache-read" />{copy("Cache hit", "缓存命中", "快取命中", "キャッシュヒット")}</span>
        <span><i className="tone-cost" />{copy("Cost", "成本", "成本", "コスト")}</span>
        </div>
        <UsageTrendChart groups={trend?.groups ?? []} range={since as UsageTrendRange} nowMs={trendAsOfMs} />
      </>}
    </section>
  );

  return (
    <section className={`usage-page ${embedded ? "usage-page-embedded" : ""}`} aria-label={embedded
      ? copy("Model usage", "模型用量", "模型用量", "モデルの使用量") : undefined}>
      {!embedded && <header className="usage-page-head">
        <div>
          {onBack && <PageBackButton onClick={onBack} />}
          <h1>{copy("Usage", "用量统计", "用量", "使用状況")}</h1>
          <p>{copy(
            "Review model usage, cost, and reliability. Only local request metadata is aggregated; prompt and response content is never included.",
            "查看 AI 模型的消耗、成本与稳定性。只聚合本地请求元数据，不含 prompt 或 response 内容。", "檢視模型用量、成本與穩定性。只彙整本機請求的中繼資料，不包含提示詞或回應內容。", "モデルの使用状況、コスト、信頼性を確認します。集計対象はローカルのリクエストメタデータのみで、プロンプトやレスポンスの内容は含まれません。"
          )}</p>
        </div>
      </header>}

      {embedded && <div className="usage-dashboard-heading">
          <h2>{copy("Model usage", "模型用量", "模型用量", "モデルの使用量")}</h2>
          <div className="usage-dashboard-actions">
            <div className="usage-segmented" role="group" aria-label={copy("Time range", "时间范围", "時間範圍", "時間範囲")}>
              {sinceOptions.map((range) => <button type="button" key={range.value}
                aria-pressed={since === range.value} className={since === range.value ? "active" : ""}
                onClick={() => setSince(range.value)}>{range.label}</button>)}
            </div>
            {nativeSources != null && <>
              <CompactCombobox
                ariaLabel={copy("Usage source", "用量来源", "用量來源", "使用量の取得元")}
                minMenuWidth={176}
                value={source}
                options={[
                  { value: "combined", label: copy("All sources", "全部来源", "全部來源", "すべての取得元") },
                  { value: "gateway", label: copy("TS gateway", "TS 网关", "TS 閘道", "TS ゲートウェイ") },
                  { value: "local", label: copy("Local direct", "本机直连", "本機直接接続", "ローカル直接接続") },
                ]}
                onChange={(value) => { setSource(value as UsageSource); setUpstreamFilter(""); setModelFilter(""); }}
              />
              <Dialog onOpenChange={(open) => { if (open) setSourceError(""); }}>
                <DialogTrigger asChild>
                  <Button variant="outline" size="sm" type="button">{copy("Usage source settings", "用量来源设置", "用量來源設定", "使用量の取得元設定")}</Button>
                </DialogTrigger>
                <DialogContent closeLabel={copy("Close", "关闭", "關閉", "閉じる")}>
                  <DialogHeader>
                    <DialogTitle>{copy("Local session usage", "本机会话用量", "本機工作階段用量", "ローカルセッションの使用量")}</DialogTitle>
                    <DialogDescription>{copy(
                      "Read up to 30 days of local usage metadata for the clients you enable.",
                      "开启后读取最近 30 天的时间、模型和 Token 等用量字段。",
                      "啟用後讀取最近 30 天的時間、模型和 Token 等用量欄位。",
                      "有効にしたクライアントから過去 30 日間の使用量メタデータを読み取ります。",
                    )}</DialogDescription>
                  </DialogHeader>
                  {NATIVE_USAGE_AGENTS.map((agent) => (
                    <label className="usage-source-option" key={agent.id}>
                      <input type="checkbox" checked={nativeSources.includes(agent.id)} disabled={savingSource}
                        onChange={(event) => void updateSource(agent.id, event.target.checked)} />
                      {agent.label}
                    </label>
                  ))}
                  {sourceError && <p role="alert">{sourceError}</p>}
                </DialogContent>
              </Dialog>
            </>}
          </div>
      </div>}
      <div className="usage-filter-disclosure">
        <div className="usage-filter-actions">
          <button
            className="usage-filter-toggle"
            type="button"
            aria-label={copy("Filters", "筛选", "篩選", "フィルター")}
            aria-expanded={filtersOpen}
            aria-controls="usage-filter-panel"
            onClick={() => setFiltersOpen((current) => !current)}
          >
            <SlidersHorizontal aria-hidden="true" />
            <strong>{copy("Filters", "筛选", "篩選", "フィルター")}</strong>
            {!embedded && <span aria-hidden="true">{sinceOptions.find((range) => range.value === since)?.label}</span>}
            {hasFilters && <em aria-hidden="true">{[agentFilter, upstreamFilter, modelFilter].filter(Boolean).length}</em>}
          </button>
          <button
            ref={refreshButton}
            className={`usage-refresh-button usage-refresh-button-visible ${refreshing ? "busy" : ""}`}
            type="button"
            aria-label={copy("Refresh usage", "刷新用量", "重新整理用量", "使用状況を更新")}
            aria-busy={refreshing}
            title={copy("Refresh current usage data", "刷新当前用量数据", "重新整理目前用量資料", "現在の使用状況データを更新")}
            aria-disabled={loading || refreshing}
            onClick={() => { if (!loading && !refreshing) void loadDashboard(); }}
          >
            <RefreshCw aria-hidden="true" />
            <span>{refreshing
              ? copy("Refreshing", "刷新中", "重新整理中", "更新中")
              : copy("Refresh", "刷新", "重新整理", "更新")}</span>
          </button>
        </div>
        {hasFilters && (
          <button className="usage-clear-filters" type="button" onClick={() => { setAgentFilter(""); setUpstreamFilter(""); setModelFilter(""); }}>
            {copy("Clear filters", "清除筛选", "清除篩選", "フィルタをクリア")}
          </button>
        )}
      </div>

      {filtersOpen && <div id="usage-filter-panel" className="usage-toolbar" aria-label={copy("Usage filters", "用量筛选", "用量篩選", "使用状況フィルター")}>
        <div className="usage-filter-field">
          <span>Agent</span>
          <CompactCombobox
            ariaLabel={copy("Agent filter", "Agent 过滤", "Agent 篩選", "Agent フィルター")}
            value={agentFilter}
            options={[
              { value: "", label: copy("All Agents", "全部 Agent", "全部 Agent", "すべての Agent") },
              ...agentOptions,
            ]}
            onChange={(value) => {
              setAgentFilter(value);
              setUpstreamFilter("");
              setModelFilter("");
            }}
          />
        </div>
        <div className="usage-filter-field">
          <span>{copy("Provider", "供应商", "供應商", "プロバイダー")}</span>
          <CompactCombobox
            ariaLabel={copy("Provider filter", "供应商过滤", "供應商篩選", "プロバイダー フィルター")}
            value={upstreamFilter}
            options={[
              { value: "", label: copy("All providers", "全部供应商", "所有供應商", "すべてのプロバイダー") },
              ...visibleUpstreams.map((upstream) => ({ value: upstream, label: upstreamDisplayName(upstream, providers) })),
            ]}
            onChange={(value) => {
              setUpstreamFilter(value);
              setModelFilter("");
            }}
          />
        </div>
        <div className="usage-filter-field">
          <span>{copy("Model", "模型", "模型", "モデル")}</span>
          <CompactCombobox
            ariaLabel={copy("Model filter", "模型过滤", "模型過濾", "モデルフィルター")}
            value={modelFilter}
            options={[
              { value: "", label: copy("All models", "全部模型", "所有模型", "すべてのモデル") },
              ...visibleModels.map((model) => ({ value: model, label: model })),
            ]}
            onChange={setModelFilter}
          />
        </div>
        <div className="usage-refresh-control">
          <div className="usage-filter-field usage-refresh-select">
            <span>{copy("Auto-refresh", "自动刷新", "自動重新整理", "自動リフレッシュ")}</span>
            <CompactCombobox
              ariaLabel={copy("Auto-refresh", "自动刷新", "自動重新整理", "自動リフレッシュ")}
              value={String(refreshInterval)}
              options={[
                { value: "0", label: copy("Off", "关闭", "關閉", "オフ") },
                { value: "30000", label: copy("30 seconds", "30 秒", "30 秒", "30 秒") },
                { value: "60000", label: copy("60 seconds", "60 秒", "60 秒", "60 秒") },
              ]}
              onChange={(value) => setRefreshInterval(Number(value))}
            />
          </div>
        </div>
        {!embedded && <div className="usage-filter-field usage-range-select">
          <span>{copy("Time range", "时间范围", "時間範圍", "時間範囲")}</span>
          <CompactCombobox
            ariaLabel={copy("Time range", "时间范围", "時間範圍", "時間範囲")}
            value={since}
            options={sinceOptions}
            onChange={setSince}
          />
        </div>}
      </div>}

      {err && (
        <div className="banner err usage-error">
          <span role="alert">{err}</span>
          <Button ref={retryButton} type="button" size="sm" variant="outline"
            aria-disabled={refreshing} aria-busy={refreshing}
            onClick={() => { if (!refreshing) void loadDashboard(); }}>
            {copy("Retry", "重试", "重試", "再試行")}
          </Button>
        </div>
      )}
      {data && codexHistoryPartial && source !== "gateway" && (
        <div className="banner warn" role="status">{copy(
          "Some Codex logs could not be read. Displayed usage and cost may be low.",
          "Codex 本地日志未读完，当前用量和费用可能偏低。",
          "Codex 本機日誌未讀完，目前用量和費用可能偏低。",
          "一部の Codex ログを読み込めなかったため、使用量と費用が少なく表示される場合があります。",
        )}</div>
      )}
      {data && claudeHistoryPartial && source !== "gateway" && (
        <div className="banner warn" role="status">{copy(
          "Some local Claude Code logs were not read. Usage and cost may be incomplete.",
          "部分 Claude Code 本地日志未读完，当前用量和费用可能偏低。",
          "部分 Claude Code 本機日誌未讀完，目前用量和費用可能偏低。",
          "一部の Claude Code ログを読み込めなかったため、使用量と費用が少なく表示される場合があります。",
        )}</div>
      )}
      {data && antigravityHistoryPartial && source !== "gateway" && (
        <div className="banner warn" role="status">{copy(
          "Some Antigravity data could not be read safely. Usage may be incomplete.",
          "部分 Antigravity 数据暂时无法安全读取，当前用量可能偏低。",
          "部分 Antigravity 資料暫時無法安全讀取，目前用量可能偏低。",
          "一部の Antigravity データを安全に読み込めなかったため、使用量が少なく表示される場合があります。",
        )}</div>
      )}
      {data && claudeLegacyCorrelationPartial && source !== "gateway" && (
        <div className="banner warn" role="status">{source === "combined" ? copy(
          "Some Claude Code requests could not be matched to gateway records. Combined usage may count them twice.",
          "部分 Claude Code 请求无法与网关记录对应，合并用量可能会重复计算这些请求。",
          "部分 Claude Code 請求無法與閘道記錄對應，合併用量可能會重複計算這些請求。",
          "一部の Claude Code リクエストをゲートウェイの記録と照合できませんでした。合計使用量に重複して含まれる場合があります。",
        ) : copy(
          "Some Claude Code records could not be matched to gateway records. Local usage may include gateway requests.",
          "部分 Claude Code 记录无法与网关记录对应，本机直连可能包含经过网关的请求。",
          "部分 Claude Code 記錄無法與閘道記錄對應，本機直連可能包含經過閘道的請求。",
          "一部の Claude Code の記録を照合できませんでした。ローカル使用量にゲートウェイ経由のリクエストが含まれる場合があります。",
        )}</div>
      )}

      {loading ? (
        <div className="usage-loading" aria-label={copy("Loading usage", "正在加载用量", "正在載入用量", "使用状況を読み込み中")}>
          <div /><div /><div />
        </div>
      ) : data?.empty ? (
        <div className="usage-empty panel">
          <span aria-hidden="true">⌁</span>
          <h2>{embedded
            ? codexHistoryPartial
              ? copy("No usage read in this selection", "当前范围暂未读到用量", "目前範圍暫未讀到用量", "選択した範囲の使用量をまだ読み込めていません")
              : copy("No usage in this selection", "当前范围没有用量", "目前範圍沒有用量", "選択した範囲に使用量がありません")
            : copy("No local usage records yet", "还没有本地用量记录", "還沒有本地用量記錄", "まだローカルの使用状況記録がありません")}</h2>
          {!embedded && <p>{copy(
            "Enable Local metrics in Settings, start the proxy, and complete a model request to create usage statistics.",
            "在“设置 · 本地指标”中开启记录，启动代理并完成一次模型请求后，这里会生成统计。", "在「設定 · 本地指標」中啟用記錄，啟動代理並完成一次模型請求後，這裡會生成統計。", "「設定 · ローカルメトリクス」で記録を有効にし、プロキシを起動してモデルリクエストを1回実行すると、ここに統計が生成されます。"
          )}</p>}
        </div>
      ) : data && (
        <>
          {!embedded && trendSection}

          <section className="usage-hero" aria-label={copy("Usage overview", "用量总览", "用量總覽", "使用状況概要")}>
            <div className="usage-primary-metric">
              <ToneIcon type="token" />
              <div>
                <span>Token</span>
                <strong title={totalTokens?.toLocaleString(language)}>
                  {totalTokens == null ? copy("Not reported", "未上报", "未回報", "未報告") : overviewTokenCount(totalTokens, language)}
                </strong>
                <small>{aggregate.legacy_input_requests > 0
                  ? copy("reported input + output", "上游输入 + 输出", "上游輸入 + 輸出", "報告された入力 + 出力")
                  : copy("input + output", "输入 + 输出", "輸入 + 輸出", "入力 + 出力")}
                  {totalTokens != null && !tokenTotal.complete && copy(" · Partially reported", " · 部分上报", " · 部分回報", " · 一部報告")}
                </small>
              </div>
            </div>
            <div className="usage-kpi-grid">
              <div>
                <ToneIcon type="request" />
                <span>{copy("Requests", "请求", "請求", "リクエスト")}</span>
                <strong title={(aggregate.local_session_requests ?? 0) > 0 ? copy(
                  "Includes local session usage records", "包含本机会话用量记录", "包含本機工作階段用量記錄", "ローカルセッションの使用量レコードを含みます",
                ) : undefined}>{aggregate.requests.toLocaleString(language)}</strong>
              </div>
              <div>
                <ToneIcon type="cost" />
                <span>{copy("Cost", "费用", "費用", "費用")}</span>
                <strong title={usageCoverageLabel(aggregate, copy)}>{usageCost(aggregate)}</strong>
                {(aggregate.estimated_cost_requests ?? 0) > 0 && (
                  <small className="usage-cost-note" title={copy(
                    "Local usage is estimated from model token prices. Subscription charges and discounts are separate.",
                    "本机会话按模型 Token 单价估算。订阅费用和折扣另计。",
                    "本機工作階段按模型 Token 單價估算。訂閱費用與折扣另計。",
                    "ローカル使用量はモデルのトークン単価で試算します。購読料金や割引は別です。",
                  )}>{(aggregate.actual_cost_requests ?? 0) > 0
                    ? copy("Includes API estimates", "含 API 估算", "含 API 估算", "API 試算を含む")
                    : copy("API reference estimate", "API 参考估算", "API 參考估算", "API 参考試算")}
                  </small>
                )}
              </div>
              <div>
                <Database className="usage-tone-icon cache" aria-hidden="true" />
                <span>{copy("Cache hit rate", "缓存命中率", "快取命中率", "キャッシュヒット率")}</span>
                <strong>{cacheRate(aggregate)}</strong>
              </div>
            </div>
          </section>

          <section className="usage-composition-panel">
            <TokenRail aggregate={aggregate} />
            {aggregate.unpriced_requests > 0 && (
              <div className="usage-unpriced-note">
                {copy(
                  `${aggregate.priced_requests}/${aggregate.requests} priced`,
                  `${aggregate.priced_requests}/${aggregate.requests} 次请求已计价`,
                  `${aggregate.priced_requests}/${aggregate.requests} 次請求已計價`,
                  `${aggregate.priced_requests}/${aggregate.requests} 件のコストあり`
                )} · {usageCoverageLabel(aggregate, copy)}
                {onOpenManagement && costCoverage(aggregate).missingPrice > 0 && <Button variant="link" size="sm" className="h-auto p-0" onClick={onOpenManagement}>
                  {copy("Configure prices", "补充价格", "補充價格", "価格を設定")}
                </Button>}
              </div>
            )}
          </section>

          {embedded && trendSection}
        </>
      )}

      {lastData && !lastData.empty && (
          <section className="usage-detail-panel">
            <header>
              <div>
                <div><h2>{embedded && activeGroup === "model" ? copy("Model ranking", "模型排行", "模型排名", "モデルランキング") : copy("Contribution details", "贡献明细", "貢獻明細", "貢献明細")}</h2><p>{groupLabel} · {copy("Current filters", "当前筛选范围", "當前篩選範圍", "現在のフィルタ")}</p></div>
              </div>
              <div className="usage-segmented" role="tablist" aria-label={copy("Aggregation view", "统计视角", "統計視角", "統計ビュー")}>
                {groups.map((group, index) => (
                  <button
                    key={group.value}
                    type="button"
                    role="tab"
                    aria-selected={activeGroup === group.value}
                    tabIndex={activeGroup === group.value ? 0 : -1}
                    className={activeGroup === group.value ? "active" : ""}
                    onClick={() => setActiveGroup(group.value)}
                    onKeyDown={(event) => handleGroupKeyDown(event, index)}
                  >
                    {group.shortLabel}
                  </button>
                ))}
              </div>
            </header>
            {data && !data.empty && <div className="usage-table-wrap">
              <table className={`usage-table${compactModelRanking ? " usage-model-ranking" : ""}`}>
                <thead><tr>
                  <th>{groupLabel}</th>
                  {compactModelRanking ? <th>Agent</th> : <>
                    <th>{copy("Requests", "请求", "請求", "リクエスト")}</th>
                    <th>{copy("Success rate", "成功率", "成功率", "成功率")}</th>
                  </>}
                  <th>Token</th>
                  {!compactModelRanking && <th>p95</th>}
                  <th>{copy("Cost", "费用", "費用", "費用")}</th>
                </tr></thead>
                <tbody>
                  {detailGroups.map(([name, item], index) => {
                    const modelTokens = hasModelRanking ? tokenMetric(item, "total").value : null;
                    const share = modelTokens != null && totalTokens != null && totalTokens > 0
                      ? shareFormat.format(modelTokens / totalTokens) : null;
                    const shareId = share == null ? undefined : `${modelShareId}-${index}`;
                    return (
                      <tr key={name}
                        data-highlighted={highlightedModel === name ? "true" : undefined}
                        tabIndex={hasModelRanking ? 0 : undefined}
                        aria-describedby={shareId}
                        onMouseEnter={hasModelRanking ? () => highlight(name, "pointer") : undefined}
                        onMouseMove={hasModelRanking ? () => highlight(name, "pointer") : undefined}
                        onMouseLeave={hasModelRanking ? () => clearHighlight(name, "pointer") : undefined}
                        onFocus={hasModelRanking ? () => highlight(name, "focus") : undefined}
                        onBlur={hasModelRanking ? () => clearHighlight(name, "focus") : undefined}>
                        <td><span className="usage-row-mark" data-tone={byModelTrend ? modelTones.get(name) : undefined} />{activeGroup === "agent"
                          ? displayName(groupDisplayName(name, activeGroup, copy))
                          : activeGroup === "upstream" && name !== "(local-session)" ? upstreamDisplayName(name, providers) : groupDisplayName(name, activeGroup, copy)}</td>
                        {compactModelRanking ? <td className="usage-model-agents">{modelAgents[name]?.map(displayName).join(", ") || "—"}</td> : <>
                          <td>{item.requests.toLocaleString()}</td>
                          <td>{successRate(item)}</td>
                        </>}
                        <td title={usageText(item, "total", language, copy, true)}>
                          {usageText(item, "total", language, copy)}
                          {share != null && <span id={shareId} className="usage-model-share" aria-hidden={highlightedModel !== name} title={shareLabel}>
                            <span className="sr-only">{shareLabel} </span>{share}
                          </span>}
                        </td>
                        {!compactModelRanking && <td>{item.requests > (item.local_session_requests ?? 0) ? latency(item.p95_latency_ms) : "—"}</td>}
                        <td title={usageCoverageLabel(item, copy)}>
                          {item.cost_micros == null && !compactModelRanking ? copy("Unknown", "未知", "未知", "不明") : usageCost(item)}
                          {item.cost_micros != null && !costCoverage(item).complete && (
                            <small>{copy(" (partial)", "（部分）", "（部分）", "（一部）")}</small>
                          )}
                        </td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
              {data.groups.length === 0 && (
                <div className="usage-table-empty">{copy(
                  "No groups to display for this view.",
                  "当前视角没有可显示的分组。", "當前視角沒有可顯示的分組。", "現在のビューには表示可能なグループがありません。"
                )}</div>
              )}
            </div>}
          </section>
      )}

      {selectedBudgets.length > 0 && (
        <section className="usage-budget-overview">
          <header>
            <div><div><h2>{copy("Budget status", "预算状态", "預算狀態", "予算状態")}</h2><p>{copy("Alerts only; routing is unchanged", "仅提醒，不影响路由", "僅提醒；路由未變更", "アラートのみ；ルーティングは変更されていません")}</p></div></div>
            <span className="budget-observe-badge">OBSERVE ONLY</span>
          </header>
          <div className="usage-budget-list">
            {selectedBudgets.map((budget) => {
              const percent = Math.min(100, Math.max(0, budget.usage_percent));
              const warning = budget.usage_level !== "healthy" || ["expiring", "expired"].includes(budget.expiry_level);
              return (
                <div className={`usage-budget-row ${warning ? "warn" : ""}`} key={budget.agent_id}>
                  <div>
                    <strong>{budgetWarning(budget, displayName(budget.agent_id), copy)}</strong>
                    <small>{copy(
                      `Remaining ${formatBudgetAmount(budget.remaining_micros)} / Limit ${formatBudgetAmount(budget.limit_micros)}`,
                      `剩余 ${formatBudgetAmount(budget.remaining_micros)} / 上限 ${formatBudgetAmount(budget.limit_micros)}`, `剩餘 ${formatBudgetAmount(budget.remaining_micros)} / 上限 ${formatBudgetAmount(budget.limit_micros)}`, `残り ${formatBudgetAmount(budget.remaining_micros)} / 上限 ${formatBudgetAmount(budget.limit_micros)}`
                    )}</small>
                  </div>
                  <div className="usage-budget-progress"><span style={{ width: `${percent}%` }} /></div>
                  <em>{budget.usage_percent.toFixed(1)}%</em>
                </div>
              );
            })}
          </div>
        </section>
      )}

    </section>
  );
}
