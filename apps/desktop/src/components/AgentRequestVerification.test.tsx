import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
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
    render(<AgentRequestVerification agentId="codex" agentName="Codex" onOpenProviders={openProviders} />);
    expect(beginAgentVerification).not.toHaveBeenCalled();
    await click("Verify a request");
    expect(screen.getByText(/Open a new Codex session/)).toBeInTheDocument();
    vi.mocked(getAgentVerification).mockResolvedValueOnce({ status: "failed", reason: "provider_authentication" });
    await poll();
    expect(screen.getByText(/supplier|provider/i, { selector: "p" })).toHaveTextContent("The provider rejected its credentials.");
    await click("Open Providers");
    expect(openProviders).toHaveBeenCalledOnce();
    vi.mocked(beginAgentVerification).mockResolvedValueOnce(2);
    await click("Start a new check");
    vi.mocked(getAgentVerification).mockResolvedValueOnce({
      status: "succeeded", request_id: "req_test", upstream: "actual-provider", model: "actual-model",
    });
    await poll();
    expect(screen.getByText("Request verified")).toBeInTheDocument();
    expect(screen.getByText("actual-provider / actual-model")).toBeInTheDocument();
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

  it("ignores a late result after the connection page changes", async () => {
    let resolve!: (status: AgentVerificationStatus) => void;
    vi.mocked(getAgentVerification).mockReturnValueOnce(new Promise((settle) => { resolve = settle; }));
    const { rerender } = render(<AgentRequestVerification key="codex" agentId="codex" agentName="Codex" />);
    await click("Verify a request");
    await poll();
    rerender(<AgentRequestVerification key="claude-code" agentId="claude-code" agentName="Claude Code" />);
    await act(async () => resolve({
      status: "succeeded", request_id: "req_old", upstream: "old-provider", model: "old-model",
    }));
    expect(screen.queryByText("old-provider / old-model")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Verify a request" })).toBeInTheDocument();
  });
});
