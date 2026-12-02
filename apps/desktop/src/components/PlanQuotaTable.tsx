import { useCallback, useEffect, useRef, useState } from "react";
import { RefreshCw, Settings2 } from "lucide-react";
import { openUrl } from "@tauri-apps/plugin-opener";
import { getPlanQuotas, setGrokPlanLinked, type PlanQuotaAccount, type PlanQuotaReport, type PlanQuotaWindow } from "../api";
import { humanizeAppError } from "../errors";
import { useLocalizedCopy, type LocalizedCopy } from "./LanguageProvider";
import { Button } from "./ui/button";
import { Dialog, DialogContent, DialogDescription, DialogHeader, DialogTitle, DialogTrigger } from "./ui/dialog";
import "./PlanQuotaTable.css";

const GROK_USAGE_URL = "https://grok.com/dashboard/usage";
const QUOTA_POLL_MS = 60_000;

function validTime(value: number | null): value is number {
  return value != null && Number.isFinite(new Date(value).getTime());
}

function formatTime(value: number, language: string) {
  return new Intl.DateTimeFormat(language, {
    month: "short", day: "numeric", hour: "2-digit", minute: "2-digit",
  }).format(value);
}

function windowLabel(label: string, copy: LocalizedCopy) {
  const duration = /^(\d+)\s*(h|d|min|m|s)$/.exec(label);
  if (!duration) return label;
  const [, count, unit] = duration;
  if (unit === "h") return copy(`${count} h`, `${count} 小时`, `${count} 小時`, `${count} 時間`);
  if (unit === "d") return copy(`${count} d`, `${count} 天`, `${count} 天`, `${count} 日`);
  if (unit === "s") return copy(`${count} s`, `${count} 秒`, `${count} 秒`, `${count} 秒`);
  return copy(`${count} min`, `${count} 分钟`, `${count} 分鐘`, `${count} 分`);
}

function isReadable({ remaining_percent: value }: PlanQuotaWindow) {
  return value != null && Number.isFinite(value) && value >= 0 && value <= 100;
}

function QuotaWindow({ item, name }: { item: PlanQuotaWindow; name: string }) {
  const { language, copy } = useLocalizedCopy();
  const label = windowLabel(item.label, copy);
  const percent = isReadable(item) ? item.remaining_percent : null;

  return (
    <div className="plan-quota-window">
      <div>
        {percent != null && <strong>{new Intl.NumberFormat(language, { style: "percent", maximumFractionDigits: 1 }).format(percent / 100)}</strong>}
        <span>{label}</span>
        {validTime(item.reset_at_ms) && (
          <span>{copy("Resets", "重置", "重置", "リセット")} {formatTime(item.reset_at_ms, language)}</span>
        )}
      </div>
      {percent != null && (
        <meter min={0} max={100} value={percent} aria-label={
          copy(`${name} ${label} remaining`, `${name} ${label}剩余`, `${name} ${label}剩餘`, `${name} ${label}の残り`)
        } />
      )}
    </div>
  );
}

function PlanQuotaRow({ account, onError }: { account: PlanQuotaAccount; onError: (error: unknown) => void }) {
  const { language, copy } = useLocalizedCopy();
  const [primary, secondary] = account.windows.filter(isReadable);
  const status = account.status === "stale" ? copy("Last known", "上次读数", "上次讀數", "前回の値")
    : !primary || account.status === "unavailable" ? copy("Unavailable", "暂未读取", "暫未讀取", "取得不可") : null;

  return (
    <tr>
      <th scope="row">{account.label}</th>
      <td>
        {status && <span className="plan-quota-status">{status}</span>}
        {primary && <QuotaWindow item={primary} name={account.label} />}
      </td>
      <td className="plan-quota-secondary">
        {secondary ? <QuotaWindow item={secondary} name={account.label} /> : <span aria-hidden="true">—</span>}
      </td>
      <td>
        <Dialog>
          <DialogTrigger asChild>
            <Button type="button" variant="link" size="sm" className="plan-quota-details-button"
              aria-label={copy(`View ${account.label} quota`, `查看 ${account.label} 额度详情`, `查看 ${account.label} 額度詳情`, `${account.label} のクォータ詳細`)}>
              {copy("Details", "详情", "詳情", "詳細")}
            </Button>
          </DialogTrigger>
          <DialogContent closeLabel={copy("Close", "关闭", "關閉", "閉じる")}>
            <DialogHeader>
              <DialogTitle>{account.label}</DialogTitle>
              <DialogDescription>
                {validTime(account.checked_at_ms)
                  ? `${copy("Last reading", "最后读数", "最後讀數", "前回の値")} ${formatTime(account.checked_at_ms, language)}`
                  : copy("Plan quota", "套餐额度", "方案額度", "プランのクォータ")}
              </DialogDescription>
            </DialogHeader>
            {status && <p className="plan-quota-status">{status}</p>}
            {account.windows.length > 0 && <div className="plan-quota-dialog-windows">
              {account.windows.map((item, index) => <QuotaWindow key={index} item={item} name={account.label} />)}
            </div>}
            {account.usage_url && (
              <Button type="button" variant="outline" onClick={() => {
                if (account.usage_url) void openUrl(account.usage_url).catch(onError);
              }}>
                {copy("Open official usage page", "打开官方用量页", "開啟官方用量頁", "公式の使用量ページを開く")}
              </Button>
            )}
          </DialogContent>
        </Dialog>
      </td>
    </tr>
  );
}

export default function PlanQuotaTable() {
  const { language, copy } = useLocalizedCopy();
  const [report, setReport] = useState<PlanQuotaReport | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState("");
  const [saving, setSaving] = useState(false);
  const [manageError, setManageError] = useState("");
  const generation = useRef(0);

  const refresh = useCallback(async (force: boolean) => {
    const request = ++generation.current;
    setLoading(true);
    setError("");
    try {
      const next = await getPlanQuotas(force);
      if (request === generation.current) setReport(next);
    } catch (error) {
      if (request !== generation.current) return;
      setError(humanizeAppError(error));
      setReport((previous) => previous && ({
        ...previous,
        accounts: previous.accounts.map((item) => ({
          ...item, status: item.windows.some(isReadable) ? "stale" : "unavailable",
        })),
      }));
    } finally {
      if (request === generation.current) setLoading(false);
    }
  }, []);

  useEffect(() => {
    void refresh(false);
    const timer = window.setInterval(() => void refresh(false), QUOTA_POLL_MS);
    return () => {
      generation.current += 1;
      window.clearInterval(timer);
    };
  }, [refresh]);

  const accounts = (report?.accounts ?? []).filter((account) =>
    account.provider !== "antigravity" || (account.status === "available" && account.windows.some(isReadable)),
  );
  const lastReading = accounts.reduce((latest, { checked_at_ms }) =>
    validTime(checked_at_ms) ? Math.max(latest, checked_at_ms) : latest, 0);
  const heading = copy("Plan quota", "套餐额度", "方案額度", "プランのクォータ");

  async function saveGrok(linked: boolean) {
    setSaving(true);
    setManageError("");
    try {
      await setGrokPlanLinked(linked);
      setReport((previous) => previous && { ...previous, grok_plan_linked: linked });
      await refresh(false);
    } catch (error) {
      setManageError(humanizeAppError(error));
    } finally {
      setSaving(false);
    }
  }

  return (
    <section className="plan-quota-section" aria-label={heading}>
      <header>
        <h2>{heading}</h2>
        <div className="plan-quota-actions">
          {lastReading > 0 && <span>{copy("Last reading", "最后读数", "最後讀數", "前回の値")} {formatTime(lastReading, language)}</span>}
          <Button type="button" variant="outline" size="sm" aria-disabled={loading} aria-busy={loading}
            onClick={() => { if (!loading) void refresh(true); }}>
            <RefreshCw aria-hidden="true" />{copy("Refresh quota", "刷新额度", "重新整理額度", "クォータを更新")}
          </Button>
          {report?.grok_plan_linked != null && <Dialog onOpenChange={(open) => { if (open) setManageError(""); }}>
            <DialogTrigger asChild>
              <Button type="button" variant="ghost" size="sm">
                <Settings2 aria-hidden="true" />{copy("Manage plans", "套餐设置", "方案設定", "プラン設定")}
              </Button>
            </DialogTrigger>
            <DialogContent closeLabel={copy("Close", "关闭", "關閉", "閉じる")}>
              <DialogHeader>
                <DialogTitle>{copy("Manage plans", "套餐设置", "方案設定", "プラン設定")}</DialogTitle>
                <DialogDescription>{copy(
                  "Add a Grok Build plan after confirming your subscription on the official page.",
                  "请先在官方用量页确认你的订阅，再添加 Grok Build 套餐。",
                  "請先在官方用量頁確認你的訂閱，再新增 Grok Build 方案。",
                  "公式ページで確認した Grok Build プランを追加します。",
                )}</DialogDescription>
              </DialogHeader>
              <label className="plan-quota-manage-option">
                <input type="checkbox" checked={report?.grok_plan_linked ?? false} disabled={saving || !report}
                  onChange={(event) => void saveGrok(event.target.checked)} />
                {copy("I have a Grok Build plan", "我有 Grok Build 套餐", "我有 Grok Build 方案", "Grok Build プランを利用中")}
              </label>
              <Button type="button" variant="outline" onClick={() => void openUrl(GROK_USAGE_URL).catch((error) => setManageError(humanizeAppError(error)))}>
                {copy("Open Grok usage", "打开 Grok 用量页", "開啟 Grok 用量頁", "Grok の使用量を開く")}
              </Button>
              {manageError && <p role="alert">{manageError}</p>}
            </DialogContent>
          </Dialog>}
        </div>
      </header>
      {error && <p className="plan-quota-status" role="alert">{error}</p>}
      {accounts.length ? (
        <table className="plan-quota-table" aria-label={heading}>
          <thead>
            <tr>
              <th scope="col">{copy("Plan", "套餐", "方案", "プラン")}</th>
              <th scope="col">{copy("Primary allowance remaining", "主要额度剩余", "主要額度剩餘", "主な利用枠の残り")}</th>
              <th scope="col" className="plan-quota-secondary">{copy("Other allowance remaining", "其他额度剩余", "其他額度剩餘", "その他の利用枠の残り")}</th>
              <th scope="col">{copy("Details", "详情", "詳情", "詳細")}</th>
            </tr>
          </thead>
          <tbody>{accounts.map((account) => <PlanQuotaRow key={account.id} account={account} onError={(error) => setError(humanizeAppError(error))} />)}</tbody>
        </table>
      ) : !error && <p className="plan-quota-empty" role="status">{loading
        ? copy("Loading plan quota…", "正在加载套餐额度…", "正在載入方案額度…", "プランのクォータを読み込み中…")
        : copy("No plan quota to display.", "暂无可显示的套餐额度。", "暫無可顯示的方案額度。", "表示できるプランのクォータはありません。")}</p>}
    </section>
  );
}
