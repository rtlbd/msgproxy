// Messages per day, as stacked columns: what was delivered, what is still on its way, and what
// failed. Three groups, not seven statuses: the question the overview answers is "is it
// getting through?". Colours validated with the dataviz validator against the leaf surface
// (CVD ΔE ≥ 14); jute is under 3:1 there, so the legend, the tooltip and the table carry
// every value in words.

import { useEffect, useId, useMemo, useRef, useState } from "react";
import type { ByStatus, ChartDay } from "../api/types";
import { cx, formatCount, td, th } from "./index";

export const GROUPS = [
  { key: "delivered", label: "Delivered or read", color: "#2e8b57", statuses: ["delivered", "read"] },
  { key: "on_the_way", label: "On the way", color: "#d6a419", statuses: ["queued", "sending", "sent"] },
  { key: "failed", label: "Failed or unknown", color: "#c2412b", statuses: ["failed", "unknown"] },
] as const;

export type GroupKey = (typeof GROUPS)[number]["key"];

export function grouped(by: Partial<ByStatus>): Record<GroupKey, number> {
  const out = { delivered: 0, on_the_way: 0, failed: 0 } as Record<GroupKey, number>;
  for (const g of GROUPS) {
    out[g.key] = g.statuses.reduce((sum, s) => sum + (by[s as keyof ByStatus] ?? 0), 0);
  }
  return out;
}

/** Round tick values from 0 to at least `max`: 0, 5, 10 / 0, 200, 400 / … */
export function ticks(max: number, count = 4): number[] {
  if (max <= 0) return [0, 1];
  const raw = max / count;
  const magnitude = 10 ** Math.floor(Math.log10(raw));
  const step = [1, 2, 2.5, 5, 10].map((m) => m * magnitude).find((s) => s >= raw) ?? raw;
  const whole = Math.max(1, Math.round(step));
  const out: number[] = [];
  for (let v = 0; v < max + whole; v += whole) out.push(v);
  return out;
}

export function compact(n: number) {
  return n >= 10_000 ? `${Math.round(n / 1000)}K` : formatCount(n);
}

function dayLabel(day: string, withYear = false) {
  const d = new Date(`${day}T00:00:00Z`);
  return d.toLocaleDateString(undefined, {
    month: "short",
    day: "numeric",
    timeZone: "UTC",
    ...(withYear ? { year: "numeric" } : {}),
  });
}

const HEIGHT = 220;
const PAD = { top: 12, right: 8, bottom: 28, left: 44 };
const GAP = 2;

export function DailyChart({ days }: { days: ChartDay[] }) {
  const ref = useRef<HTMLDivElement>(null);
  const [width, setWidth] = useState(640);
  const [hover, setHover] = useState<number | null>(null);
  const titleId = useId();
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    const measure = () => setWidth(Math.max(280, el.clientWidth));
    measure();
    if (typeof ResizeObserver === "undefined") return;
    const ro = new ResizeObserver(measure);
    ro.observe(el);
    return () => ro.disconnect();
  }, []);

  const rows = useMemo(() => days.map((d) => ({ day: d.day, total: d.total, g: grouped(d.by_status) })), [days]);
  const max = Math.max(0, ...rows.map((r) => r.total));
  const yTicks = ticks(max);
  const top = yTicks[yTicks.length - 1]!;
  const plotW = width - PAD.left - PAD.right;
  const plotH = HEIGHT - PAD.top - PAD.bottom;
  const band = plotW / Math.max(rows.length, 1);
  const barW = Math.min(24, Math.max(4, band - GAP));
  const y = (v: number) => PAD.top + plotH - (v / top) * plotH;
  const every = Math.ceil(rows.length / Math.max(2, Math.floor(plotW / 64)));
  const empty = max === 0;

  return (
    <figure className="flex flex-col gap-3">
      <figcaption id={titleId} className="sr-only">
        Messages accepted per day over the last {rows.length} days, by what became of them
      </figcaption>
      <ul className="flex flex-wrap gap-x-5 gap-y-1 text-[0.9rem] text-ink" aria-label="Legend">
        {GROUPS.map((g) => (
          <li key={g.key} className="inline-flex items-center gap-2">
            <span aria-hidden="true" className="inline-block size-3 rounded-[3px]" style={{ background: g.color }} />
            {g.label}
          </li>
        ))}
      </ul>
      <div ref={ref} className="relative">
        <svg
          width={width}
          height={HEIGHT}
          role="img"
          aria-labelledby={titleId}
          className="block max-w-full"
          onMouseLeave={() => setHover(null)}
        >
          {yTicks.map((t) => (
            <g key={t}>
              <line x1={PAD.left} x2={width - PAD.right} y1={y(t)} y2={y(t)} stroke="#dfe6da" strokeWidth={1} />
              <text x={PAD.left - 8} y={y(t)} dy="0.32em" textAnchor="end" className="fill-moss text-[11px] tabular-nums">
                {compact(t)}
              </text>
            </g>
          ))}
          {rows.map((r, i) => {
            const x = PAD.left + i * band + (band - barW) / 2;
            let base = y(0);
            const parts = GROUPS.filter((g) => r.g[g.key] > 0);
            return (
              <g key={r.day}>
                {parts.map((g, k) => {
                  const h = (r.g[g.key] / top) * plotH;
                  const gap = k > 0 ? GAP : 0;
                  const segTop = base - h;
                  const rect = { x, y: segTop + 0, w: barW, h: Math.max(0, h - gap) };
                  base = segTop;
                  const last = k === parts.length - 1;
                  return (
                    <path
                      key={g.key}
                      d={roundedTop(rect.x, rect.y, rect.w, rect.h, last ? Math.min(4, rect.h, barW / 2) : 0)}
                      fill={g.color}
                      opacity={hover === null || hover === i ? 1 : 0.55}
                    />
                  );
                })}
                {i % every === 0 && (
                  <text x={x + barW / 2} y={HEIGHT - 8} textAnchor="middle" className="fill-moss text-[11px]">
                    {dayLabel(r.day)}
                  </text>
                )}
                {/* The hit target is the whole column of the band, taller than the bar. */}
                <rect
                  x={PAD.left + i * band}
                  y={PAD.top}
                  width={band}
                  height={plotH}
                  fill="transparent"
                  onMouseEnter={() => setHover(i)}
                />
              </g>
            );
          })}
          <line x1={PAD.left} x2={width - PAD.right} y1={y(0)} y2={y(0)} stroke="#b9c6b2" strokeWidth={1} />
        </svg>
        {empty && (
          <p className="pointer-events-none absolute inset-x-0 top-[38%] text-center text-[0.95rem] text-moss">
            No messages in these days yet.
          </p>
        )}
        {hover !== null && rows[hover] && (
          <Tooltip
            row={rows[hover]}
            left={Math.min(width - 190, Math.max(0, PAD.left + hover * band + band / 2 - 90))}
          />
        )}
      </div>
      <details className="text-[0.95rem]">
        <summary className="cursor-pointer font-semibold text-bottle">Show as a table</summary>
        <div className="mt-2 max-h-80 overflow-y-auto">
          <table className="w-full border-collapse text-left">
            <thead>
              <tr>
                <th className={th}>Day (UTC)</th>
                {GROUPS.map((g) => (
                  <th key={g.key} className={cx(th, "text-right")}>
                    {g.label}
                  </th>
                ))}
                <th className={cx(th, "text-right")}>All</th>
              </tr>
            </thead>
            <tbody>
              {[...rows].reverse().map((r) => (
                <tr key={r.day}>
                  <td className={td}>{dayLabel(r.day, true)}</td>
                  {GROUPS.map((g) => (
                    <td key={g.key} className={cx(td, "text-right tabular-nums")}>
                      {formatCount(r.g[g.key])}
                    </td>
                  ))}
                  <td className={cx(td, "text-right tabular-nums")}>{formatCount(r.total)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </details>
    </figure>
  );
}

function Tooltip({ row, left }: { row: { day: string; total: number; g: Record<GroupKey, number> }; left: number }) {
  return (
    <div
      role="status"
      className="pointer-events-none absolute top-0 w-[180px] rounded-field border border-line bg-white px-3 py-2 text-[0.85rem] shadow-[0_12px_30px_-16px_rgba(15,59,44,0.5)]"
      style={{ left }}
    >
      <p className="font-semibold text-ink">{dayLabel(row.day, true)}</p>
      <ul className="mt-1 flex flex-col gap-0.5">
        {GROUPS.map((g) => (
          <li key={g.key} className="flex items-center justify-between gap-2 text-ink">
            <span className="inline-flex items-center gap-1.5">
              <span aria-hidden="true" className="inline-block size-2.5 rounded-[2px]" style={{ background: g.color }} />
              {g.label}
            </span>
            <span className="tabular-nums">{formatCount(row.g[g.key])}</span>
          </li>
        ))}
        <li className="mt-0.5 flex justify-between border-t border-line pt-0.5 font-semibold text-ink">
          <span>All</span>
          <span className="tabular-nums">{formatCount(row.total)}</span>
        </li>
      </ul>
    </div>
  );
}

/** A rectangle whose top corners are rounded by `r` and whose base is square. */
function roundedTop(x: number, y: number, w: number, h: number, r: number) {
  if (h <= 0) return "";
  if (r <= 0) return `M${x},${y}h${w}v${h}h${-w}Z`;
  return `M${x},${y + h}V${y + r}Q${x},${y} ${x + r},${y}H${x + w - r}Q${x + w},${y} ${x + w},${y + r}V${y + h}Z`;
}
