import { useCallback, useEffect, useId, useRef, useState } from "react";
import {
  beginAgentVerification,
  getAgentVerification,
  stopAgentVerification,
  type AgentVerificationFailure,
  type AgentVerificationStatus,
} from "../api";
import { useLocalizedCopy, type LocalizedCopy } from "./LanguageProvider";
import { Button } from "./ui/button";

type DisplayStatus = AgentVerificationStatus | { status: "idle" | "starting" | "unavailable" };

interface Props {
  agentId: "claude-code" | "codex";
  agentName: string;
  autoStart?: boolean;
  onAutoStart?: () => void;
  onOpenProviders?: () => void;
  onOpenRouting?: () => void;
}

function failureAdvice(reason: AgentVerificationFailure, copy: LocalizedCopy) {
  switch (reason) {
    case "route":
      return copy("No route could serve this request. Check this Agent’s model routing and apply it.", "当前路由无法处理这个请求。检查并应用该 Agent 的模型路由。", "目前路由無法處理這個請求。請檢查並應用該 Agent 的模型路由。", "このリクエストを処理できるルートがありません。Agent のモデルルーティングを確認して適用してください。");
    case "provider_authentication":
      return copy("The provider rejected its credentials. Check the API key or sign in to the provider again.", "供应商拒绝了凭据。检查 API Key，或重新登录供应商账户。", "供應商拒絕了憑證。請檢查 API Key，或重新登入供應商帳戶。", "プロバイダーが認証を拒否しました。API キーを確認するか、プロバイダーに再ログインしてください。");
    case "payment":
      return copy("The provider requires payment. Check the balance or subscription for that provider.", "供应商要求付款。检查该账户的余额或订阅状态。", "供應商要求付款。請檢查該帳戶的餘額或訂閱狀態。", "プロバイダーが支払いを要求しています。残高または契約状況を確認してください。");
    case "busy":
      return copy("The gateway or provider is busy.", "网关或供应商当前繁忙。", "閘道或供應商目前忙碌。", "ゲートウェイまたはプロバイダーが混み合っています。");
    case "provider_protocol":
      return copy("The provider returned an invalid response. Check its endpoint and API format, or try a different model.", "供应商返回了无效响应。检查端点和 API 格式，或换一个模型。", "供應商傳回了無效回應。請檢查端點和 API 格式，或換一個模型。", "プロバイダーが無効な応答を返しました。エンドポイントと API 形式を確認するか、別のモデルをお試しください。");
    case "provider_unavailable":
      return copy("The provider did not respond. Check its endpoint and network connection.", "供应商未响应。检查端点和网络连接。", "供應商未回應。請檢查端點和網路連線。", "プロバイダーが応答しませんでした。エンドポイントとネットワーク接続を確認してください。");
    case "incomplete":
      return copy("The request ended without a complete result.", "请求结束时未得到完整结果。", "請求結束時未取得完整結果。", "完全な結果が届きませんでした。");
    case "cancelled":
      return copy("The request was cancelled.", "请求已取消。", "請求已取消。", "リクエストがキャンセルされました。");
    case "timeout":
      return copy("The request timed out. If this keeps happening, choose another model.", "请求超时。如果持续超时，请换一个模型。", "請求逾時。如果持續逾時，請換一個模型。", "リクエストがタイムアウトしました。続く場合は別のモデルを選んでください。");
    case "body_too_large":
      return copy("The request is larger than 10 MiB. Shorten the input or remove large attachments.", "请求超过 10 MiB。请缩短输入或移除大附件。", "請求超過 10 MiB。請縮短輸入或移除大型附件。", "リクエストが 10 MiB を超えました。入力を短くするか、大きな添付ファイルを取り除いてください。");
    case "upload_timeout":
      return copy("The gateway timed out while receiving the request. Shorten the input or remove large attachments.", "网关接收请求超时。请缩短输入或移除大附件。", "閘道接收請求逾時。請縮短輸入或移除大型附件。", "ゲートウェイでリクエストの受信がタイムアウトしました。入力を短くするか、大きな添付ファイルを取り除いてください。");
    case "request_rejected":
      return copy("The request was rejected. If this keeps happening in a new session, check model compatibility.", "请求被拒绝。如果新会话仍遇到此问题，请检查模型兼容性。", "請求遭拒絕。如果新工作階段仍遇到此問題，請檢查模型相容性。", "リクエストが拒否されました。新しいセッションでも続く場合は、モデルの互換性を確認してください。");
    case "internal":
      return copy("The gateway could not finish the request. If this keeps happening, check the request log.", "网关未能完成请求。如果持续失败，请查看请求日志。", "閘道未能完成請求。如果持續失敗，請查看請求記錄。", "ゲートウェイがリクエストを完了できませんでした。続く場合はリクエストログを確認してください。");
  }
}

const PROVIDER_FAILURES: readonly AgentVerificationFailure[] = [
  "provider_authentication", "payment", "provider_protocol", "provider_unavailable",
];

export default function AgentRequestVerification({
  agentId, agentName, autoStart, onAutoStart, onOpenProviders, onOpenRouting,
}: Props) {
  const { copy } = useLocalizedCopy();
  const headingId = useId();
  const [observation, setObservation] = useState<number | null>(null);
  const [result, setResult] = useState<DisplayStatus>({ status: "idle" });
  const action = useRef(0);

  useEffect(() => () => { action.current += 1; }, []);
  useEffect(() => {
    if (observation === null) return;
    let active = true;
    let timer: number;
    // Keep checking a displayed result while the active route can change.
    const check = async () => {
      try {
        const status = await getAgentVerification(agentId, observation);
        if (!active) return;
        setResult(status);
        if (status.status !== "invalidated") {
          timer = window.setTimeout(check, 2_000);
        }
      } catch {
        if (active) setResult({ status: "unavailable" });
      }
    };
    timer = window.setTimeout(check, 2_000);
    return () => {
      active = false;
      window.clearTimeout(timer);
      void stopAgentVerification(agentId, observation).catch(() => undefined);
    };
  }, [agentId, observation]);

  const begin = useCallback(async () => {
    const current = ++action.current;
    setObservation(null);
    setResult({ status: "starting" });
    try {
      const id = await beginAgentVerification(agentId);
      if (current !== action.current) {
        if (id !== null) void stopAgentVerification(agentId, id).catch(() => undefined);
        return;
      }
      setObservation(id);
      setResult({ status: id === null ? "unavailable" : "waiting" });
    } catch {
      if (current === action.current) setResult({ status: "unavailable" });
    }
  }, [agentId]);

  useEffect(() => {
    if (autoStart) {
      void begin();
      onAutoStart?.();
    }
  }, [autoStart, begin, onAutoStart]);

  const stop = () => {
    action.current += 1;
    setObservation(null);
    setResult({ status: "idle" });
  };

  const alternateTarget = result.status === "succeeded" && result.used_alternate_target;
  const expired = result.status === "expired_failure";
  const reason = result.status === "failed" || expired ? result.reason : null;
  const sendMessage = copy(
    `Open a new ${agentName} session and send a short message.`,
    `请新建一个 ${agentName} 会话并发送一条简短消息。`,
    `請開啟新的 ${agentName} 工作階段並傳送一則簡短訊息。`,
    `${agentName} で新しいセッションを開き、短いメッセージを送ってください。`,
  );

  const status = result.status === "succeeded"
    ? { tone: "success", label: copy("Request verified", "请求已验证", "請求已驗證", "リクエストを確認済み") }
    : result.status === "waiting"
      ? { tone: "waiting", label: copy("Waiting for a request", "等待请求", "等待請求", "リクエストを待機中") }
      : reason
        ? { tone: "failure", label: copy("Verification failed", "验证失败", "驗證失敗", "確認できませんでした") }
        : null;

  return (
    <section className="agent-detail-card agent-request-verification" aria-labelledby={headingId}>
      <div aria-live="polite" aria-atomic="true" className="agent-verification-result agent-detail-help">
        <div className="agent-verification-heading">
          <h3 id={headingId} className="agent-detail-title">{copy("First request verification", "首次请求验证", "首次請求驗證", "初回リクエストの確認")}</h3>
          {status && <span className="agent-verification-status" data-tone={status.tone}>{status.label}</span>}
        </div>
        {result.status === "idle" && (
          <p>{copy("Check which model answers your Agent’s next request.", "查看下一次 Agent 请求实际使用的模型。", "查看下一次 Agent 請求實際使用的模型。", "Agent の次のリクエストに応答するモデルを確認します。")}</p>
        )}
        {result.status === "starting" && <p>{copy("Starting the check…", "正在开始验证…", "正在開始驗證…", "確認を開始しています…")}</p>}
        {result.status === "waiting" && <>
          <p>{sendMessage}</p>
          <p>{copy(
            `This check can detect requests from any ${agentName} installation using this gateway.`,
            `此验证可检测所有通过此网关发送请求的 ${agentName} 安装。`,
            `此驗證可偵測所有透過此閘道傳送請求的 ${agentName} 安裝。`,
            `この確認では、このゲートウェイを使うすべての ${agentName} のインストールからのリクエストを検出できます。`,
          )}</p>
        </>}
        {reason && <>
          <p className="agent-verification-advice">{failureAdvice(reason, copy)}</p>
          {expired
            ? <p>{copy("This check has ended. Start a new check before sending another message.", "本轮验证已结束。请先点击「重新验证」，再发送消息。", "本輪驗證已結束。請先點擊「重新驗證」，再傳送訊息。", "この確認は終了しました。メッセージを送る前に、確認をやり直してください。")}</p>
            : <p>{copy("When you are ready, try a short message in the Agent.", "准备好后，请在 Agent 中用简短消息重试。", "準備好後，請在 Agent 中用簡短訊息重試。", "準備ができたら、Agent で短いメッセージを送ってお試しください。")}</p>}
        </>}
        {result.status === "succeeded" && <>
          <dl className="agent-verification-target">
            <dt className="agent-detail-label">{copy("Actual provider and model", "实际供应商和模型", "實際供應商和模型", "実際のプロバイダーとモデル")}</dt>
            <dd><code className="agent-detail-value">{result.upstream} / {result.model}</code></dd>
          </dl>
          {alternateTarget && <p>{copy("This request used an alternate routing target.", "本次请求使用了备用路由目标。", "本次請求使用了備用路由目標。", "このリクエストは代替ルートで処理されました。")}</p>}
        </>}
        {result.status === "timed_out" && <p>{copy("No completed request was detected in 60 seconds. Check that the Agent has loaded its current settings, then start a new check.", "60 秒内未检测到完成的请求。确认 Agent 已加载当前接入配置，然后重新验证。", "60 秒內未偵測到完成的請求。請確認 Agent 已載入目前的接入設定，再開始新的驗證。", "60 秒以内に完了したリクエストを検出できませんでした。Agent が現在の設定を読み込んだことを確認して、再試行してください。")}</p>}
        {result.status === "invalidated" && <p>{copy("The active connection or route changed. Start a new check.", "生效的接入或路由已变化，请重新验证。", "生效的接入或路由已變更，請重新驗證。", "有効な接続またはルートが変更されました。確認をやり直してください。")}</p>}
        {result.status === "unavailable" && <p>{copy("The check is unavailable. Make sure the gateway is running and try again.", "暂时无法验证。确认网关正在运行后重试。", "暫時無法驗證。請確認閘道正在執行後重試。", "確認できませんでした。ゲートウェイが稼働していることを確認して再試行してください。")}</p>}
      </div>
      <div className="agent-verification-actions">
        {reason && PROVIDER_FAILURES.includes(reason) && onOpenProviders && (
          <Button className="agent-detail-action" type="button" variant="outline" size="sm" onClick={onOpenProviders}>
            {copy("Open Providers", "打开供应商设置", "開啟供應商設定", "プロバイダー設定を開く")}
          </Button>
        )}
        {(alternateTarget || reason === "route" || reason === "request_rejected" || reason === "timeout") && onOpenRouting && (
          <Button className="agent-detail-action" type="button" variant={reason ? "outline" : "ghost"} size="sm" onClick={onOpenRouting}>
            {copy("Open Agent routing", "打开 Agent 路由", "開啟 Agent 路由", "Agent ルーティングを開く")}
          </Button>
        )}
        {result.status === "waiting" ? (
          <Button className="agent-detail-action" type="button" variant="ghost" size="sm" onClick={stop}>
            {copy("Stop waiting", "停止等待", "停止等待", "待機を停止")}
          </Button>
        ) : (
          <Button className="agent-detail-action" type="button" variant={result.status === "idle" || result.status === "starting" ? "outline" : "ghost"}
            size="sm" disabled={result.status === "starting"} onClick={() => void begin()}>
            {result.status === "idle" || result.status === "starting"
              ? copy("Verify a request", "验证请求", "驗證請求", "リクエストを確認")
              : copy("Start a new check", "重新验证", "重新驗證", "確認をやり直す")}
          </Button>
        )}
      </div>
    </section>
  );
}
