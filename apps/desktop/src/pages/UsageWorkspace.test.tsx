import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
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
