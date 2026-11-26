import { upstreamDisplayName } from "./providerPresentation";
import { lazy, Suspense, useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  addKeyword,
  addManagedEnterpriseRoute,
  applyHomeRouteToAllAgents,
  deleteProfile,
  getCachedAgentViews,
  getRuntimeState,
  getState,
  listAgentRegistry,
  listFreeProviderPresets,
  listenServeState,
  listenStatusMenuNavigate,
  purgeDeletedProviders,
  removeKeyword,
  removeProvider,
  restoreProvider,
  restartAgentRoute,
  scanAgents,
  saveHomeRouteAsProfile,
  serveStart,
  serveStop,
  setAdminEndpoint,
  setDirectRoute,
  setLocalRouting,
  setQuotaAccounts,
  setQuotaPlanFull,
  setRoutingMode,
  setTier,
  verifyEnterpriseRoute,
  type AgentRouteView,
  type AgentUiMetadataView,
  type AgentView,
  type FreeProviderPresetView,
  type QuotaAccount,
  type ServeView,
  type StateView,
  type TierSlot,
} from "./api";
import { DraftNavigationBoundary, useDraftNavigation } from "./components/DraftNavigation";
import SubscriptionsDialog from "./components/SubscriptionsDialog";
import AppShell, { type AppView } from "./components/AppShell";
import FirstRunGuide, {
  FirstRunCompletionDialog,
  FirstRunTutorialPrompt,
  markFirstRunGuideDismissed,
  markFirstRunTutorialChoice,
  readFirstRunTutorialChoice,
  shouldOpenFirstRunGuide,
  shouldShowFirstRunTutorialPrompt,
  type FirstRunMicroStep,
  type FirstRunSetupStep,
} from "./components/FirstRunGuide";
import {
  readHiddenAgentIds,
  readShownUndetectedAgentIds,
  updateHiddenAgentIds,
  writeHiddenAgentIds,
  writeShownUndetectedAgentIds,
} from "./components/AgentVisibilityPreferences";
import {
  LanguageBoundary,
  localizedCopy,
  useLanguage,
  type Language,
} from "./components/LanguageProvider";
import { ThemeBoundary } from "./components/ThemeProvider";
import { ErrorToastBoundary, useErrorToast } from "./components/ErrorToast";
import AddProviderPage, {
  type FreeCatalogFilters,
  type ProviderCatalogMode,
  type RegularCatalogFilters,
} from "./pages/AddProviderPage";
import AgentsPage from "./pages/AgentsPage";
import AgentRoutePage from "./pages/AgentRoutePage";
const FreeProviderConfigPage = lazy(() => import("./pages/FreeProviderConfigPage"));
import HomePage from "./pages/HomePage";
import OverviewPage from "./pages/OverviewPage";
import ProvidersPage from "./pages/ProvidersPage";
const QuotaUsagePage = lazy(() => import("./pages/QuotaUsagePage"));
const SettingsHub = lazy(() => import("./pages/SettingsHub"));
const UsageWorkspace = lazy(() => import("./pages/UsageWorkspace"));
const BudgetPricingPage = lazy(() => import("./pages/BudgetPricingPage"));
import "./App.css";
import { humanizeAppError } from "./errors";
import { autoConnectCodexProvider } from "./codexAccountsApi";
import { resolveStatusMenuNavigation } from "./statusMenuNavigation";
import {
  AlertDialog,
  AlertDialogAction,
  AlertDialogCancel,
  AlertDialogContent,
  AlertDialogDescription,
  AlertDialogFooter,
  AlertDialogHeader,
  AlertDialogTitle,
} from "./components/ui/alert-dialog";

function errorText(error: unknown): string {
  return humanizeAppError(error);
}

function emptyAgentRoute(state: StateView): AgentRouteView {
  return {
    mode: "inherit",
    inherits_global: true,
    tiers: state.tiers,
    config_error: null,
    profile: null,
    routing_mode: state.routing_mode,
    direct_target: state.direct_target ?? null,
  };
}

function hasConnectedAgent(agents: AgentView[]): boolean {
  return agents.some((agent) =>
    agent.status === "CONNECTED"
      || agent.installations.some((installation) => installation.connected),
  );
}

const AGENT_REVEAL_CLEAR_MS = 520;

function firstIncompleteSetupStep(state: StateView, agents: AgentView[]): FirstRunSetupStep {
  if (!state.providers.some((provider) => provider.models.length > 0)) return "provider";
  const routeConfigured = state.routing_mode === "quota_first"
    ? (state.quota_accounts ?? []).some((account) => account.upstream && account.model)
    : state.routing_mode === "direct"
      ? Boolean(state.direct_target?.upstream && state.direct_target.model)
      : Object.values(state.tiers).every((tier) => tier.upstream && tier.model);
  const routeReady = routeConfigured
    && state.serve.app_runtime === "running"
    && state.serve.listener_reachable
    && state.serve.error === null
    && state.serve.running_revision === state.saved_revision
    && !state.config_dirty
    && state.config_error === null;
  if (!routeReady) return "route";
  return hasConnectedAgent(agents) ? "complete" : "agent";
}

export function firstRunRouteApplyComplete(
  state: StateView,
  targetRevision: number,
): boolean {
  return state.serve.phase === "running"
    && state.serve.app_runtime === "running"
    && state.serve.listener_reachable
    && state.serve.running_revision === state.saved_revision
    && state.saved_revision === targetRevision
    && state.serve.error === null
    && !state.config_dirty
    && state.config_error === null;
}

export function configSaveStatus(state: StateView, language: Language = "en"): string {
  if (state.config_dirty) return localizedCopy(
    language,
    "Unsaved changes",
    "有未保存更改",
    "有未儲存的變更",
    "未保存の変更があります",
  );
  const runtimeHealthy = state.serve.app_runtime === "running" && state.serve.listener_reachable;
  if (runtimeHealthy && state.serve.running_revision !== state.saved_revision) {
    return localizedCopy(
      language,
      "Saved, not applied",
      "已保存尚未应用",
      "已儲存但尚未套用",
      "保存済み、未適用",
    );
  }
  if (runtimeHealthy && state.serve.running_revision === state.saved_revision) {
    return localizedCopy(
      language,
      `Running revision ${state.saved_revision}`,
      `运行中 revision ${state.saved_revision}`,
      `執行中 revision ${state.saved_revision}`,
      `実行中の revision ${state.saved_revision}`,
    );
  }
  return localizedCopy(language, "No changes", "无改动", "沒有變更", "変更はありません");
}

export function firstProviderDefaultTarget(
  previousProviderCount: number,
  next: StateView,
): { upstream: string; model: string } | null {
  if (previousProviderCount !== 0 || next.direct_target?.upstream || next.direct_target?.model) return null;
  const provider = next.providers[0];
  const model = provider?.models[0];
  return provider && model ? { upstream: provider.name, model } : null;
}

function StartupHome({ error, onReload }: { error: string; onReload: () => void }) {
  const { copy } = useLanguage();
  const failed = Boolean(error);
  const statusLabel = failed
    ? copy("Unable to check local Agents", "无法检查本机 Agent", "無法檢查本機 Agent", "ローカルのエージェントを確認できません")
    : copy("Checking local Agents", "正在检查本机 Agent", "正在檢查本機 Agent", "ローカルのエージェントを確認中");

  return (
    <div className="startup-home agent-workspace-page">
      <header className="startup-heading">
        <div>
          <h1>{copy("Agent connection", "Agent 接入", "Agent 連線", "エージェント接続")}</h1>
          <p>{copy(
            "Discovering local Agents and preparing connection details.",
            "正在发现本机 Agent 并准备接入详情。", "正在發現本機 Agent 並準備連線細節。", "ローカルのエージェントを検出中で、接続の詳細を準備しています。"
          )}</p>
        </div>
      </header>

      <div className="startup-layout">
        <section
          className="startup-agent-card"
          aria-label={copy("Detected Agents", "发现 Agents", "檢測到的 Agent", "検出されたエージェント")}
        >
          <header className="startup-agent-card-header">
            <div>
              <h2>{copy("Detected Agents", "发现 Agents", "檢測到的 Agent", "検出されたエージェント")}</h2>
            </div>
            <span className="startup-count" aria-hidden="true">—</span>
          </header>
          <div className="startup-agent-card-body">
            <p className="startup-agent-pending-copy">{copy(
              "Detected Agents appear together when this startup check finishes.",
              "启动检查完成后，已发现的 Agent 会一次性出现。", "此啟動檢查完成後，檢測到的 Agent 會一次性出現。", "この起動チェックが完了すると、検出されたエージェントが一括して表示されます。"
            )}</p>
          </div>
        </section>

        <section
          className={`startup-status-panel${failed ? " startup-status-panel-failed" : ""}`}
          role="status"
          aria-live="polite"
          aria-busy={!failed}
          aria-label={statusLabel}
        >
          <h2>{statusLabel}</h2>
          <p>{failed
            ? copy(
                "The startup check did not complete. No empty Agent result has been applied.",
                "启动检查未完成，当前不会把失败结果当作空 Agent 列表。", "啟動檢查未完成，當前不會把失敗結果當作空 Agent 清單。", "起動チェックが完了していません。現在、失敗結果を空のエージェントリストとして扱いません。"
              )
            : copy(
                "Verifying installation locations, versions, and local configuration. This runs once per launch.",
                "正在核对安装位置、版本与本地配置；每次启动只执行一次。", "正在核對安裝位置、版本與本地配置；每次啟動只執行一次。", "インストール場所、バージョン、ローカル設定を確認しています。起動ごとに1回実行します。"
              )}</p>
          {!failed && (
            <div className="startup-discovery-track" aria-hidden="true">
              <span>{copy("ENTRY", "入口", "入口", "エントリ")}</span>
              <i><b /></i>
              <span>AGENT</span>
            </div>
          )}
          {failed && (
            <div className="startup-failure-actions">
              <p className="startup-error-detail">{error}</p>
              <button className="startup-reload-button" type="button" onClick={onReload}>
                {copy("Reload Token Station", "重新进入 Token Station", "重新進入 Token Station", "Token Station に再接続")}
              </button>
            </div>
          )}
        </section>
      </div>
    </div>
  );
}

export type StartupOutcome = "ready" | "actionable-error";

interface AppProps {
  onStartupSettled?: (outcome: StartupOutcome) => void;
  launchComplete?: boolean;
}

function StationApp({ onStartupSettled, launchComplete = true }: AppProps) {
  const { language, copy } = useLanguage();
  const { dismissToast, showError, showInfo, showSuccess } = useErrorToast();
  const [state, setState] = useState<StateView | null>(null);
  const confirmNavigation = useDraftNavigation();
  const [view, setView] = useState<AppView>("overview");
  const [modelEntryOpen, setModelEntryOpen] = useState(false);
  const [subscriptionsOpen, setSubscriptionsOpen] = useState(false);
  const [directRouteDraftDirty, setDirectRouteDraftDirty] = useState(false);
  const [pendingNavigation, setPendingNavigation] = useState<AppView | null>(null);
  const [hiddenAgentIds, setHiddenAgentIds] = useState<Set<string>>(readHiddenAgentIds);
  const hiddenAgentIdsRef = useRef(hiddenAgentIds);
  const [shownUndetectedAgentIds, setShownUndetectedAgentIds] = useState<Set<string>>(
    readShownUndetectedAgentIds,
  );
  const shownUndetectedAgentIdsRef = useRef(shownUndetectedAgentIds);
  const [registry, setRegistry] = useState<AgentUiMetadataView[]>([]);
  const [agents, setAgents] = useState<AgentView[]>([]);
  const [revealingAgentIds, setRevealingAgentIds] = useState<ReadonlySet<string>>(
    () => new Set(),
  );
  const [selectedInstallationPaths, setSelectedInstallationPaths] = useState<Record<string, string>>({});
  const [scanBusy, setScanBusy] = useState(false);
  const [scanSucceeded, setScanSucceeded] = useState(false);
  const [busy, setBusy] = useState(false);
  const [serveBusy, setServeBusy] = useState(false);
  const [freeProviderBusy, setFreeProviderBusy] = useState(false);
  const [error, setError] = useState("");
  const [freePresets, setFreePresets] = useState<FreeProviderPresetView[]>([]);
  const [freeCatalogLoading, setFreeCatalogLoading] = useState(false);
  const [freeCatalogError, setFreeCatalogError] = useState("");
  const [freeCatalogFilters, setFreeCatalogFilters] = useState<FreeCatalogFilters>({
    query: "",
    offer: "all",
    region: "all",
  });
  const [providerCatalogMode, setProviderCatalogMode] = useState<ProviderCatalogMode>("regular");
  const [firstRunTutorialPromptOpen, setFirstRunTutorialPromptOpen] = useState(false);
  const [firstRunGuideOpen, setFirstRunGuideOpen] = useState(false);
  const [firstRunSetupStep, setFirstRunSetupStep] = useState<FirstRunSetupStep | null>(null);
  const [firstRunMicroStep, setFirstRunMicroStep] = useState<FirstRunMicroStep | null>(null);
  const [firstRunCompletion, setFirstRunCompletion] = useState<"connected" | "skipped" | null>(null);
  const [regularCatalogFilters, setRegularCatalogFilters] = useState<RegularCatalogFilters>({
    query: "",
    region: "all",
  });
  const busyRef = useRef(false);
  const scanBusyRef = useRef(false);
  const detectedAgentIdsRef = useRef<Set<string>>(new Set());
  const cachedAgentRefreshGenerationRef = useRef(0);
  const observedServeRef = useRef<{ ready: boolean; instanceId: string | null; phase: ServeView["phase"] } | null>(null);
  const agentConnectInFlightRef = useRef(false);
  const deferredAgentRefreshRef = useRef(false);
  const pendingServeRef = useRef<ServeView | null>(null);
  const runtimeEventGeneration = useRef(0);
  const viewRef = useRef(view);
  const lastConnectionAgentIdRef = useRef<string | null>(null);
  const viewHistoryRef = useRef<AppView[]>([]);
  const navigateRef = useRef<(next: AppView) => void>(() => undefined);
  const continueEditingRef = useRef<HTMLButtonElement>(null);
  const pendingApplyRevisionRef = useRef<number | null>(null);
  const pendingServeActionRef = useRef<"start" | "stop" | null>(null);
  const firstRunGuideCheckedRef = useRef(false);
  const startupRequestsRef = useRef<{
    state: Promise<StateView>;
    discovery: Promise<
      { ok: true; value: [AgentUiMetadataView[], AgentView[]] }
      | { ok: false; caught: unknown }
    >;
  } | null>(null);
  const startupStateAppliedRef = useRef(false);
  const startupAgentsAppliedRef = useRef(false);
  const codexDiscoveryRef = useRef<Promise<StateView | null> | null>(null);
  const codexDiscoveryAppliedRef = useRef(false);
  const startupSettledRef = useRef(false);
  const agentRevealTimerRef = useRef<number | null>(null);

  const revealAgents = useCallback((agentIds: string[]) => {
    if (agentIds.length === 0) return;
    if (agentRevealTimerRef.current !== null) {
      window.clearTimeout(agentRevealTimerRef.current);
    }
    setRevealingAgentIds(new Set(agentIds));
    agentRevealTimerRef.current = window.setTimeout(() => {
      agentRevealTimerRef.current = null;
      setRevealingAgentIds(new Set());
    }, AGENT_REVEAL_CLEAR_MS);
  }, []);

  useEffect(() => () => {
    if (agentRevealTimerRef.current !== null) {
      window.clearTimeout(agentRevealTimerRef.current);
    }
  }, []);

  useEffect(() => {
    if (startupSettledRef.current || (!state && !error)) return;
    startupSettledRef.current = true;
    onStartupSettled?.(state ? "ready" : "actionable-error");
  }, [error, onStartupSettled, state]);

  const orderedRegistry = useMemo(
    () => registry
      .map((metadata, index) => ({ metadata, index }))
      .filter(({ metadata }) =>
        metadata.admission === "supported",
      )
      .sort((left, right) =>
        (left.metadata.ui_order ?? Number.MAX_SAFE_INTEGER)
          - (right.metadata.ui_order ?? Number.MAX_SAFE_INTEGER)
        || left.index - right.index)
      .map(({ metadata }) => metadata),
    [registry],
  );
  viewRef.current = view;
  const visibleAgentIds = useMemo(
    () => new Set(orderedRegistry
      .filter((metadata) => !hiddenAgentIds.has(metadata.agent_id) && (
        detectedAgentIdsRef.current.has(metadata.agent_id)
        || shownUndetectedAgentIds.has(metadata.agent_id)
      ))
      .map((metadata) => metadata.agent_id)),
    [agents, hiddenAgentIds, orderedRegistry, shownUndetectedAgentIds],
  );
  const visibleRegistry = useMemo(
    () => orderedRegistry.filter((metadata) => visibleAgentIds.has(metadata.agent_id)),
    [orderedRegistry, visibleAgentIds],
  );
  const statusMenuAgentIdsRef = useRef<ReadonlySet<string>>(visibleAgentIds);
  statusMenuAgentIdsRef.current = visibleAgentIds;

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    void listenStatusMenuNavigate((target) => {
      if (disposed) return;
      const next = resolveStatusMenuNavigation(target, statusMenuAgentIdsRef.current);
      if (!next) return;
      navigateRef.current(next);
    }).then((stop) => {
      if (disposed) stop();
      else unlisten = stop;
    }).catch((caught) => {
      if (!disposed) showError(errorText(caught), "status-menu-navigation-listener");
    });
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [showError]);

  useEffect(() => {
    if (!scanSucceeded || !view.startsWith("agent:")) return;
    const selectedId = view.slice("agent:".length);
    if (!visibleRegistry.some((metadata) => metadata.agent_id === selectedId)) {
      viewHistoryRef.current = [];
      setView("agents");
    }
  }, [scanSucceeded, view, visibleRegistry]);

  useEffect(() => {
    if (view.startsWith("agent:")) {
      lastConnectionAgentIdRef.current = view.slice("agent:".length);
    }
  }, [view]);

  const setAgentVisible = useCallback((agentId: string, visible: boolean) => {
    const detected = detectedAgentIdsRef.current.has(agentId);
    const currentHidden = hiddenAgentIdsRef.current;
    const currentShown = shownUndetectedAgentIdsRef.current;
    const currentlyVisible = !currentHidden.has(agentId) && (
      detected || currentShown.has(agentId)
    );
    if (currentlyVisible === visible) return;
    const nextHidden = updateHiddenAgentIds(
      currentHidden,
      agentId,
      !visible && detected,
    );
    const nextShown = updateHiddenAgentIds(
      currentShown,
      agentId,
      visible && !detected,
    );
    hiddenAgentIdsRef.current = nextHidden;
    shownUndetectedAgentIdsRef.current = nextShown;
    setHiddenAgentIds(nextHidden);
    setShownUndetectedAgentIds(nextShown);
    const hiddenSaved = writeHiddenAgentIds(nextHidden);
    const shownSaved = writeShownUndetectedAgentIds(nextShown);
    if (!hiddenSaved || !shownSaved) {
      showError(copy(
        "Agent visibility changed for this session, but it could not be saved for the next launch.",
        "Agent 显示已在本次会话生效，但无法保存到下次启动。", "Agent 顯示已在本次會話生效，但無法儲存到下次啟動。", "エージェントの表示はこのセッションで有効ですが、次回起動には保存できません。"
      ), "agent-visibility-storage");
    }
  }, [copy, showError]);

  useEffect(() => {
    setSelectedInstallationPaths((current) => {
      const next = Object.fromEntries(Object.entries(current).filter(([agentId, path]) => (
        agents.some((agent) => (
          agent.metadata.agent_id === agentId
          && agent.installations.some((installation) => installation.discovery.canonical_path === path)
        ))
      )));
      return Object.keys(next).length === Object.keys(current).length ? current : next;
    });
  }, [agents]);

  const rescanAgents = useCallback(async () => {
    if (scanBusyRef.current) return;
    scanBusyRef.current = true;
    setScanBusy(true);
    cachedAgentRefreshGenerationRef.current += 1;
    try {
      const scannedAgents = await scanAgents();
      const detectedAgents = scannedAgents.filter((agent) => agent.installations.length > 0);
      const previousDetectedIds = detectedAgentIdsRef.current;
      const newlyDetectedIds = detectedAgents
        .filter((agent) => !previousDetectedIds.has(agent.metadata.agent_id))
        .map((agent) => agent.metadata.agent_id);
      detectedAgentIdsRef.current = new Set(
        detectedAgents.map((agent) => agent.metadata.agent_id),
      );
      setAgents(detectedAgents);
      setScanSucceeded(true);
      revealAgents(newlyDetectedIds);
    } catch (caught) {
      showError(errorText(caught), "agent-rescan");
    } finally {
      scanBusyRef.current = false;
      setScanBusy(false);
    }
  }, [revealAgents, showError]);

  const refreshCachedAgents = useCallback(async () => {
    deferredAgentRefreshRef.current = false;
    const refreshGeneration = ++cachedAgentRefreshGenerationRef.current;
    try {
      const cached = await getCachedAgentViews();
      if (refreshGeneration !== cachedAgentRefreshGenerationRef.current) return;
      const detectedIds = detectedAgentIdsRef.current;
      setAgents(cached.filter((agent) => detectedIds.has(agent.metadata.agent_id)));
    } catch (caught) {
      if (refreshGeneration !== cachedAgentRefreshGenerationRef.current) return;
      showError(errorText(caught), "cached-agent-overlay");
    }
  }, [showError]);

  const observeServeRuntime = useCallback((serve: ServeView, publicationEvent = false) => {
    const next = {
      ready: serve.app_runtime === "running" && serve.listener_reachable,
      instanceId: serve.instance_id,
      phase: serve.phase,
    };
    const previous = observedServeRef.current;
    observedServeRef.current = next;

    if (detectedAgentIdsRef.current.size === 0 || !previous) return;
    const becameReady = !previous.ready;
    const instanceChanged = previous.ready && previous.instanceId !== next.instanceId;
    // A poll can see the published Gateway before final Agent metadata writes.
    // The final running event must revalidate the same instance after those writes.
    const metadataPublished = publicationEvent && serve.phase === "running";
    const needsRefresh = next.ready
      ? becameReady || instanceChanged || metadataPublished
      : previous.ready || previous.phase !== next.phase;
    if (!needsRefresh) return;
    if (agentConnectInFlightRef.current) {
      deferredAgentRefreshRef.current = true;
    } else {
      void refreshCachedAgents();
    }
  }, [refreshCachedAgents]);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    // Keep requests across effect replay, but attach a live subscriber each time.
    // StrictMode must not discard the only startup response after cleanup.
    startupRequestsRef.current ??= {
      state: getState(),
      discovery: Promise.all([listAgentRegistry(), scanAgents()]).then(
        (value) => ({ ok: true as const, value }),
        (caught: unknown) => ({ ok: false as const, caught }),
      ),
    };
    const requests = startupRequestsRef.current;
    const load = async () => {
      try {
        const nextState = await requests.state;
        if (disposed) return;
        if (!startupStateAppliedRef.current) {
          startupStateAppliedRef.current = true;
          const effectiveServe = pendingServeRef.current ?? nextState.serve;
          observedServeRef.current = {
            ready: effectiveServe.app_runtime === "running" && effectiveServe.listener_reachable,
            instanceId: effectiveServe.instance_id,
            phase: effectiveServe.phase,
          };
          setState(pendingServeRef.current ? { ...nextState, serve: effectiveServe } : nextState);
        }

        const discoveryResult = await requests.discovery;
        if (disposed || startupAgentsAppliedRef.current) return;
        startupAgentsAppliedRef.current = true;
        if (!discoveryResult.ok) {
          setError(errorText(discoveryResult.caught));
          return;
        }
        const [nextRegistry, scannedAgents] = discoveryResult.value;
        const detectedAgents = scannedAgents.filter((agent) => agent.installations.length > 0);
        detectedAgentIdsRef.current = new Set(
          detectedAgents.map((agent) => agent.metadata.agent_id),
        );
        setRegistry(nextRegistry);
        setAgents(detectedAgents);
        setScanSucceeded(true);
        revealAgents(detectedAgents.map((agent) => agent.metadata.agent_id));
      } catch (caught) {
        if (!disposed) setError(errorText(caught));
      }
    };

    void load();
    void listenServeState((serve) => {
      if (disposed) return;
      runtimeEventGeneration.current += 1;
      pendingServeRef.current = serve;
      observeServeRuntime(serve, true);
      if (!disposed) setState((current) => current ? { ...current, serve } : current);
    }).then((stop) => {
      if (disposed) stop();
      else unlisten = stop;
    }).catch((caught) => {
      if (!disposed) showError(errorText(caught), "serve-state-listener");
    });

    return () => {
      disposed = true;
      unlisten?.();
    };
  }, [observeServeRuntime, revealAgents, showError]);

  const coreStateReady = state !== null;
  useEffect(() => {
    if (!coreStateReady || codexDiscoveryAppliedRef.current) return;
    let disposed = false;
    // Registration and its configuration read run once, without blocking startup.
    codexDiscoveryRef.current ??= autoConnectCodexProvider().then(
      (added) => added ? getState() : null,
    );
    void codexDiscoveryRef.current.then((next) => {
      if (disposed) return;
      codexDiscoveryAppliedRef.current = true;
      if (!next) return;
      setState((current) => {
        if (!current) return current;
        // A user command may have published a newer draft while IPC was pending.
        if (current.draft_revision > next.draft_revision || current.saved_revision > next.saved_revision) return current;
        return { ...next, serve: pendingServeRef.current ?? current.serve };
      });
    }).catch(() => {
      if (disposed) return;
      codexDiscoveryAppliedRef.current = true;
      showError(copy(
        "Could not connect local Codex automatically. Use Add model to check the local login and retry.",
        "无法自动接入本机 Codex。请通过“添加模型”检查本机登录并重试。",
        "無法自動接入本機 Codex。請透過「新增模型」檢查本機登入並重試。",
        "ローカル Codex を自動接続できません。モデル追加でサインインを確認して再試行してください。",
      ), "codex-auto-discovery");
    });
    return () => { disposed = true; };
  }, [coreStateReady, copy, showError]);

  useEffect(() => {
    let disposed = false;
    let inFlight = false;
    const poll = async () => {
      if (disposed || inFlight || document.visibilityState === "hidden") return;
      inFlight = true;
      const generation = runtimeEventGeneration.current;
      try {
        const serve = await getRuntimeState();
        if (disposed || generation !== runtimeEventGeneration.current) return;
        pendingServeRef.current = serve;
        observeServeRuntime(serve);
        setState((current) => current ? { ...current, serve } : current);
      } catch (caught) {
        if (!disposed && generation === runtimeEventGeneration.current) {
          showError(errorText(caught), "runtime-state-poll");
        }
      } finally {
        inFlight = false;
      }
    };
    const timer = window.setInterval(() => void poll(), 500);
    document.addEventListener("visibilitychange", poll);
    return () => {
      disposed = true;
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", poll);
    };
  }, [observeServeRuntime, showError]);

  useEffect(() => {
    if (state) setAdminEndpoint(state.serve);
  }, [state]);

  useEffect(() => {
    if (!state?.serve.error) return;
    const toastId = pendingServeActionRef.current
      ? "serve-toggle"
      : pendingApplyRevisionRef.current != null
        ? "config-apply"
        : `serve-runtime:${state.serve.error}`;
    if (pendingServeActionRef.current) pendingServeActionRef.current = null;
    showError(
      humanizeAppError(state.serve.error, language),
      toastId,
    );
  }, [language, showError, state?.serve.error]);

  useEffect(() => {
    const action = pendingServeActionRef.current;
    if (!state || !action || state.serve.error) return;
    if (
      action === "start"
      && state.serve.app_runtime === "running"
      && state.serve.listener_reachable
    ) {
      pendingServeActionRef.current = null;
      showSuccess(copy("Proxy started", "代理已启动", "代理已啟動", "プロキシが起動しました"), "serve-toggle");
    } else if (
      action === "stop"
      && state.serve.phase === "stopped"
      && state.serve.app_runtime === "stopped"
    ) {
      pendingServeActionRef.current = null;
      showSuccess(copy("Proxy stopped", "代理已停止", "代理已停止", "プロキシが停止しました"), "serve-toggle");
    }
  }, [copy, showSuccess, state?.serve.app_runtime, state?.serve.error, state?.serve.listener_reachable, state?.serve.phase]);

  useEffect(() => {
    if (!launchComplete || !state || !scanSucceeded || firstRunGuideCheckedRef.current) return;
    firstRunGuideCheckedRef.current = true;
    if (shouldShowFirstRunTutorialPrompt()) {
      viewHistoryRef.current = [];
      setView("overview");
      setFirstRunTutorialPromptOpen(true);
    } else if (
      readFirstRunTutorialChoice() === "started"
      && shouldOpenFirstRunGuide()
    ) {
      viewHistoryRef.current = [];
      setView("overview");
      setFirstRunSetupStep(null);
      setFirstRunMicroStep("overview");
      setFirstRunGuideOpen(true);
    }
  }, [launchComplete, scanSucceeded, state]);

  useEffect(() => {
    if (firstRunSetupStep !== "agent" || !hasConnectedAgent(agents)) return;
    markFirstRunGuideDismissed();
    setFirstRunGuideOpen(false);
    setFirstRunSetupStep(null);
    setFirstRunMicroStep(null);
    setFirstRunCompletion("connected");
  }, [agents, firstRunSetupStep]);

  useEffect(() => {
    if (
      firstRunSetupStep === "agent"
      && firstRunMicroStep === "agent-scan-empty"
      && !hasConnectedAgent(agents)
      && agents.some((item) => item.installations.length > 0)
    ) {
      setFirstRunMicroStep("agent-select");
    }
  }, [agents, firstRunMicroStep, firstRunSetupStep]);

  // Only an explicit Save and Apply records a target revision. A normal first
  // startup transition from starting to running is not a successful config apply.
  useEffect(() => {
    const phase = state?.serve.phase;
    if (!state) return undefined;
    const targetRevision = pendingApplyRevisionRef.current;
    if (targetRevision == null || phase === "starting") return undefined;

    if (firstRunRouteApplyComplete(state, targetRevision)) {
      pendingApplyRevisionRef.current = null;
      if (firstRunSetupStep === "route") {
        viewHistoryRef.current = [];
        setFirstRunSetupStep("agent");
        setFirstRunMicroStep(
          agents.some((item) => item.installations.length > 0)
            ? "agent-select"
            : "agent-scan-empty",
        );
        setView(agents[0] ? `agent:${agents[0].metadata.agent_id}` : "agents");
        showSuccess(copy(
          "Routing is running. Connect an Agent next.",
          "路由已运行，接下来接入 Agent。", "路由已執行，接下來接入 Agent。", "ルーティングが実行中です。次にエージェントを接続してください。"
        ), "config-apply");
      } else {
        showSuccess(copy(
          "Configuration applied",
          "配置已应用", "配置已應用", "設定が適用されました"
        ), "config-apply");
      }
      return undefined;
    }
    // Falling back to the old instance after a failure also reports a running
    // phase; error is the authoritative failure signal. A late old
    // running_revision without an error may only be a reordered 500 ms poll, so
    // keep waiting for the target revision.
    if (state.serve.error !== null) {
      pendingApplyRevisionRef.current = null;
    } else if (phase !== "running") {
      pendingApplyRevisionRef.current = null;
      dismissToast("config-apply");
    }
    return undefined;
  }, [
    agents,
    copy,
    dismissToast,
    firstRunSetupStep,
    showSuccess,
    state?.config_dirty,
    state?.config_error,
    state?.saved_revision,
    state?.serve.app_runtime,
    state?.serve.error,
    state?.serve.listener_reachable,
    state?.serve.phase,
    state?.serve.running_revision,
  ]);

  const showState = (next: StateView, nextMessage?: string, startedGeneration?: number) => {
    // Child configuration snapshots do not own runtime state. A command may
    // publish its runtime only when no newer event arrived while it awaited IPC.
    const preserveObserved = pendingServeRef.current !== null
      && (startedGeneration === undefined || startedGeneration !== runtimeEventGeneration.current);
    const merged = preserveObserved ? { ...next, serve: pendingServeRef.current! } : next;
    runtimeEventGeneration.current += 1;
    pendingServeRef.current = merged.serve;
    observeServeRuntime(merged.serve);
    setState(merged);
    if (nextMessage) showSuccess(nextMessage);
    return merged;
  };

  const run = async (
    action: () => Promise<StateView>,
    ok?: string,
    recordApplyTarget = false,
    reloadOnFailure = false,
  ): Promise<boolean> => {
    if (busyRef.current) return false;
    busyRef.current = true;
    setBusy(true);
    if (recordApplyTarget) {
      showInfo(copy("Applying configuration…", "正在应用配置…", "正在應用配置…", "設定を適用中…"), "config-apply");
    }
    const startedGeneration = runtimeEventGeneration.current;
    try {
      const next = await action();
      if (recordApplyTarget) {
        pendingApplyRevisionRef.current = next.saved_revision;
      }
      showState(next, ok, startedGeneration);
      return true;
    } catch (caught) {
      if (recordApplyTarget) pendingApplyRevisionRef.current = null;
      if (reloadOnFailure) {
        try {
          showState(await getState());
        } catch {
          // Keep the operation error authoritative. Normal polling can retry the reload.
        }
      }
      showError(errorText(caught), recordApplyTarget ? "config-apply" : undefined);
      return false;
    } finally {
      busyRef.current = false;
      setBusy(false);
    }
  };

  const toggleServe = async () => {
    if (!state || serveBusy) return;
    pendingApplyRevisionRef.current = null;
    dismissToast("config-apply");
    setServeBusy(true);
    const active = state.serve.app_runtime === "running" || state.serve.phase === "starting";
    const action = active ? "stop" : "start";
    pendingServeActionRef.current = action;
    showInfo(
      action === "start"
        ? copy("Starting proxy…", "正在启动代理…", "開始代理中…", "プロキシを開始中…")
        : copy("Stopping proxy…", "正在停止代理…", "停止代理中…", "プロキシを停止中…"),
      "serve-toggle",
    );
    const startedGeneration = runtimeEventGeneration.current;
    try {
      const next = showState(await (active ? serveStop() : serveStart()), undefined, startedGeneration);
      const ready = next.serve.app_runtime === "running" && next.serve.listener_reachable;
      if (detectedAgentIdsRef.current.size > 0 && (active || ready)) {
        await refreshCachedAgents();
      }
    } catch (caught) {
      pendingServeActionRef.current = null;
      showError(errorText(caught), "serve-toggle");
    } finally {
      setServeBusy(false);
    }
  };

  const commitNavigation = (target: AppView) => {
    if (
      target === "providers"
      && !firstRunGuideOpen
      && (state?.providers.reduce((total, provider) => total + provider.models.length, 0) ?? 0) === 0
    ) {
      setModelEntryOpen(true);
    }
    if (target === view) return;
    if (
      target === "usage" ||
      target === "usage-management" ||
      target === "quota-usage" ||
      target === "settings" ||
      target === "logs" ||
      target === "add-provider" ||
      target === "add-model"
    ) {
      viewHistoryRef.current.push(view);
    } else {
      viewHistoryRef.current = [];
    }
    setView(target);
  };

  const navigate = (next: AppView) => {
    if (freeProviderBusy) return;
    const lastConnectionAgentId = lastConnectionAgentIdRef.current;
    const target = next === "agents"
      && lastConnectionAgentId
      && visibleAgentIds.has(lastConnectionAgentId)
      ? `agent:${lastConnectionAgentId}` as AppView
      : next;
    if (target === view) return;
    if (view === "home" && state?.routing_mode === "direct" && directRouteDraftDirty) {
      setPendingNavigation(target);
      return;
    }
    confirmNavigation(() => commitNavigation(target));
  };
  navigateRef.current = navigate;

  const leaveWithoutApplying = () => {
    if (!pendingNavigation) return;
    const target = pendingNavigation;
    setPendingNavigation(null);
    setDirectRouteDraftDirty(false);
    commitNavigation(target);
  };

  const navigateBack = () => confirmNavigation(() => {
    const previous = viewHistoryRef.current.pop() ?? "overview";
    if (
      previous.startsWith("agent:")
      && !visibleAgentIds.has(previous.slice("agent:".length))
    ) {
      viewHistoryRef.current = [];
      setView("agents");
    } else {
      setView(previous);
    }
  });

  const loadFreeCatalog = async () => {
    setFreeCatalogLoading(true);
    setFreeCatalogError("");
    try {
      setFreePresets(await listFreeProviderPresets());
    } catch (caught) {
      setFreeCatalogError(errorText(caught));
    } finally {
      setFreeCatalogLoading(false);
    }
  };

  if (!state) {
    return (
      <div
        className="loading-screen"
        role="status"
        aria-live="polite"
        aria-busy={!error}
        aria-label={error
          ? copy("Unable to load Token Station", "无法加载 Token Station", "無法載入 Token Station", "Token Station を読み込めません")
          : copy("Opening Token Station", "正在进入 Token Station", "開啟 Token Station", "Token Station を開きます")}
      >
        <span className="loading-mark" aria-hidden="true"><i /><i /><i /></span>
        <strong>{error
          ? copy("Unable to load Token Station", "无法加载 Token Station", "無法載入 Token Station", "Token Station を読み込めません")
          : copy("Opening Token Station", "正在进入 Token Station", "開啟 Token Station", "Token Station を開きます")}</strong>
        {error && (
          <>
            <p>{error}</p>
            <button className="btn" type="button" onClick={() => window.location.reload()}>
              {copy("Retry", "重试", "重試", "再試行")}
            </button>
          </>
        )}
      </div>
    );
  }

  const connectionAgentId = view.startsWith("agent:") ? view.slice("agent:".length) : null;
  const routeAgentId = view.startsWith("agent-route:") ? view.slice("agent-route:".length) : null;
  const selectedAgentId = connectionAgentId
    ?? routeAgentId
    ?? (view === "agents" ? visibleRegistry[0]?.agent_id : undefined);
  const agentWorkspaceMode = view === "home" || routeAgentId ? "routing" : "connections";
  const showAgentWorkspace = view === "home"
    || view === "agents"
    || Boolean(connectionAgentId)
    || Boolean(routeAgentId);
  const metadata = selectedAgentId ? orderedRegistry.find((item) => item.agent_id === selectedAgentId) : undefined;
  const agent = selectedAgentId ? agents.find((item) => item.metadata.agent_id === selectedAgentId) : undefined;
  const route = selectedAgentId ? (state.agent_routes?.[selectedAgentId] ?? emptyAgentRoute(state)) : undefined;
  const runtimeHealthy = state.serve.app_runtime === "running" && state.serve.listener_reachable;
  const saveStatus = configSaveStatus(state, language);
  const directApplicationStatus = firstRunRouteApplyComplete(state, state.saved_revision)
    ? copy("Applied", "已应用", "已應用", "適用済み")
    : runtimeHealthy && state.serve.running_revision !== state.saved_revision
      ? copy("Saved, not applied", "已保存尚未应用", "已儲存但尚未套用", "保存済み、未適用")
      : state.serve.error
        ? copy("Application needs attention", "应用异常", "套用異常", "適用状態を確認してください")
        : state.config_dirty
          ? saveStatus
          : copy("Configured", "已配置", "已設定", "設定済み");
  const recommendedFirstRunStep = firstIncompleteSetupStep(state, agents);
  const activeFirstRunStep = firstRunSetupStep ?? recommendedFirstRunStep;
  const agentDetected = agents.some((item) => item.installations.length > 0);
  const activeFirstRunMicroStep = firstRunMicroStep
    ?? (activeFirstRunStep === "provider"
      ? "provider-entry"
      : activeFirstRunStep === "route"
        ? "route-entry"
        : activeFirstRunStep === "agent"
          ? (agentDetected ? "agent-entry" : "agent-scan-empty")
          : "complete");

  // Quota-first Save and Apply persists the account list before restarting the proxy.
  const saveQuota = (accounts: QuotaAccount[]) =>
    void run(async () => {
      await setQuotaAccounts(accounts);
      return serveStart();
    }, undefined, true);

  // Store provider quota plans in the draft for local estimates; the next Save and Apply activates them.
  const saveQuotaPlan = (upstream: string, plan: import("./api").QuotaPlanInput) =>
    run(() => setQuotaPlanFull(upstream, plan), copy("Quota plan saved to draft.", "额度计划已保存到草稿。", "額度計畫已儲存到草稿。", "クォータプランを下書きに保存しました。"));

  const handleProviderAdded = (next: StateView, message: string) => {
    const defaultTarget = firstProviderDefaultTarget(state.providers.length, next);
    if (!defaultTarget) {
      if (firstRunSetupStep === "provider") {
        showState(next, copy(
          "Provider added. Configure routing next.",
          "供应商已添加，接下来配置路由。", "供應商已加入。請配置路由。", "プロバイダーが追加されました。ルーティングを設定してください。"
        ));
        viewHistoryRef.current = [];
        setFirstRunSetupStep("route");
        setFirstRunMicroStep("route-mode");
        setView("home");
      } else {
        showState(next, message);
        setView(viewHistoryRef.current.pop() ?? "home");
      }
      return;
    }

    showState(next);
    void run(async () => {
      await setRoutingMode("direct");
      await setDirectRoute(defaultTarget.upstream, defaultTarget.model);
      return serveStart();
    }, copy(
      `Provider added. Global routing now uses ${upstreamDisplayName(defaultTarget.upstream, next.providers)} / ${defaultTarget.model}.`,
      `供应商已添加，全局路由已默认使用 ${upstreamDisplayName(defaultTarget.upstream, next.providers)} / ${defaultTarget.model}。`, `供應商已加入。全域性路由已預設使用 ${upstreamDisplayName(defaultTarget.upstream, next.providers)} / ${defaultTarget.model}。`, `プロバイダーが追加されました。グローバルルーティングは ${upstreamDisplayName(defaultTarget.upstream, next.providers)} / ${defaultTarget.model} がデフォルトです。`
    ), true);
    viewHistoryRef.current = [];
    if (firstRunSetupStep === "provider") {
      setFirstRunSetupStep("agent");
      setFirstRunMicroStep(agentDetected ? "agent-select" : "agent-scan-empty");
    }
    setView("agents");
  };

  return (
    <AppShell
      view={view}
      serve={state.serve}
      registry={visibleRegistry}
      agents={agents}
      commandBusy={serveBusy || busy || freeProviderBusy}
      discoveryPending={!scanSucceeded}
      modelCount={state.providers.reduce((total, provider) => total + provider.models.length, 0)}
      modelEntryOpen={modelEntryOpen}
      suppressModelEntryAutoOpen={firstRunGuideOpen}
      onModelEntryOpenChange={setModelEntryOpen}
      onConnectSubscriptions={() => setSubscriptionsOpen(true)}
      onNavigate={navigate}
      onToggleServe={() => void toggleServe()}
    >
      <SubscriptionsDialog open={subscriptionsOpen} onClose={() => setSubscriptionsOpen(false)}
        onChanged={async () => { showState(await getState()); }}
        onConnected={() => { setSubscriptionsOpen(false); navigate("providers"); }} />
      <Suspense fallback={<div role="status" className="page-stack">{copy("Loading page…", "正在加载页面…", "正在載入頁面…", "ページを読み込み中…")}</div>}>
      {view === "overview" && (
        <OverviewPage
          state={state}
          registry={visibleRegistry}
          agents={agents}
          onNavigate={navigate}
        />
      )}

      {showAgentWorkspace && !scanSucceeded && (
        <StartupHome error={error} onReload={() => window.location.reload()} />
      )}

      {showAgentWorkspace && scanSucceeded && (
        <AgentsPage
          mode={agentWorkspaceMode}
          registry={visibleRegistry}
          agents={agents}
          revealingAgentIds={revealingAgentIds}
          selectedAgentId={selectedAgentId}
          homeSelected={view === "home"}
          scanBusy={scanBusy}
          onOpenHome={() => navigate("home")}
          onRescan={() => void rescanAgents()}
          onOpenAgent={(id) => {
            navigate(agentWorkspaceMode === "routing" ? `agent-route:${id}` : `agent:${id}`);
            if (agentWorkspaceMode === "connections" && firstRunGuideOpen && activeFirstRunMicroStep === "agent-select") {
              const selected = agents.find((item) => item.metadata.agent_id === id);
              setFirstRunMicroStep(
                (selected?.installations.length ?? 0) > 1
                  ? "agent-installation"
                  : "agent-connect",
              );
            }
          }}
        >
          {agentWorkspaceMode === "routing" && !routeAgentId && (
            <HomePage
              providers={state.providers}
              tiers={state.tiers}
              profiles={state.profiles ?? []}
              routingMode={state.routing_mode}
              directTarget={state.direct_target ?? null}
              directApplicationStatus={directApplicationStatus}
              directApplicationError={state.serve.error ? humanizeAppError(state.serve.error, language) : null}
              onSetRoutingMode={(mode) => void run(() => setRoutingMode(mode))}
              onApplyDirect={(upstream, model) => run(async () => {
                await setDirectRoute(upstream, model);
                return serveStart();
              }, undefined, true, true)}
              onDirectDraftChange={setDirectRouteDraftDirty}
              quotaAccounts={state.quota_accounts ?? []}
              onSaveQuota={saveQuota}
              onSaveQuotaPlan={saveQuotaPlan}
              onViewQuotaUsage={() => navigate("quota-usage")}
              busy={busy}
              applying={state.serve.phase === "starting"}
              configError={state.config_error ? humanizeAppError(state.config_error, language) : null}
              keywords={state.keywords}
              saveStatus={saveStatus}
              onTierChange={(slot: TierSlot, upstream, model) => void run(() => setTier(slot, upstream, model))}
              onSaveProfile={(name) => run(
                () => saveHomeRouteAsProfile(name),
                copy(
                  `Profile "${name}" added to the draft. Save and apply to activate it.`,
                  `策略组“${name}”已加入草稿，请保存并应用。`, `策略組「${name}」已加入草稿。請儲存並應用。`, `プロファイル「${name}」が下書きに追加されました。保存して適用してください。`
                ),
              )}
              onDeleteProfile={(name) => run(
                () => deleteProfile(name),
                copy(
                  `Profile "${name}" removed from the draft. Save and apply to activate the change.`,
                  `策略组“${name}”已从草稿删除，请保存并应用。`, `策略組「${name}」已從草稿刪除。請儲存並應用。`, `プロファイル「${name}」が下書きから削除されました。保存して適用してください。`
                ),
              )}
              onAddKeyword={(slot, keyword) => run(() => addKeyword(slot, keyword))}
              onRemoveKeyword={(slot, keyword) => void run(() => removeKeyword(slot, keyword))}
              onSave={() => void run(serveStart, undefined, true)}
              onApplyAll={() => void run(
                applyHomeRouteToAllAgents,
                runtimeHealthy
                  ? copy(
                      "All Agents now follow global routing · pending apply",
                      "全部 Agent 已恢复跟随全局路由 · 尚待应用", "全部 Agent 已恢復跟隨全域性路由 · 尚待應用", "すべての Agent がグローバルルーティングに従うようになりました · 適用を待機中"
                    )
                  : copy("All Agents now follow global routing", "全部 Agent 已恢复跟随全局路由", "全部 Agent 已恢復跟隨全域性路由", "すべての Agent がグローバルルーティングに従うようになりました"),
              )}
              embedded
            />
          )}
          {metadata && route && (
            <AgentRoutePage
              key={metadata.agent_id}
              metadata={metadata}
              agent={agent}
              route={route}
              profiles={state.profiles ?? []}
              providers={state.providers}
              quotaAccounts={state.quota_accounts ?? []}
              serveRunning={runtimeHealthy}
              applying={state.serve.phase === "starting"}
              onStateChange={showState}
              onRefreshAgents={refreshCachedAgents}
              onConnectInFlightChange={(inFlight) => {
                agentConnectInFlightRef.current = inFlight;
                if (!inFlight && deferredAgentRefreshRef.current) void refreshCachedAgents();
              }}
              onSaveQuota={saveQuota}
              onSaveQuotaPlan={saveQuotaPlan}
              onViewQuotaUsage={() => navigate("quota-usage")}
              onOpenVerificationProviders={() => navigate("providers")}
              onOpenVerificationRouting={() => navigate(`agent-route:${metadata.agent_id}`)}
              runtimeInstanceId={state.serve.instance_id}
              onSetRoutingMode={(mode) => void run(() => setRoutingMode(mode, metadata.agent_id))}
              onApplyDirect={(upstream, model) => run(async () => {
                await setDirectRoute(upstream, model, metadata.agent_id);
                return restartAgentRoute(metadata.agent_id);
              }, undefined, false, true)}
              onDeleteProfile={(name) => run(
                () => deleteProfile(name),
                copy(`Profile "${name}" deleted`, `已删除策略组“${name}”`, `已刪除策略組「${name}」`, `プロファイル「${name}」が削除されました`),
              )}
              selectedInstallationPath={(() => {
                const selectedPath = selectedInstallationPaths[metadata.agent_id];
                if (agent?.installations.some((installation) => installation.discovery.canonical_path === selectedPath)) {
                  return selectedPath;
                }
                return agent?.installations.length === 1
                  ? agent.installations[0].discovery.canonical_path
                  : "";
              })()}
              onInstallationPathChange={(path) => {
                setSelectedInstallationPaths((current) => ({ ...current, [metadata.agent_id]: path }));
              }}
              onInstallationSelected={() => {
                if (agentWorkspaceMode === "connections" && firstRunGuideOpen && activeFirstRunMicroStep === "agent-installation") {
                  setFirstRunMicroStep("agent-connect-multiple");
                }
              }}
              pageMode={agentWorkspaceMode === "connections" ? "connection" : "routing"}
              embedded
            />
          )}
          {!metadata && (agentWorkspaceMode === "connections" || Boolean(routeAgentId)) && (
            <section className="panel agent-master-empty">
              <div className="panel-head">
                <h2>{copy("No Agent selected", "未选择 Agent", "未選擇 Agent", "Agent を選択していません")}</h2>
                <p className="sub">{copy("Choose a visible Agent.", "请选择一个可见 Agent。", "請選擇一個可見 Agent。", "表示されている Agent を選択してください。")}</p>
              </div>
            </section>
          )}
        </AgentsPage>
      )}

      {view === "providers" && (
        <ProvidersPage
          providers={state.providers}
          deletedProviders={state.deleted_providers ?? []}
          recoveryError={state.provider_recovery_error ?? null}
          serveRunning={runtimeHealthy}
          busy={busy}
          onRemove={(name) => run(
            () => removeProvider(name),
            copy("Provider deleted", "供应商已删除", "供應商已刪除", "プロバイダーが削除されました"),
          )}
          onRestore={(name) => void run(
            () => restoreProvider(name),
            copy("Provider restored from the recycle bin", "供应商已从回收站恢复", "供應商已從回收站恢復", "プロバイダーがゴミ箱から復元されました"),
          )}
          onPurgeDeleted={() => run(
            purgeDeletedProviders,
            copy("Provider recycle bin emptied", "Provider 回收站已清空", "供應商回收站已清空", "プロバイダーのゴミ箱を空にしました"),
          )}
          onStateChange={showState}
          onVerifyEnterprise={(connection) => verifyEnterpriseRoute(
            connection.baseUrl,
            connection.apiKey,
          )}
          onConnectEnterprise={(connection) => run(async () => {
            await addManagedEnterpriseRoute(
              connection.baseUrl,
              connection.apiKey,
              connection.model,
            );
            return serveStart();
          }, undefined, true, true)}
          onAddProvider={() => {
            if (firstRunGuideOpen) navigate("add-provider");
            else setModelEntryOpen(true);
          }}
        />
      )}

      {view === "usage" && (
        <UsageWorkspace providers={state.providers} onOpenManagement={() => navigate("usage-management")} />
      )}
      {view === "usage-management" && (
        <BudgetPricingPage providers={state.providers} onBack={navigateBack} />
      )}
      {view === "quota-usage" && (
        <QuotaUsagePage providers={state.providers} onBack={navigateBack} />
      )}
      {(view === "settings" || view === "logs") && (
        <SettingsHub
          settings={state.settings}
          serve={state.serve}
          registry={orderedRegistry}
          visibleAgentIds={visibleAgentIds}
          onAgentVisibilityChange={setAgentVisible}
          onOpenFirstRunGuide={() => {
            viewHistoryRef.current = [];
            setView("overview");
            setFirstRunSetupStep(null);
            setFirstRunMicroStep("overview");
            setFirstRunGuideOpen(true);
          }}
          onSaved={showState}
          providers={state.providers}
          localOnly={state.local_only}
          allowCloudFallback={state.allow_cloud_fallback}
          routingBusy={busy}
          onSetLocalRouting={(localOnly, allowCloudFallback) => void run(
            () => setLocalRouting(localOnly, allowCloudFallback),
          )}
          initialSection={view === "logs" ? "request-logs" : "about"}
        />
      )}
      {(view === "add-provider" || view === "add-model") && (
        <AddProviderPage
          existingNames={state.providers.map((provider) => provider.name)}
          onCancel={navigateBack}
          catalogMode={providerCatalogMode}
          onCatalogModeChange={setProviderCatalogMode}
          regularFilters={regularCatalogFilters}
          onRegularFiltersChange={setRegularCatalogFilters}
          freePresets={freePresets}
          freeLoading={freeCatalogLoading}
          freeError={freeCatalogError}
          freeFilters={freeCatalogFilters}
          onFreeFiltersChange={setFreeCatalogFilters}
          onLoadFree={() => void loadFreeCatalog()}
          onProviderSelected={() => {
            if (firstRunGuideOpen && activeFirstRunMicroStep === "provider-choice") {
              setFirstRunMicroStep("provider-credential");
            }
          }}
          onSelectFree={(preset) => setView(`free-provider:${preset.id}`)}
          onAdded={handleProviderAdded}
          onStateChanged={showState}
          entryMode={view === "add-model" ? "model-first" : "provider-first"}
        />
      )}
      {view.startsWith("free-provider:") && (() => {
        const presetId = view.slice("free-provider:".length);
        const preset = freePresets.find((item) => item.id === presetId);
        return preset ? (
          <FreeProviderConfigPage
            key={preset.id}
            preset={preset}
            onBack={() => setView("add-provider")}
            onBusyChange={setFreeProviderBusy}
            onAdded={handleProviderAdded}
          />
        ) : (
          <section className="panel free-catalog-state">
            <strong>{copy(
              "This free provider is no longer available or the catalog has changed.",
              "免费供应商不存在或目录已更新。", "此免費供應商已無法使用或目錄已更新。", "この無料プロバイダーは利用できなくなりましたか、またはカタログが変更されました。"
            )}</strong>
            <button className="btn" type="button" onClick={() => setView("add-provider")}>
              {copy("Back to catalog", "返回目录", "返回目錄", "カタログに戻る")}
            </button>
          </section>
        );
      })()}

      <AlertDialog
        open={pendingNavigation !== null}
        onOpenChange={(open) => {
          if (!open) setPendingNavigation(null);
        }}
      >
        <AlertDialogContent
          onOpenAutoFocus={(event) => {
            event.preventDefault();
            continueEditingRef.current?.focus();
          }}
        >
          <AlertDialogHeader>
            <AlertDialogTitle>{copy(
              "The selected model is not applied",
              "所选模型尚未应用",
              "所選模型尚未套用",
              "選択したモデルはまだ適用されていません",
            )}</AlertDialogTitle>
            <AlertDialogDescription>{copy(
              "Your selected model has not been applied. Leaving this page will discard the selection.",
              "你选择的模型尚未应用。离开此页面将丢弃该选择。",
              "你選擇的模型尚未套用。離開此頁面將捨棄該選擇。",
              "選択したモデルはまだ適用されていません。このページから移動すると、選択内容が破棄されます。",
            )}</AlertDialogDescription>
          </AlertDialogHeader>
          <AlertDialogFooter>
            <AlertDialogCancel ref={continueEditingRef}>
              {copy("Continue editing", "继续编辑", "繼續編輯", "編集を続ける")}
            </AlertDialogCancel>
            <AlertDialogAction onClick={leaveWithoutApplying}>
              {copy("Leave without applying", "不应用并离开", "不套用並離開", "適用せずに移動")}
            </AlertDialogAction>
          </AlertDialogFooter>
        </AlertDialogContent>
      </AlertDialog>
      <FirstRunTutorialPrompt
        open={firstRunTutorialPromptOpen}
        onStart={() => {
          markFirstRunTutorialChoice("started");
          setFirstRunTutorialPromptOpen(false);
          viewHistoryRef.current = [];
          setView("overview");
          setFirstRunSetupStep(null);
          setFirstRunMicroStep("overview");
          setFirstRunGuideOpen(true);
        }}
        onDecline={() => {
          markFirstRunTutorialChoice("declined");
          setFirstRunTutorialPromptOpen(false);
        }}
      />
      <FirstRunGuide
        open={firstRunGuideOpen}
        microStep={activeFirstRunMicroStep}
        canSkipAgent={scanSucceeded && !scanBusy && !agentDetected}
        onBack={() => {
          if (activeFirstRunMicroStep === "provider-models") {
            setFirstRunMicroStep("provider-credential");
          } else if (activeFirstRunMicroStep === "provider-save") {
            setFirstRunMicroStep("provider-models");
          } else if (activeFirstRunMicroStep === "route-config") {
            setFirstRunMicroStep("route-mode");
          } else if (activeFirstRunMicroStep === "route-apply") {
            setFirstRunMicroStep("route-config");
          } else if (activeFirstRunMicroStep === "agent-installation") {
            setFirstRunMicroStep("agent-select");
          } else if (activeFirstRunMicroStep === "agent-connect") {
            setFirstRunMicroStep("agent-select");
          } else if (activeFirstRunMicroStep === "agent-connect-multiple") {
            setFirstRunMicroStep("agent-installation");
          }
        }}
        onTargetAction={() => {
          if (activeFirstRunMicroStep === "overview") {
            viewHistoryRef.current = [];
            setView(
              recommendedFirstRunStep === "provider"
                ? "providers"
                : recommendedFirstRunStep === "agent"
                  ? "agents"
                  : "home",
            );
            setFirstRunSetupStep(null);
            setFirstRunMicroStep(null);
          } else if (activeFirstRunMicroStep === "provider-entry") {
            setFirstRunSetupStep("provider");
            setFirstRunMicroStep("provider-choice");
          } else if (activeFirstRunMicroStep === "provider-credential") {
            setFirstRunMicroStep("provider-models");
          } else if (activeFirstRunMicroStep === "provider-models") {
            setFirstRunMicroStep("provider-save");
          } else if (activeFirstRunMicroStep === "route-entry") {
            setFirstRunSetupStep("route");
            setFirstRunMicroStep("route-mode");
          } else if (activeFirstRunMicroStep === "route-mode") {
            setFirstRunMicroStep("route-config");
          } else if (activeFirstRunMicroStep === "route-config") {
            setFirstRunMicroStep("route-apply");
          } else if (activeFirstRunMicroStep === "agent-entry") {
            setFirstRunSetupStep("agent");
            setFirstRunMicroStep(agentDetected ? "agent-discovery-scope" : "agent-scan-empty");
          } else if (activeFirstRunMicroStep === "agent-discovery-scope") {
            setFirstRunMicroStep("agent-select");
          } else if (activeFirstRunMicroStep === "complete") {
            markFirstRunGuideDismissed();
            setFirstRunGuideOpen(false);
            setFirstRunSetupStep(null);
            setFirstRunMicroStep(null);
            viewHistoryRef.current = [];
            setView("agents");
          }
        }}
        onSkipAgent={() => {
          markFirstRunGuideDismissed();
          setFirstRunGuideOpen(false);
          setFirstRunSetupStep(null);
          setFirstRunMicroStep(null);
          setFirstRunCompletion("skipped");
        }}
        onPause={() => {
          setFirstRunGuideOpen(false);
          setFirstRunSetupStep(null);
          setFirstRunMicroStep(null);
          window.requestAnimationFrame(() => {
            document.querySelector<HTMLElement>("[data-onboarding-return-focus]")?.focus();
          });
        }}
        onDismiss={() => {
          markFirstRunGuideDismissed();
          setFirstRunGuideOpen(false);
          setFirstRunSetupStep(null);
          setFirstRunMicroStep(null);
        }}
      />
      <FirstRunCompletionDialog
        open={firstRunCompletion !== null}
        agentSkipped={firstRunCompletion === "skipped"}
        onFinish={() => {
          setFirstRunCompletion(null);
          viewHistoryRef.current = [];
          setView("agents");
        }}
      />
      </Suspense>
    </AppShell>
  );
}

export default function App({ onStartupSettled, launchComplete = true }: AppProps = {}) {
  return (
    <ErrorToastBoundary>
      <LanguageBoundary>
        <ThemeBoundary>
          <DraftNavigationBoundary><StationApp onStartupSettled={onStartupSettled} launchComplete={launchComplete} /></DraftNavigationBoundary>
        </ThemeBoundary>
      </LanguageBoundary>
    </ErrorToastBoundary>
  );
}
