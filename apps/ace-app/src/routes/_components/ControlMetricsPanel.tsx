import { createMemo, createSignal, For, onSettled, Show } from "solid-js";
import { Dynamic } from "@solidjs/web";
import { Globe, Lock } from "@lucide/solid";
import type {
    BlockMetricSummary,
    DailyMetricPoint,
    NetworkBlockSnapshot,
} from "$engine-client";
import { getLocale } from "$lib/paraglide/runtime";
import { localizationStore } from "$lib/stores/localization";
import { getPackIcon } from "$lib/components/ace/solid-pack-icons";
import * as m from "$lib/paraglide/messages.js";
import "./ControlMetricsPanel.css";

type MetricsTab = "daily" | "hourly" | "blocks";

export interface ControlMetricsPanelProps {
    blockedDaily: DailyMetricPoint[];
    resistanceDaily: DailyMetricPoint[];
    blockedByBlock: BlockMetricSummary[];
    blockedByHour: number[];
    snapshots: NetworkBlockSnapshot[];
}

function formatDayShort(isoDate: string): string {
    const parts = isoDate.split("-").map(Number);
    if (parts.length !== 3) return isoDate;
    const date = new Date(parts[0], parts[1] - 1, parts[2]);
    if (Number.isNaN(date.getTime())) return isoDate;
    return date.toLocaleDateString(getLocale(), {
        month: "short",
        day: "numeric",
    });
}

function formatHourTick(hour: number): string {
    return localizationStore.formatTime(`${String(hour).padStart(2, "0")}:00`);
}

function formatHourRange(hour: number): string {
    return `${formatHourTick(hour)}–${formatHourTick((hour + 1) % 24)}`;
}

export default function ControlMetricsPanel(props: ControlMetricsPanelProps) {
    const [activeTab, setActiveTab] = createSignal<MetricsTab>("daily");
    const [hoveredDayIndex, setHoveredDayIndex] = createSignal<number | null>(
        null,
    );
    const [hoveredHour, setHoveredHour] = createSignal<number | null>(null);

    onSettled(() => {
        localizationStore.detectSystemTimeFormat();
    });

    const dailySeries = createMemo(() => {
        const resByDate = new Map(
            props.resistanceDaily.map((p) => [p.date, p.count]),
        );
        if (props.blockedDaily.length > 0) {
            return props.blockedDaily.map((point) => ({
                date: point.date,
                blocked: point.count,
                resistance: resByDate.get(point.date) ?? 0,
            }));
        }
        const now = new Date();
        return Array.from({ length: 14 }, (_, idx) => {
            const d = new Date(now);
            d.setDate(now.getDate() - (13 - idx));
            const date = `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;
            return { date, blocked: 0, resistance: resByDate.get(date) ?? 0 };
        });
    });

    const totalBlocked14d = createMemo(() =>
        dailySeries().reduce((sum, item) => sum + item.blocked, 0),
    );
    const totalResistance14d = createMemo(() =>
        dailySeries().reduce((sum, item) => sum + item.resistance, 0),
    );
    const maxDailyValue = createMemo(() =>
        Math.max(
            1,
            ...dailySeries().map((d) => Math.max(d.blocked, d.resistance)),
        ),
    );
    const hasDailyData = createMemo(
        () => totalBlocked14d() > 0 || totalResistance14d() > 0,
    );

    const hoveredDay = createMemo(() => {
        const idx = hoveredDayIndex();
        if (idx === null) return null;
        return dailySeries()[idx] ?? null;
    });

    const hourlySeries = createMemo(() =>
        props.blockedByHour.length === 24
            ? props.blockedByHour
            : Array.from({ length: 24 }, () => 0),
    );
    const totalHourly = createMemo(() =>
        hourlySeries().reduce((sum, c) => sum + c, 0),
    );
    const maxHourly = createMemo(() => Math.max(1, ...hourlySeries()));
    const peakHourIndex = createMemo(() => {
        const data = hourlySeries();
        let bestIdx = 0;
        let bestVal = 0;
        for (let i = 0; i < data.length; i += 1) {
            if (data[i] > bestVal) {
                bestVal = data[i];
                bestIdx = i;
            }
        }
        return bestVal > 0 ? bestIdx : null;
    });

    const blockBreakdown = createMemo(() => {
        const byId = new Map(
            props.snapshots.map((s) => [s.block.id, s.block]),
        );
        const rows = props.blockedByBlock
            .filter((item) => item.attemptsLast7Days > 0)
            .map((item) => {
                const block = byId.get(item.networkBlockId);
                return {
                    id: item.networkBlockId,
                    name: block?.name ?? item.networkBlockId.slice(0, 8),
                    icon: block?.icon ? getPackIcon(block.icon) : Globe,
                    count: item.attemptsLast7Days,
                    exists: !!block,
                };
            });
        const total = rows.reduce((sum, r) => sum + r.count, 0);
        const max = Math.max(1, ...rows.map((r) => r.count));
        return rows.slice(0, 6).map((row) => ({
            ...row,
            share: total > 0 ? Math.round((row.count / total) * 100) : 0,
            barWidth: Math.max(6, Math.round((row.count / max) * 100)),
        }));
    });

    return (
        <section
            class="surface-panel metrics-panel"
            aria-labelledby="metrics-panel-title"
            data-testid="control-metrics-panel"
        >
            <header class="metrics-header">
                <div class="metrics-title-group">
                    <h2 id="metrics-panel-title">{m.control_metrics_title()}</h2>
                    <span class="metrics-privacy">
                        <Lock size={11} aria-hidden="true" />
                        <span>{m.control_metrics_privacy_note()}</span>
                    </span>
                </div>
                <div
                    class="metrics-tabs"
                    role="tablist"
                    aria-label={m.control_metrics_title()}
                >
                    <button
                        type="button"
                        role="tab"
                        id="metrics-tab-daily"
                        aria-controls="metrics-panel-daily"
                        aria-selected={activeTab() === "daily" ? "true" : "false"}
                        class={{ active: activeTab() === "daily" }}
                        onClick={() => setActiveTab("daily")}
                    >
                        {m.control_metrics_tab_daily()}
                    </button>
                    <button
                        type="button"
                        role="tab"
                        id="metrics-tab-hourly"
                        aria-controls="metrics-panel-hourly"
                        aria-selected={activeTab() === "hourly" ? "true" : "false"}
                        class={{ active: activeTab() === "hourly" }}
                        onClick={() => setActiveTab("hourly")}
                    >
                        {m.control_metrics_tab_hourly()}
                    </button>
                    <button
                        type="button"
                        role="tab"
                        id="metrics-tab-blocks"
                        aria-controls="metrics-panel-blocks"
                        aria-selected={activeTab() === "blocks" ? "true" : "false"}
                        class={{ active: activeTab() === "blocks" }}
                        onClick={() => setActiveTab("blocks")}
                    >
                        {m.control_metrics_tab_blocks()}
                    </button>
                </div>
            </header>

            <div class="metrics-body">
                {/* ── Tab 1: Daily 14-day bar chart ────────────────────────── */}
                <Show when={activeTab() === "daily"}>
                    <div
                        role="tabpanel"
                        id="metrics-panel-daily"
                        aria-labelledby="metrics-tab-daily"
                        class="metrics-tabpanel"
                    >
                        <div class="metrics-summary-row">
                            <div class="metrics-legend">
                                <span class="legend-item">
                                    <span class="legend-swatch swatch-blocked" />
                                    <span>{m.control_metrics_series_blocked()}</span>
                                    <strong>
                                        {totalBlocked14d().toLocaleString(
                                            getLocale(),
                                        )}
                                    </strong>
                                </span>
                                <span class="legend-item">
                                    <span class="legend-swatch swatch-resistance" />
                                    <span>
                                        {m.control_metrics_series_resistance()}
                                    </span>
                                    <strong>
                                        {totalResistance14d().toLocaleString(
                                            getLocale(),
                                        )}
                                    </strong>
                                </span>
                            </div>
                            <Show when={hoveredDay()}>
                                {(day) => (
                                    <span class="metrics-hover-readout">
                                        {formatDayShort(day().date)} ·{" "}
                                        {day().blocked.toLocaleString(
                                            getLocale(),
                                        )}{" "}
                                        /{" "}
                                        {day().resistance.toLocaleString(
                                            getLocale(),
                                        )}
                                    </span>
                                )}
                            </Show>
                        </div>

                        <div
                            class="daily-chart"
                            role="group"
                            aria-label={m.control_metrics_last_14_total({
                                count: totalBlocked14d(),
                            })}
                        >
                            <For each={dailySeries()}>
                                {(day, index) => {
                                    const blockedPct = () =>
                                        day.blocked > 0
                                            ? Math.max(
                                                  6,
                                                  Math.round(
                                                      (day.blocked /
                                                          maxDailyValue()) *
                                                          100,
                                                  ),
                                              )
                                            : 0;
                                    const resPct = () =>
                                        day.resistance > 0
                                            ? Math.max(
                                                  6,
                                                  Math.round(
                                                      (day.resistance /
                                                          maxDailyValue()) *
                                                          100,
                                                  ),
                                              )
                                            : 0;
                                    return (
                                        <button
                                            type="button"
                                            class={{
                                                "chart-day-col": true,
                                                hovered:
                                                    hoveredDayIndex() ===
                                                    index(),
                                            }}
                                            aria-label={`${formatDayShort(day.date)}: ${day.blocked} ${m.control_metrics_series_blocked()}, ${day.resistance} ${m.control_metrics_series_resistance()}`}
                                            onMouseEnter={() =>
                                                setHoveredDayIndex(index())
                                            }
                                            onMouseLeave={() =>
                                                setHoveredDayIndex(null)
                                            }
                                            onFocus={() =>
                                                setHoveredDayIndex(index())
                                            }
                                            onBlur={() =>
                                                setHoveredDayIndex(null)
                                            }
                                        >
                                            <span class="chart-bars">
                                                <span
                                                    class="bar bar-blocked"
                                                    style={{
                                                        height: `${blockedPct()}%`,
                                                    }}
                                                />
                                                <span
                                                    class="bar bar-resistance"
                                                    style={{
                                                        height: `${resPct()}%`,
                                                    }}
                                                />
                                            </span>
                                        </button>
                                    );
                                }}
                            </For>
                        </div>

                        <div class="chart-axis">
                            <span>
                                {formatDayShort(dailySeries()[0]?.date ?? "")}
                            </span>
                            <span>
                                {formatDayShort(dailySeries()[6]?.date ?? "")}
                            </span>
                            <span>
                                {formatDayShort(
                                    dailySeries()[dailySeries().length - 1]
                                        ?.date ?? "",
                                )}
                            </span>
                        </div>

                        <Show when={!hasDailyData()}>
                            <p class="metrics-empty-note">
                                {m.control_metrics_empty_daily()}
                            </p>
                        </Show>
                    </div>
                </Show>

                {/* ── Tab 2: Hourly 24h peak distribution (7d aggregate) ──── */}
                <Show when={activeTab() === "hourly"}>
                    <div
                        role="tabpanel"
                        id="metrics-panel-hourly"
                        aria-labelledby="metrics-tab-hourly"
                        class="metrics-tabpanel"
                    >
                        <Show when={peakHourIndex() !== null || hoveredHour() !== null}>
                            <div class="metrics-summary-row">
                                <span class="metrics-peak-label">
                                    <Show when={peakHourIndex() !== null}>
                                        {m.control_metrics_peak_hour({
                                            range: formatHourRange(
                                                peakHourIndex()!,
                                            ),
                                        })}
                                    </Show>
                                </span>
                                <Show when={hoveredHour() !== null}>
                                    <span class="metrics-hover-readout">
                                        {formatHourRange(hoveredHour()!)} ·{" "}
                                        {(
                                            hourlySeries()[hoveredHour()!] ?? 0
                                        ).toLocaleString(getLocale())}
                                    </span>
                                </Show>
                            </div>
                        </Show>

                        <div
                            class="hourly-chart"
                            role="group"
                            aria-label={m.control_metrics_tab_hourly()}
                        >
                            <For each={hourlySeries()} keyed={false}>
                                {(count, hour) => {
                                    const heightPct = () =>
                                        count() > 0
                                            ? Math.max(
                                                  7,
                                                  Math.round(
                                                      (count() / maxHourly()) *
                                                          100,
                                                  ),
                                              )
                                            : 0;
                                    const isPeak = () =>
                                        peakHourIndex() === hour && count() > 0;
                                    return (
                                        <button
                                            type="button"
                                            class={{
                                                "chart-hour-col": true,
                                                peak: isPeak(),
                                                hovered: hoveredHour() === hour,
                                            }}
                                            aria-label={`${formatHourRange(hour)}: ${count()}`}
                                            onMouseEnter={() =>
                                                setHoveredHour(hour)
                                            }
                                            onMouseLeave={() =>
                                                setHoveredHour(null)
                                            }
                                            onFocus={() => setHoveredHour(hour)}
                                            onBlur={() => setHoveredHour(null)}
                                        >
                                            <span
                                                class="hour-bar"
                                                style={{
                                                    height: `${heightPct()}%`,
                                                }}
                                            />
                                        </button>
                                    );
                                }}
                            </For>
                        </div>

                        <div class="chart-axis">
                            <span>{formatHourTick(0)}</span>
                            <span>{formatHourTick(6)}</span>
                            <span>{formatHourTick(12)}</span>
                            <span>{formatHourTick(18)}</span>
                            <span>{formatHourTick(23)}</span>
                        </div>

                        <Show when={totalHourly() === 0}>
                            <p class="metrics-empty-note">
                                {m.control_metrics_empty_hourly()}
                            </p>
                        </Show>
                    </div>
                </Show>

                {/* ── Tab 3: Per-block 7-day breakdown ────────────────────── */}
                <Show when={activeTab() === "blocks"}>
                    <div
                        role="tabpanel"
                        id="metrics-panel-blocks"
                        aria-labelledby="metrics-tab-blocks"
                        class="metrics-tabpanel"
                    >
                        <Show
                            when={blockBreakdown().length > 0}
                            fallback={
                                <p class="metrics-empty-note">
                                    {m.control_metrics_empty_blocks()}
                                </p>
                            }
                        >
                            <div class="block-breakdown-list">
                                <For each={blockBreakdown()}>
                                    {(row) => (
                                        <a
                                            class="block-breakdown-row"
                                            href={
                                                row.exists
                                                    ? "/network-blocks?block=" +
                                                      encodeURIComponent(row.id)
                                                    : "/network-blocks"
                                            }
                                        >
                                            <div class="breakdown-top">
                                                <span class="breakdown-identity">
                                                    <span
                                                        class="breakdown-icon"
                                                        aria-hidden="true"
                                                    >
                                                        <Dynamic
                                                            component={row.icon}
                                                            size={14}
                                                            strokeWidth={1.8}
                                                        />
                                                    </span>
                                                    <strong>{row.name}</strong>
                                                </span>
                                                <span class="breakdown-numbers">
                                                    <strong>
                                                        {row.count.toLocaleString(
                                                            getLocale(),
                                                        )}
                                                    </strong>
                                                    <span>{row.share}%</span>
                                                </span>
                                            </div>
                                            <span
                                                class="breakdown-track"
                                                aria-hidden="true"
                                            >
                                                <span
                                                    class="breakdown-fill"
                                                    style={{
                                                        width: `${row.barWidth}%`,
                                                    }}
                                                />
                                            </span>
                                        </a>
                                    )}
                                </For>
                            </div>
                        </Show>
                    </div>
                </Show>
            </div>
        </section>
    );
}
