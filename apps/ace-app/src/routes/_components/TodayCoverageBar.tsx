import { createMemo, createSignal, For, onSettled, Show } from "solid-js";
import type { NetworkBlockSnapshot } from "$engine-client";
import {
    computeWeeklyCoverage,
    type MinuteRange,
    type WeekdayKey,
} from "$lib/utils/weekly-coverage";
import { localizationStore } from "$lib/stores/localization";
import * as m from "$lib/paraglide/messages.js";
import "./TodayCoverageBar.css";

const JS_DAY_TO_KEY: WeekdayKey[] = [
    "sunday",
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
];

function mergeRanges(ranges: MinuteRange[]): MinuteRange[] {
    if (ranges.length === 0) return [];
    const sorted = [...ranges].sort((a, b) => a.start - b.start);
    const merged: MinuteRange[] = [{ ...sorted[0] }];
    for (let i = 1; i < sorted.length; i += 1) {
        const last = merged[merged.length - 1];
        const next = sorted[i];
        if (next.start <= last.end) {
            last.end = Math.max(last.end, next.end);
        } else {
            merged.push({ ...next });
        }
    }
    return merged;
}

export default function TodayCoverageBar(props: {
    snapshots: NetworkBlockSnapshot[];
}) {
    const [now, setNow] = createSignal(new Date());

    onSettled(() => {
        localizationStore.detectSystemTimeFormat();
        const id = window.setInterval(() => setNow(new Date()), 60_000);
        return () => window.clearInterval(id);
    });

    const nowMinutes = createMemo(() => now().getHours() * 60 + now().getMinutes());
    const todayKey = createMemo(() => JS_DAY_TO_KEY[now().getDay()] ?? "monday");

    const coveredRanges = createMemo<MinuteRange[]>(() => {
        const enabled = props.snapshots.filter((s) => s.block.enabled);
        if (enabled.length === 0) return [];
        if (enabled.some((s) => s.block.scheduleMode === "always")) {
            return [{ start: 0, end: 24 * 60 }];
        }
        const ranges: MinuteRange[] = [];
        for (const snapshot of enabled) {
            if (snapshot.scheduleEntries.length === 0) continue;
            const weekly = computeWeeklyCoverage(snapshot.scheduleEntries);
            const row = weekly.find((d) => d.day === todayKey());
            if (row) ranges.push(...row.ranges);
        }
        return mergeRanges(ranges);
    });

    const coveredHours = createMemo(() => {
        const totalMin = coveredRanges().reduce(
            (sum, r) => sum + (r.end - r.start),
            0,
        );
        return Math.round((totalMin / 60) * 10) / 10;
    });

    const nowPercent = createMemo(
        () => `${Math.min(100, Math.max(0, (nowMinutes() / (24 * 60)) * 100))}%`,
    );

    const tickLabel = (hour: number) => {
        if (hour === 24) return m.schedule_coverage_end_marker();
        return localizationStore.formatTime(
            `${String(hour).padStart(2, "0")}:00`,
        );
    };

    return (
        <section
            class="today-coverage-panel"
            aria-label={m.control_coverage_today_title()}
            data-testid="control-today-coverage"
        >
            <div class="today-coverage-head">
                <span class="today-coverage-title">
                    {m.control_coverage_today_title()}
                </span>
                <span class="today-coverage-readout">
                    <Show
                        when={coveredHours() > 0}
                        fallback={m.control_coverage_none_today()}
                    >
                        {m.control_coverage_hours_of_day({
                            hours: String(coveredHours()),
                        })}
                    </Show>
                </span>
            </div>

            <div class="today-coverage-track" aria-hidden="true">
                <For each={coveredRanges()}>
                    {(range) => (
                        <span
                            class="today-coverage-fill"
                            style={{
                                left: `${(range.start / (24 * 60)) * 100}%`,
                                width: `${((range.end - range.start) / (24 * 60)) * 100}%`,
                            }}
                        />
                    )}
                </For>
                <span class="today-coverage-tick" style={{ left: "25%" }} />
                <span class="today-coverage-tick" style={{ left: "50%" }} />
                <span class="today-coverage-tick" style={{ left: "75%" }} />
                <span
                    class="today-coverage-now"
                    style={{ left: nowPercent() }}
                    title={m.control_coverage_now()}
                />
            </div>

            <div class="today-coverage-axis" aria-hidden="true">
                <span>{tickLabel(0)}</span>
                <span class="axis-quarter">{tickLabel(6)}</span>
                <span>{tickLabel(12)}</span>
                <span class="axis-quarter">{tickLabel(18)}</span>
                <span>{tickLabel(24)}</span>
            </div>
        </section>
    );
}
