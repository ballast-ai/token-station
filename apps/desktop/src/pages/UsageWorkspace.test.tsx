import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { expect, it, vi } from "vitest";
import { getPlanQuotas, getUsageDashboard, getLocalUsageSources, getAgentBudgets, listAgentRegistry, setLocalUsageSource, type PlanQuotaAccount } from "../api";
import UsageWorkspace from "./UsageWorkspace";

vi.mock("../api", async (importOriginal) => ({
  ...await importOriginal<typeof import("../api")>(),
  getPlanQuotas: vi.fn(),
  getUsageDashboard: vi.fn(),
  getLocalUsageSources: vi.fn(),
  setLocalUsageSource: vi.fn(),
  getAgentBudgets: vi.fn(),
  listAgentRegistry: vi.fn(),
}));

const aggregate = {
  requests: 1, errors: 0, p50_latency_ms: 15, p95_latency_ms: 15, input_tokens: 10,
  output_tokens: 5, cache_read_tokens: 0, cache_write_tokens: 0, reasoning_tokens: 0,
  legacy_input_requests: 0, cost_micros: null, priced_requests: 0, unpriced_requests: 0,
};

const plan = (overrides: Partial<PlanQuotaAccount>): PlanQuotaAccount => ({
  id: "codex-account", label: "Codex", provider: "codex", status: "available", checked_at_ms: 1,
  windows: [{ label: "5h", remaining_percent: 72, reset_at_ms: 7_200_000 }], usage_url: null,
  ...overrides,
});

function dashboard(model: string) {
  const groups: [string, typeof aggregate][] = [[model, aggregate]];
  return {
    usage: { by: "model", total: aggregate, groups, empty: false },
    trend: { by: "day", total: aggregate, groups: [], empty: false },
    upstreams: [],
    models: [model],
  };
}

it("places model usage above plan rows and hides only the unavailable Antigravity quota", async () => {
  const grouped = {
    by: "model", total: aggregate,
    groups: [["grok-4.6", aggregate], ["gemini-fixture", aggregate]] as [string, typeof aggregate][],
    empty: false,
  };
  vi.mocked(getUsageDashboard).mockResolvedValue({
    usage: grouped, trend: { ...grouped, groups: [] }, upstreams: [], models: ["grok-4.6", "gemini-fixture"],
    model_agents: { "grok-4.6": ["grok-build"], "gemini-fixture": ["antigravity"] },
  });
  vi.mocked(getLocalUsageSources).mockResolvedValue([]);
  vi.mocked(getAgentBudgets).mockResolvedValue([]);
  vi.mocked(listAgentRegistry).mockResolvedValue([
    { agent_id: "grok-build", display_name: "Grok Build", icon_key: "grok", legacy_kind: null, admission: "supported" },
  ]);
  const accounts = [
    plan({}),
    plan({ id: "grok", label: "Grok Build", provider: "grok-build", status: "unavailable", windows: [] }),
    plan({ id: "agy", label: "Antigravity", provider: "antigravity", status: "unavailable", windows: [] }),
  ];
  vi.mocked(getPlanQuotas).mockReset().mockResolvedValueOnce({ accounts, grok_plan_linked: true }).mockResolvedValueOnce({
    accounts: [...accounts.slice(0, 2), plan({ id: "agy", label: "Antigravity", provider: "antigravity" })],
    grok_plan_linked: true,
  }).mockRejectedValueOnce(new Error("offline"));

  render(<UsageWorkspace onOpenManagement={vi.fn()} />);

  const model = await screen.findByText("grok-4.6");
  const table = await screen.findByRole("table", { name: "套餐额度" });
  expect(model.compareDocumentPosition(table) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();
  expect(within(model.closest("tr")!).getByText("Grok Build")).toBeVisible();
  expect(screen.getByText("gemini-fixture")).toBeVisible();
  expect(within(table).getByRole("rowheader", { name: "Grok Build" })).toBeVisible();
  expect(within(table).getByText("暂未读取")).toBeVisible();
  expect(within(table).queryByRole("rowheader", { name: "Antigravity" })).toBeNull();

  fireEvent.click(screen.getByRole("button", { name: "刷新额度" }));
  await waitFor(() => expect(within(table).getByRole("rowheader", { name: "Antigravity" })).toBeVisible());
  expect(getPlanQuotas).toHaveBeenLastCalledWith(true);
  fireEvent.click(screen.getByRole("button", { name: "刷新额度" }));
  await waitFor(() => expect(within(table).queryByRole("rowheader", { name: "Antigravity" })).toBeNull());
  expect(within(table).getByText("上次读数")).toBeVisible();
  expect(screen.getByText("gemini-fixture")).toBeVisible();
});

it("shows reference cost by model and leaves missing prices outside the total", async () => {
  const estimated = {
    ...aggregate, local_session_requests: 1, estimated_cost_requests: 1,
    cost_micros: 24_500_000, priced_requests: 1,
  };
  const unpriced = { ...aggregate, unpriced_requests: 1, missing_price_requests: 1 };
  const grouped = {
    by: "model",
    total: { ...estimated, requests: 2, unpriced_requests: 1, missing_price_requests: 1 },
    groups: [["gpt-6.2-sol", estimated], ["gpt-6.2-sol-unknown", unpriced]] as [string, typeof aggregate][],
    empty: false,
  };
  vi.mocked(getUsageDashboard).mockResolvedValue({
    usage: grouped, trend: { ...grouped, groups: [] }, upstreams: [], models: [],
    model_agents: { "gpt-6.2-sol": ["codex"] },
  });
  vi.mocked(getLocalUsageSources).mockResolvedValue(["codex"]);
  vi.mocked(getPlanQuotas).mockResolvedValue({ accounts: [], grok_plan_linked: false });
  vi.mocked(getAgentBudgets).mockResolvedValue([]);
  vi.mocked(listAgentRegistry).mockResolvedValue([]);
  const onOpenManagement = vi.fn();
  render(<UsageWorkspace onOpenManagement={onOpenManagement} />);

  const model = await screen.findByText("gpt-6.2-sol");
  expect(within(model.closest("tr")!).getByText("≈ $24.50")).toBeVisible();
  expect(screen.getAllByText("≈ $24.50")).toHaveLength(2);
  expect(screen.getByText("API 参考估算")).toBeVisible();
  expect(screen.getByText(/1 次缺少价格/)).toBeVisible();
  const unknown = screen.getByText("gpt-6.2-sol-unknown").closest("tr");
  expect(within(unknown!).getByText("—", { selector: "td[title]" })).toBeVisible();
  fireEvent.click(screen.getByRole("button", { name: "补充价格" }));
  expect(onOpenManagement).toHaveBeenCalledOnce();
});

it("reports an incomplete Codex scan and shows the selected day's exact token count", async () => {
  const day = new Date();
  day.setHours(0, 0, 0, 0);
  const grouped = { by: "model", total: aggregate, groups: [], empty: false };
  vi.mocked(getUsageDashboard).mockResolvedValue({
    usage: grouped, trend: { ...grouped, by: "hour" }, upstreams: [], models: [],
    trend_agents: [[day.getTime(), "codex", 27_905_145]],
    codex_history_partial: true,
  });
  vi.mocked(getLocalUsageSources).mockResolvedValue(["codex"]);
  vi.mocked(getPlanQuotas).mockResolvedValue({ accounts: [], grok_plan_linked: false });
  vi.mocked(getAgentBudgets).mockResolvedValue([]);
  vi.mocked(listAgentRegistry).mockResolvedValue([]);
  render(<UsageWorkspace onOpenManagement={vi.fn()} />);

  expect(await screen.findByText("Codex 本地日志未读完，当前用量和费用可能偏低。")).toBeVisible();
  fireEvent.focus(screen.getByRole("button", { name: /27,905,145 Token/ }));
  expect(screen.getByText("Codex 27,905,145 Token")).toBeVisible();
});

it("shows a model's recorded Token share and highlights its trend on hover and keyboard focus", async () => {
  const hour = new Date();
  hour.setMinutes(0, 0, 0);
  const first = { ...aggregate, input_tokens: 70, output_tokens: 5 };
  const second = { ...aggregate, input_tokens: 20, output_tokens: 5 };
  const total = { ...aggregate, requests: 2, input_tokens: 90, output_tokens: 10 };
  vi.mocked(getUsageDashboard).mockResolvedValue({
    usage: { by: "model", total, groups: [["first-model", first], ["second-model", second]], empty: false },
    trend: { by: "hour", total, groups: [[String(hour.getTime()), total]], empty: false },
    trend_models: [[hour.getTime(), "first-model", 75], [hour.getTime(), "second-model", 25]],
    upstreams: [], models: ["first-model", "second-model"],
  });
  vi.mocked(getLocalUsageSources).mockResolvedValue([]);
  vi.mocked(getPlanQuotas).mockResolvedValue({ accounts: [], grok_plan_linked: false });
  vi.mocked(getAgentBudgets).mockResolvedValue([]);
  vi.mocked(listAgentRegistry).mockResolvedValue([]);
  render(<UsageWorkspace onOpenManagement={vi.fn()} />);

  const firstRow = (await screen.findByText("first-model")).closest("tr")!;
  const secondRow = screen.getByText("second-model").closest("tr")!;
  const chart = screen.getByRole("group", { name: "按模型查看 Token 趋势" });
  const firstSegment = chart.querySelector('[data-series="first-model"]');
  const secondSegment = chart.querySelector('[data-series="second-model"]');
  const firstShare = within(firstRow).getByText("75%");
  const secondShare = within(secondRow).getByText("25%");
  expect(firstShare).toHaveAttribute("aria-hidden", "true");
  const dashboardCalls = vi.mocked(getUsageDashboard).mock.calls.length;

  fireEvent.mouseEnter(firstRow);
  expect(firstShare).not.toHaveAttribute("aria-hidden", "true");
  expect(firstSegment).toHaveAttribute("data-highlighted", "true");
  expect(secondSegment).toHaveAttribute("data-highlighted", "false");
  fireEvent.mouseLeave(firstRow);
  expect(firstShare).toHaveAttribute("aria-hidden", "true");
  expect(firstSegment).not.toHaveAttribute("data-highlighted");

  act(() => firstRow.focus());
  await userEvent.tab();
  expect(secondRow).toHaveAttribute("tabindex", "0");
  expect(secondRow).toHaveFocus();
  expect(secondShare).not.toHaveAttribute("aria-hidden", "true");
  expect(secondSegment).toHaveAttribute("data-highlighted", "true");
  await userEvent.tab();
  expect(secondShare).toHaveAttribute("aria-hidden", "true");
  expect(secondSegment).not.toHaveAttribute("data-highlighted");
  expect(getUsageDashboard).toHaveBeenCalledTimes(dashboardCalls);

  fireEvent.mouseEnter(firstRow);
  act(() => firstRow.focus());
  await userEvent.tab();
  expect(secondSegment).toHaveAttribute("data-highlighted", "true");
  fireEvent.mouseLeave(firstRow);
  expect(secondSegment).toHaveAttribute("data-highlighted", "true");
  fireEvent.mouseEnter(firstRow);
  expect(firstSegment).toHaveAttribute("data-highlighted", "true");
  fireEvent.blur(secondRow);
  expect(firstSegment).toHaveAttribute("data-highlighted", "true");
  fireEvent.mouseLeave(firstRow);
  expect(firstSegment).not.toHaveAttribute("data-highlighted");
  expect(getUsageDashboard).toHaveBeenCalledTimes(dashboardCalls);
});

it("hides the old report after a failed source change and retries the current filters", async () => {
  let completeRetry!: (result: ReturnType<typeof dashboard>) => void;
  const retryResult = new Promise<ReturnType<typeof dashboard>>((resolve) => { completeRetry = resolve; });
  vi.mocked(getUsageDashboard).mockReset()
    .mockResolvedValueOnce({
      ...dashboard("combined-model"),
      claude_legacy_correlation_partial: true,
      claude_history_partial: true,
      antigravity_history_partial: true,
    })
    .mockRejectedValueOnce(new Error("Fixture report failure"))
    .mockReturnValueOnce(retryResult);
  vi.mocked(getLocalUsageSources).mockResolvedValue([]);
  vi.mocked(getPlanQuotas).mockResolvedValue({ accounts: [], grok_plan_linked: false });
  vi.mocked(getAgentBudgets).mockResolvedValue([]);
  vi.mocked(listAgentRegistry).mockResolvedValue([]);
  render(<UsageWorkspace onOpenManagement={vi.fn()} />);
  await screen.findByText("combined-model");
  expect(screen.getByText(/部分 Claude Code 请求无法与网关记录对应/)).toBeVisible();
  expect(screen.getByText(/部分 Claude Code 本地日志未读完/)).toBeVisible();
  expect(screen.getByText(/部分 Antigravity 数据暂时无法安全读取/)).toBeVisible();

  const source = await screen.findByRole("combobox", { name: "用量来源" });
  fireEvent.click(source);
  fireEvent.click(screen.getByRole("option", { name: "TS 网关" }));
  expect(screen.queryByText("combined-model")).not.toBeInTheDocument();
  expect(screen.queryByText(/部分 Claude Code 请求无法与网关记录对应/)).not.toBeInTheDocument();
  expect(screen.queryByText(/部分 Claude Code 本地日志未读完/)).not.toBeInTheDocument();
  expect(screen.queryByText(/部分 Antigravity 数据暂时无法安全读取/)).not.toBeInTheDocument();
  expect(await screen.findByRole("alert")).toHaveTextContent("Fixture report failure");
  expect(source).toHaveFocus();

  const retry = screen.getByRole("button", { name: "重试" });
  act(() => retry.focus());
  await userEvent.keyboard("{Enter}");
  expect(retry).toHaveFocus();
  expect(retry).toHaveAttribute("aria-busy", "true");
  act(() => completeRetry(dashboard("gateway-model")));
  expect(await screen.findByText("gateway-model")).toBeVisible();
  expect(screen.getByRole("button", { name: "刷新用量" })).toHaveFocus();
  expect(getUsageDashboard).toHaveBeenLastCalledWith(expect.objectContaining({ since: "today", source: "gateway" }));
});

it("keeps the trend anchored to the returned report when Today finishes after midnight", async () => {
  const yesterday = new Date();
  yesterday.setDate(yesterday.getDate() - 1);
  yesterday.setHours(23, 59, 0, 0);
  const bucket = new Date(yesterday).setMinutes(0);
  const payload = dashboard("midnight-model");
  vi.mocked(getUsageDashboard).mockResolvedValue({
    ...payload,
    report_as_of_ms: yesterday.getTime(),
    trend_models: [[bucket, "midnight-model", 15]],
  });
  vi.mocked(getLocalUsageSources).mockResolvedValue([]);
  vi.mocked(getPlanQuotas).mockResolvedValue({ accounts: [], grok_plan_linked: false });
  vi.mocked(getAgentBudgets).mockResolvedValue([]);
  vi.mocked(listAgentRegistry).mockResolvedValue([]);
  render(<UsageWorkspace onOpenManagement={vi.fn()} />);
  const chart = await screen.findByRole("group", { name: "按模型查看 Token 趋势" });
  expect(within(chart).getByRole("button", { name: /23:00 · 15 Token/ })).toBeVisible();
});

it("retains keyboard focus on plan refresh while a read is pending", async () => {
  type Report = Awaited<ReturnType<typeof getPlanQuotas>>;
  let complete!: (value: Report) => void;
  const pending = new Promise<Report>((resolve) => { complete = resolve; });
  const emptyReport = { accounts: [], grok_plan_linked: false };
  vi.mocked(getPlanQuotas).mockReset().mockResolvedValueOnce(emptyReport).mockReturnValueOnce(pending);
  vi.mocked(getUsageDashboard).mockResolvedValue(dashboard("fixture-model"));
  vi.mocked(getLocalUsageSources).mockResolvedValue([]);
  vi.mocked(getAgentBudgets).mockResolvedValue([]);
  vi.mocked(listAgentRegistry).mockResolvedValue([]);
  render(<UsageWorkspace onOpenManagement={vi.fn()} />);
  const refresh = screen.getByRole("button", { name: "刷新额度" });
  await waitFor(() => expect(refresh).toHaveAttribute("aria-busy", "false"));
  act(() => refresh.focus());
  await userEvent.keyboard("{Enter}{Enter}");
  expect(refresh).toHaveFocus();
  expect(refresh).toHaveAttribute("aria-disabled", "true");
  expect(getPlanQuotas).toHaveBeenCalledTimes(2);
  act(() => complete(emptyReport));
  await waitFor(() => expect(refresh).toHaveAttribute("aria-busy", "false"));
  expect(refresh).toHaveFocus();
});

it("discards a slow range response when the controls have already changed again", async () => {
  let resolveWeek!: (value: ReturnType<typeof dashboard>) => void;
  const week = new Promise<ReturnType<typeof dashboard>>((resolve) => { resolveWeek = resolve; });
  vi.mocked(getUsageDashboard).mockReset()
    .mockResolvedValueOnce(dashboard("today-model"))
    .mockReturnValueOnce(week)
    .mockResolvedValueOnce(dashboard("month-model"));
  vi.mocked(getLocalUsageSources).mockResolvedValue([]);
  vi.mocked(getPlanQuotas).mockResolvedValue({ accounts: [], grok_plan_linked: false });
  vi.mocked(getAgentBudgets).mockResolvedValue([]);
  vi.mocked(listAgentRegistry).mockResolvedValue([]);
  render(<UsageWorkspace onOpenManagement={vi.fn()} />);
  await screen.findByText("today-model");

  fireEvent.click(screen.getByRole("button", { name: "近 7 天" }));
  expect(screen.queryByText("today-model")).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "近 30 天" }));
  await act(async () => resolveWeek(dashboard("week-model")));
  expect(screen.queryByText("week-model")).not.toBeInTheDocument();
  expect(await screen.findByText("month-model")).toBeVisible();
  expect(getUsageDashboard).toHaveBeenLastCalledWith(expect.objectContaining({ since: "calendar-30d" }));
});

it("keeps keyboard focus on the selected grouping while a new report loads", async () => {
  let resolveStatus!: (value: ReturnType<typeof dashboard>) => void;
  const statusReport = new Promise<ReturnType<typeof dashboard>>((resolve) => { resolveStatus = resolve; });
  vi.mocked(getUsageDashboard).mockReset()
    .mockResolvedValueOnce(dashboard("model-ranking"))
    .mockReturnValueOnce(statusReport);
  vi.mocked(getLocalUsageSources).mockResolvedValue([]);
  vi.mocked(getPlanQuotas).mockResolvedValue({ accounts: [], grok_plan_linked: false });
  vi.mocked(getAgentBudgets).mockResolvedValue([]);
  vi.mocked(listAgentRegistry).mockResolvedValue([]);
  render(<UsageWorkspace onOpenManagement={vi.fn()} />);
  await screen.findByText("model-ranking");

  const modelTab = screen.getByRole("tab", { name: "模型" });
  const statusTab = screen.getByRole("tab", { name: "状态" });
  act(() => modelTab.focus());
  await userEvent.keyboard("{ArrowRight}");
  expect(statusTab).toHaveFocus();
  expect(screen.queryByText("model-ranking")).not.toBeInTheDocument();
  const report = dashboard("200");
  await act(async () => resolveStatus({ ...report, usage: { ...report.usage, by: "status" } }));
  expect(await screen.findByRole("cell", { name: "200" })).toBeVisible();
  expect(statusTab).toHaveFocus();
});

it("preserves quota percentages when reset and reading dates exceed the JavaScript Date range", async () => {
  vi.mocked(getUsageDashboard).mockReset().mockResolvedValue(dashboard("safe-model"));
  vi.mocked(getLocalUsageSources).mockResolvedValue([]);
  vi.mocked(getAgentBudgets).mockResolvedValue([]);
  vi.mocked(listAgentRegistry).mockResolvedValue([]);
  vi.mocked(getPlanQuotas).mockResolvedValue({
    accounts: [plan({
      checked_at_ms: 10_000_000_000_000_000,
      windows: [{ label: "5h", remaining_percent: 72, reset_at_ms: 10_000_000_000_000_000 }],
    })],
    grok_plan_linked: false,
  });
  render(<UsageWorkspace onOpenManagement={vi.fn()} />);
  expect(await screen.findByText("safe-model")).toBeVisible();
  expect(await screen.findByText("72%")).toBeVisible();
  expect(screen.queryByText(/重置|最后读数/)).not.toBeInTheDocument();
  fireEvent.click(screen.getByRole("button", { name: "查看 Codex 额度详情" }));
  expect(within(screen.getByRole("dialog")).getByText("72%")).toBeVisible();
});

it("requests a calendar week and keeps local usage off until the selected client is enabled", async () => {
  const blank = { by: "model", total: aggregate, groups: [], empty: true };
  vi.mocked(getUsageDashboard).mockReset().mockResolvedValue({ usage: blank, trend: blank, upstreams: [], models: [] });
  vi.mocked(getPlanQuotas).mockReset().mockResolvedValue({ accounts: [], grok_plan_linked: false });
  vi.mocked(getLocalUsageSources).mockResolvedValue([]);
  vi.mocked(setLocalUsageSource).mockResolvedValue(["codex"]);
  render(<UsageWorkspace onOpenManagement={vi.fn()} />);

  await waitFor(() => expect(getUsageDashboard).toHaveBeenLastCalledWith(expect.objectContaining({ since: "today", source: "combined" })));
  fireEvent.click(screen.getByRole("button", { name: "近 7 天" }));
  await waitFor(() => expect(getUsageDashboard).toHaveBeenLastCalledWith(expect.objectContaining({ since: "calendar-7d" })));
  fireEvent.click(await screen.findByRole("button", { name: "用量来源设置" }));
  const dialog = screen.getByRole("dialog");
  const codex = within(dialog).getByRole("checkbox", { name: "Codex" });
  expect(codex).not.toBeChecked();
  expect(within(dialog).getByRole("checkbox", { name: "Antigravity" })).not.toBeChecked();
  fireEvent.click(codex);
  await waitFor(() => expect(codex).toBeChecked());
  expect(setLocalUsageSource).toHaveBeenCalledWith("codex", true);
});
