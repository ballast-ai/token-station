import { useId, useState } from "react";
import type { AggView } from "../api";
import { useLocalizedCopy } from "./LanguageProvider";
import { normalizeBuckets, type UsageTrendRange } from "./UsageTrendChart";
import "./UsageAgentTrend.css";

type TrendPoint = [number, string, number];
const OTHER = "(other-agents)";

export default function UsageAgentTrend({
  groups, points, range, displayName,
}: {
  groups: [string, AggView][];
  points: TrendPoint[];
  range: UsageTrendRange;
  displayName: (agent: string) => string;
}) {
  const { language, copy } = useLocalizedCopy();
  const detailId = useId();
  const [active, setActive] = useState<number | null>(null);
  const { buckets, unit } = normalizeBuckets(groups, range, Date.now());
  const agentTotals = new Map<string, number>();
  for (const [, agent, tokens] of points) {
    agentTotals.set(agent, (agentTotals.get(agent) ?? 0) + tokens);
  }
  const ordered = [...agentTotals].sort(([a, first], [b, second]) => second - first || a.localeCompare(b));
  const agents = ordered.slice(0, 6).map(([agent]) => agent);
  const separate = new Set(agents);
  if (ordered.length > separate.size) agents.push(OTHER);
  const agentName = (id: string) => id === OTHER
    ? copy("Other Agents", "其他 Agent", "其他 Agent", "その他の Agent")
    : displayName(id);
  const amounts = new Map<number, Map<string, number>>();
  for (const [time, id, tokens] of points) {
    const series = amounts.get(time) ?? new Map<string, number>();
    const key = separate.has(id) ? id : OTHER;
    series.set(key, (series.get(key) ?? 0) + tokens);
    amounts.set(time, series);
  }
  const columns = buckets.map(({ timestamp }) => {
    const values = agents.map((agent) => amounts.get(timestamp)?.get(agent) ?? 0);
    return { timestamp, values, total: values.reduce((sum, value) => sum + value, 0) };
  });
  const maximum = columns.reduce((top, column) => Math.max(top, column.total), 0);
  const unitStep = maximum === 0 ? 1 : Math.pow(10, Math.floor(Math.log10(maximum / 4)));
  const step = Math.ceil(maximum / 4 / unitStep) * unitStep || 1;
  const tickStep = Math.max(1, Math.floor((columns.length - 1) / 5));
  const exact = new Intl.NumberFormat(language);
  const compact = new Intl.NumberFormat(language, { notation: "compact", maximumFractionDigits: 1 });
  const short = new Intl.DateTimeFormat(language, unit === "hour"
    ? { hour: "2-digit", minute: "2-digit", hourCycle: "h23" }
    : { month: "numeric", day: "numeric" });
  const detailed = new Intl.DateTimeFormat(language, unit === "hour"
    ? { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit", hourCycle: "h23" }
    : { year: "numeric", month: "short", day: "numeric" });
  const selected = columns.find((column) => column.timestamp === active);

  return (
    <div className="usage-agent-trend">
      <ul className="usage-agent-legend" aria-label={copy("Agents", "Agent 图例", "Agent 圖例", "Agent 凡例")}>
        {agents.map((agent, index) => <li key={agent}><i data-tone={index} aria-hidden="true" />{agentName(agent)}</li>)}
      </ul>
      <div className="usage-agent-chart" role="group" aria-label={copy("Tokens over time by Agent", "按 Agent 查看 Token 趋势", "按 Agent 檢視 Token 趨勢", "Agent ごとのトークン推移")}>
        <div className="usage-agent-scale" aria-hidden="true">
          {[4, 3, 2, 1, 0].map((tick) => <span key={tick}>{compact.format(tick * step)}</span>)}
        </div>
        <div className="usage-agent-bars">
          {columns.map((column) => column.total === 0 ? <div key={column.timestamp} aria-hidden="true" /> :
            <button key={column.timestamp} type="button" aria-label={`${detailed.format(column.timestamp)} · ${exact.format(column.total)} Token`}
              aria-describedby={active === column.timestamp ? detailId : undefined}
              onFocus={() => setActive(column.timestamp)} onMouseEnter={() => setActive(column.timestamp)}
              onClick={() => setActive(column.timestamp)}>
              <span className="usage-agent-stack" style={{ height: `${100 * column.total / (4 * step)}%` }}>
                {column.values.map((value, index) => value > 0 &&
                  <span key={index} data-tone={index} style={{ height: `${100 * value / column.total}%` }} />)}
              </span>
            </button>)}
        </div>
        <div className="usage-agent-axis" aria-hidden="true">
          {columns.map(({ timestamp }, index) => <span key={timestamp}>{index % tickStep === 0 ? short.format(timestamp) : ""}</span>)}
        </div>
      </div>
      <div className="usage-agent-point" id={detailId}>
        {selected && <>
          <strong>{detailed.format(selected.timestamp)}</strong>
          {selected.values.map((value, index) => value > 0 &&
            <span key={agents[index]}>{agentName(agents[index])} {exact.format(value)} Token</span>)}
        </>}
      </div>
    </div>
  );
}
