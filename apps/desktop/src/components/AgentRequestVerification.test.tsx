import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  beginAgentVerification,
  getAgentVerification,
  stopAgentVerification,
  type AgentVerificationStatus,
} from "../api";
import AgentRequestVerification from "./AgentRequestVerification";

vi.mock("../api", () => ({
  beginAgentVerification: vi.fn(),
  getAgentVerification: vi.fn(),
  stopAgentVerification: vi.fn(),
}));
vi.mock("./LanguageProvider", () => ({
  useLocalizedCopy: () => ({ copy: (english: string) => english }),
}));

describe("Agent request verification", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.mocked(beginAgentVerification).mockReset().mockResolvedValue(1);
    vi.mocked(getAgentVerification).mockReset().mockResolvedValue({ status: "waiting" });
    vi.mocked(stopAgentVerification).mockReset().mockResolvedValue(undefined);
  });

  afterEach(() => {
    cleanup();
    vi.useRealTimers();
  });

  async function click(name: string) {
    await act(async () => fireEvent.click(screen.getByRole("button", { name })));
  }

  async function poll() {
    await act(async () => vi.advanceTimersByTimeAsync(2_000));
  }

  it("shows provider authentication guidance and verifies the actual target on retry", async () => {
    const openProviders = vi.fn();
    render(<AgentRequestVerification agentId="codex" agentName="Codex" onOpenProviders={openProviders} onOpenRouting={vi.fn()} />);
    expect(beginAgentVerification).not.toHaveBeenCalled();
    await click("Verify a request");
    expect(screen.getByText(/Open a new Codex session/)).toBeInTheDocument();
    vi.mocked(getAgentVerification).mockResolvedValueOnce({ status: "failed", reason: "provider_authentication" });
    await poll();
    const announcement = screen.getByText(/The provider rejected its credentials\./).closest<HTMLElement>("[aria-live='polite']");
    expect(announcement).not.toBeNull();
    expect(within(announcement!).getByText("Verification failed")).toBeInTheDocument();
    expect(within(announcement!).queryByRole("button", { name: "Open Providers" })).not.toBeInTheDocument();
    await click("Open Providers");
    expect(openProviders).toHaveBeenCalledOnce();
    vi.mocked(beginAgentVerification).mockResolvedValueOnce(2);
    await click("Start a new check");
    vi.mocked(getAgentVerification).mockResolvedValueOnce({
      status: "succeeded", request_id: "req_test", upstream: "actual-provider", model: "actual-model", used_alternate_target: false,
    });
    await poll();
    expect(within(announcement!).getByText("Request verified")).toBeInTheDocument();
    expect(within(announcement!).getByText("Actual provider and model", { selector: "dt" })).toBeInTheDocument();
    expect(within(announcement!).getByText("actual-provider / actual-model")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Open Agent routing" })).not.toBeInTheDocument();
    expect(getAgentVerification).toHaveBeenLastCalledWith("codex", 2);
  });

  it("starts observing after a confirmed connection and explains the Agent-type scope", async () => {
    const onAutoStart = vi.fn();
    await act(async () => {
      render(<AgentRequestVerification agentId="claude-code" agentName="Claude Code" autoStart onAutoStart={onAutoStart} />);
    });
    expect(beginAgentVerification).toHaveBeenCalledExactlyOnceWith("claude-code");
    expect(onAutoStart).toHaveBeenCalledOnce();
    expect(screen.getByText(/any Claude Code installation/)).toBeInTheDocument();
    vi.mocked(getAgentVerification).mockResolvedValueOnce({ status: "timed_out" });
    await poll();
    expect(screen.getByText(/No completed request was detected in 60 seconds/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Start a new check" })).toBeInTheDocument();
  });

  it("stops the old observation on navigation and opens a fresh check on return", async () => {
    const panel = <AgentRequestVerification agentId="codex" agentName="Codex" />;
    const { rerender } = render(panel);
    await click("Verify a request");
    rerender(<div>Providers</div>);
    expect(stopAgentVerification).toHaveBeenCalledExactlyOnceWith("codex", 1);
    await poll();
    expect(getAgentVerification).not.toHaveBeenCalled();
    rerender(panel);
    expect(screen.getByRole("button", { name: "Verify a request" })).toBeInTheDocument();
    expect(beginAgentVerification).toHaveBeenCalledTimes(1);
  });

  it("keeps the failure when expired and tells the user to start a new check first", async () => {
    render(<AgentRequestVerification agentId="codex" agentName="Codex" />);
    await click("Verify a request");
    vi.mocked(getAgentVerification).mockResolvedValueOnce({ status: "failed", reason: "body_too_large" });
    await poll();
    expect(screen.getByText(/remove large attachments/)).toBeInTheDocument();
    vi.mocked(getAgentVerification).mockResolvedValueOnce({ status: "expired_failure", reason: "busy" });
    await poll();
    expect(screen.getByText("The gateway or provider is busy.")).toBeInTheDocument();
    expect(screen.getByText(/before sending another message/)).toBeInTheDocument();
  });

  it("opens Agent routing when the request used an alternate target", async () => {
    const openRouting = vi.fn();
    render(<AgentRequestVerification agentId="codex" agentName="Codex" onOpenRouting={openRouting} />);
    await click("Verify a request");
    vi.mocked(getAgentVerification).mockResolvedValueOnce({
      status: "succeeded", request_id: "req_fallback", upstream: "served", model: "final",
      used_alternate_target: true,
    });
    await poll();
    expect(screen.getByText("served / final")).toBeInTheDocument();
    await click("Open Agent routing");
    expect(openRouting).toHaveBeenCalledOnce();
  });

  it("ignores a late result after the connection page changes", async () => {
    let resolve!: (status: AgentVerificationStatus) => void;
    vi.mocked(getAgentVerification).mockReturnValueOnce(new Promise((settle) => { resolve = settle; }));
    const { rerender } = render(<AgentRequestVerification key="codex" agentId="codex" agentName="Codex" />);
    await click("Verify a request");
    await poll();
    rerender(<AgentRequestVerification key="claude-code" agentId="claude-code" agentName="Claude Code" />);
    await act(async () => resolve({
      status: "succeeded", request_id: "req_old", upstream: "old-provider", model: "old-model", used_alternate_target: false,
    }));
    expect(screen.queryByText("old-provider / old-model")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Verify a request" })).toBeInTheDocument();
  });
});
