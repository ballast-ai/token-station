import { useId, useMemo, useState } from "react";
import type { AggView } from "../api";
import { useLocalizedCopy } from "./LanguageProvider";
import { normalizeBuckets, tickIndexes, type UsageTrendRange } from "./UsageTrendChart";
import "./UsageStackedTrend.css";

type TrendPoint = [number, string, number];
const OTHER = "(other-agents)";

export default function UsageStackedTrend({
  groups, points, range, nowMs, displayName, modelView,
}: {
  groups: [string, AggView][];
  points: TrendPoint[];
  range: UsageTrendRange;
  nowMs: number;
  displayName: (id: string) => string;
  modelView?: { tones: ReadonlyMap<string, number>; highlight: string | null };
}) {
  const { language, copy } = useLocalizedCopy();
  const detailId = useId();
  const [active, setActive] = useState<number | null>(null);
  const modelTones = modelView?.tones;
  const { columns, series, observed, unit } = useMemo(() => {
    const { buckets, unit } = normalizeBuckets(groups, range, nowMs, points.map(([timestamp]) => timestamp));
    const totals = new Map<string, number>();
    if (!modelTones) {
      for (const [, id, tokens] of points) totals.set(id, (totals.get(id) ?? 0) + tokens);
    }
    const series = modelTones ? [...modelTones.keys()]
      : [...totals].sort(([a, first], [b, second]) => second - first || a.localeCompare(b))
        .slice(0, 6).map(([id]) => id);
    if (totals.size > series.length) series.push(OTHER);
    const indexes = new Map(series.map((id, index) => [id, index]));
    const amounts = new Map<number, Map<number, number>>();
    const observed = new Set<string>();
    for (const [time, id, tokens] of points) {
      const index = indexes.get(id) ?? indexes.get(OTHER);
      if (index === undefined || tokens <= 0) continue;
      const values = amounts.get(time) ?? new Map<number, number>();
      values.set(index, (values.get(index) ?? 0) + tokens);
      amounts.set(time, values);
      observed.add(id);
    }
    const columns = buckets.map(({ timestamp }) => {
      const values = [...(amounts.get(timestamp) ?? [])].sort(([a], [b]) => a - b);
      return { timestamp, values, total: values.reduce((sum, [, value]) => sum + value, 0) };
    });
    return { columns, series, observed, unit };
  }, [groups, modelTones, nowMs, points, range]);
  const highlightedSeries = modelView?.highlight != null && observed.has(modelView.highlight)
    ? modelView.highlight : null;
  const seriesName = (id: string) => !modelView && id === OTHER
    ? copy("Other Agents", "其他 Agent", "其他 Agent", "その他の Agent")
    : displayName(id);
  const maximum = columns.reduce((top, column) => Math.max(top, column.total), 0);
  const unitStep = maximum === 0 ? 1 : Math.pow(10, Math.floor(Math.log10(maximum / 4)));
  const step = Math.ceil(maximum / 4 / unitStep) * unitStep || 1;
  const tickStep = Math.max(1, Math.floor((columns.length - 1) / 5));
  const timestamps = columns.map(({ timestamp }) => timestamp);
  const bucketMs = unit === "hour" ? 3_600_000 : 86_400_000;
  const elapsedAxis = range === "all" || (unit === "hour" &&
    timestamps.some((time, index) => index > 0 && time - timestamps[index - 1] !== bucketMs));
  const ticks = elapsedAxis ? new Set(tickIndexes(timestamps)) : null;
  const first = timestamps[0] ?? 0;
  const last = timestamps[timestamps.length - 1] ?? first;
  const span = last - first + bucketMs;
  const left = (timestamp: number) => `${100 * (timestamp - first + bucketMs / 2) / span}%`;
  const width = (timestamp: number, index: number) => `${100 * Math.min(
    bucketMs, timestamp - (timestamps[index - 1] ?? timestamp - bucketMs),
    (timestamps[index + 1] ?? timestamp + bucketMs) - timestamp,
  ) / span}%`;
  const exact = new Intl.NumberFormat(language);
  const percent = new Intl.NumberFormat(language, { style: "percent", maximumFractionDigits: 1 });
  const compact = new Intl.NumberFormat(language, { notation: "compact", maximumFractionDigits: 1 });
  const short = new Intl.DateTimeFormat(language, unit === "hour"
    ? { hour: "2-digit", minute: "2-digit", hourCycle: "h23" }
    : { month: "numeric", day: "numeric" });
  const detailed = new Intl.DateTimeFormat(language, unit === "hour"
    ? { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit", hourCycle: "h23" }
    : { year: "numeric", month: "short", day: "numeric" });
  const selected = columns.find((column) => column.timestamp === active);

  return (
    <div className={`usage-stacked-trend${modelView ? " usage-model-trend" : ""}`}>
      {!modelView && <ul className="usage-stacked-legend" aria-label={copy("Agents", "Agent 图例", "Agent 圖例", "Agent 凡例")}>
        {series.map((id, index) => <li key={id}><i data-tone={index} aria-hidden="true" />{seriesName(id)}</li>)}
      </ul>}
      <div className="usage-stacked-chart" role="group" aria-label={modelView
        ? copy("Tokens over time by model", "按模型查看 Token 趋势", "按模型檢視 Token 趨勢", "モデルごとのトークン推移")
        : copy("Tokens over time by Agent", "按 Agent 查看 Token 趋势", "按 Agent 檢視 Token 趨勢", "Agent ごとのトークン推移")}>
        <div className="usage-stacked-scale" aria-hidden="true">
          {[4, 3, 2, 1, 0].map((tick) => <span key={tick}>{compact.format(tick * step)}</span>)}
        </div>
        <div className="usage-stacked-bars" data-elapsed={elapsedAxis || undefined}>
          {columns.map((column, index) => column.total === 0
            ? !elapsedAxis && <div key={column.timestamp} aria-hidden="true" />
            : <button key={column.timestamp} type="button" aria-label={`${detailed.format(column.timestamp)} · ${exact.format(column.total)} Token`}
              style={elapsedAxis ? { left: left(column.timestamp), width: width(column.timestamp, index) } : undefined}
              aria-describedby={active === column.timestamp ? detailId : undefined}
              onFocus={() => setActive(column.timestamp)} onMouseEnter={() => setActive(column.timestamp)}
              onClick={() => setActive(column.timestamp)}>
              <span className="usage-stacked-bar" style={{ height: `${100 * column.total / (4 * step)}%` }}>
                {column.values.map(([index, value]) =>
                  <span key={series[index]} data-series={series[index]} data-tone={modelView?.tones.get(series[index]) ?? index}
                    data-highlighted={highlightedSeries == null ? undefined : series[index] === highlightedSeries}
                    style={{ height: `${100 * value / column.total}%` }} />)}
              </span>
            </button>)}
        </div>
        <div className="usage-stacked-axis" aria-hidden="true" data-elapsed={elapsedAxis || undefined}>
          {columns.map(({ timestamp }, index) => ticks && !ticks.has(index) ? null :
            <span key={timestamp} style={elapsedAxis ? { left: left(timestamp) } : undefined}
              data-edge={index === 0 && index === columns.length - 1 ? undefined
                : index === 0 ? "start" : index === columns.length - 1 ? "end" : undefined}>
              {ticks || index % tickStep === 0 ? short.format(timestamp) : ""}
            </span>)}
        </div>
      </div>
      <div className="usage-stacked-point" id={detailId}>
        {selected && <>
          <strong>{detailed.format(selected.timestamp)}</strong>
          {selected.values.map(([index, value]) =>
            <span key={series[index]}>{seriesName(series[index])} {exact.format(value)} Token
              {modelView && ` · ${percent.format(value / selected.total)}`}</span>)}
        </>}
      </div>
    </div>
  );
}
