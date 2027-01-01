import { createEffect, createMemo, For, onSettled, Show } from "solid-js";
import { Dynamic } from "@solidjs/web";
import { dashboardStore } from "$lib/stores/dashboard";
import { engineStore } from "$lib/stores/engine";
import {
    ArrowRight,
    ArrowUpRight,
    BookOpen,
    Clock3,
    FolderTree,
    Globe,
    LockKeyhole,
    Plus,
    Shield,
    ShieldCheck,
    SlidersHorizontal,
    WifiOff,
} from "@lucide/solid";
import * as m from "$lib/paraglide/messages.js";
import { countMessage } from "$lib/utils/count-message";
import { getLocale } from "$lib/paraglide/runtime";
import type { NetworkBlockSnapshot } from "$engine-client";
import PageLayout from "$lib/components/PageLayout";
import PageHeader from "$lib/components/PageHeader";
import { getPackIcon } from "$lib/components/ace/solid-pack-icons";
import { findUpcomingBlockTransitions } from "$lib/utils/dashboard-transitions";
import TodayCoverageBar from "./_components/TodayCoverageBar";
import ControlMetricsPanel from "./_components/ControlMetricsPanel";
import "./page.css";

const MAX_PREVIEW_BLOCKS = 6;

export default function DashboardPage() {
    const engineOnline = () => engineStore.isAlive;
    createEffect(
        () => engineStore.isAlive,
        (alive) => {
            // In Tauri this calls the native engine; in browser preview it reads fixtures.
            if (alive) void dashboardStore.refresh();
        },
    );
    onSettled(() => {
        document.title = `${m.control_title()} · ${m.app_name()}`;
    });

    const activeSnapshots = createMemo(() =>
        dashboardStore.networkBlockSnapshots.filter(
            (snapshot) => snapshot.block.enabled && snapshot.block.isActive,
        ),
    );
    const enabledSnapshots = createMemo(() =>
        dashboardStore.networkBlockSnapshots.filter(
            (snapshot) => snapshot.block.enabled,
        ),
    );
    const enabledScheduledCount = createMemo(
        () =>
            enabledSnapshots().filter(
                (snapshot) =>
                    snapshot.block.scheduleMode === "scheduled" &&
                    snapshot.scheduleEntries.length > 0,
            ).length,
    );
    const alwaysOnActiveCount = createMemo(
        () =>
            activeSnapshots().filter(
                (snapshot) => snapshot.block.scheduleMode === "always",
            ).length,
    );

    const blockAttempts7d = createMemo(
        () =>
            new Map(
                dashboardStore.blockedByBlock.map((item) => [
                    item.networkBlockId,
                    item.attemptsLast7Days,
                ]),
            ),
    );

    const orderedSnapshots = createMemo(() => {
        const rank = (snapshot: NetworkBlockSnapshot): number => {
            if (snapshot.block.enabled && snapshot.block.isActive) return 0;
            if (snapshot.block.enabled) return 1;
            return 2;
        };
        return [...dashboardStore.networkBlockSnapshots].sort((a, b) => {
            const diff = rank(a) - rank(b);
            if (diff !== 0) return diff;
            return a.block.name.localeCompare(b.block.name);
        });
    });
    const visibleSnapshots = createMemo(() =>
        orderedSnapshots().slice(0, MAX_PREVIEW_BLOCKS),
    );

    const upcomingTransitions = createMemo(() =>
        findUpcomingBlockTransitions(dashboardStore.networkBlockSnapshots),
    );

    const activeBlockLocksCount = createMemo(
        () =>
            dashboardStore.networkBlockSnapshots.filter(
                (snapshot) => snapshot.block.isLocked,
            ).length,
    );
    const totalActiveLocksCount = createMemo(
        () => activeBlockLocksCount() + (dashboardStore.isLocked ? 1 : 0),
    );

    const isUnconfigured = createMemo(
        () =>
            dashboardStore.totalBlocksCount === 0 &&
            !dashboardStore.engineEnabled,
    );

    const showResistanceMetric = createMemo(
        () =>
            dashboardStore.engineEnabled ||
            dashboardStore.resistanceInterventionsToday > 0,
    );

    const isProtecting = createMemo(
        () =>
            activeSnapshots().length > 0 ||
            (dashboardStore.engineEnabled &&
                dashboardStore.resistanceStatus === "operational"),
    );

    const protectionTitle = createMemo(() => {
        if (activeSnapshots().length > 0) return m.control_protection_active();
        if (
            dashboardStore.totalBlocksCount === 0 &&
            dashboardStore.engineEnabled
        ) {
            return m.control_protection_active();
        }
        if (dashboardStore.totalBlocksCount === 0) {
            return m.control_protection_empty();
        }
        if (enabledScheduledCount() > 0) {
            return m.control_protection_scheduled();
        }
        if (enabledSnapshots().length > 0) {
            return m.control_protection_needs_schedule();
        }
        return m.control_protection_off();
    });

    const protectionDescription = createMemo(() => {
        if (activeSnapshots().length > 0) {
            return countMessage(
                activeSnapshots().length,
                m.control_protection_active_detail_zero,
                m.control_protection_active_detail_one,
                () =>
                    m.control_protection_active_detail({
                        count: activeSnapshots().length,
                    }),
            );
        }
        if (dashboardStore.totalBlocksCount === 0) {
            return m.control_engine_ready();
        }
        if (enabledScheduledCount() > 0) {
            return m.control_protection_scheduled_detail();
        }
        if (enabledSnapshots().length > 0) {
            return m.control_protection_needs_schedule_detail();
        }
        return m.control_protection_off_detail();
    });

    const resistanceLabel = () => {
        if (!dashboardStore.engineEnabled) return m.status_off();
        if (dashboardStore.resistanceStatus === "operational") {
            return m.status_on_operational();
        }
        return m.status_on_degraded();
    };

    function formatShortDate(raw: string | null | undefined): string | null {
        if (!raw) return null;
        const parsed = new Date(raw);
        if (Number.isNaN(parsed.getTime())) return raw;
        return parsed.toLocaleString(getLocale(), {
            month: "short",
            day: "numeric",
            hour: "2-digit",
            minute: "2-digit",
        });
    }

    function transitionTime(value: Date): string {
        return value.toLocaleString(getLocale(), {
            weekday: "short",
            hour: "2-digit",
            minute: "2-digit",
        });
    }

    function resistanceLockText(): string | null {
        if (!dashboardStore.isLocked || !dashboardStore.lockEndRaw) return null;
        const formatted = formatShortDate(dashboardStore.lockEndRaw);
        return formatted ? m.until_date({ date: formatted }) : null;
    }

    function blockStatusKind(
        snapshot: NetworkBlockSnapshot,
    ): "enforcing" | "scheduled" | "paused" {
        if (snapshot.block.enabled && snapshot.block.isActive) {
            return "enforcing";
        }
        if (snapshot.block.enabled) return "scheduled";
        return "paused";
    }

    function blockStatusLabel(snapshot: NetworkBlockSnapshot): string {
        const kind = blockStatusKind(snapshot);
        if (kind === "enforcing") return m.control_status_enforcing();
        if (kind === "scheduled") return m.control_status_scheduled();
        return m.control_status_paused();
    }

    function blockLockLabel(snapshot: NetworkBlockSnapshot): string | null {
        if (snapshot.block.lockState.state === "inactive") return null;
        const lockEnd = formatShortDate(snapshot.lock?.lockEnd);
        if (snapshot.block.isLocked && lockEnd) {
            return m.until_date({ date: lockEnd });
        }
        return snapshot.block.isLocked
            ? m.control_lock_active_label()
            : m.control_lock_configured_label();
    }

    const earliestLockEnd = createMemo(() => {
        const dates: Date[] = [];
        for (const snapshot of dashboardStore.networkBlockSnapshots) {
            if (snapshot.block.isLocked && snapshot.lock?.lockEnd) {
                const d = new Date(snapshot.lock.lockEnd);
                if (!Number.isNaN(d.getTime())) dates.push(d);
            }
        }
        if (dashboardStore.isLocked && dashboardStore.lockEndRaw) {
            const d = new Date(dashboardStore.lockEndRaw);
            if (!Number.isNaN(d.getTime())) dates.push(d);
        }
        dates.sort((a, b) => a.getTime() - b.getTime());
        return dates[0] ?? null;
    });

    return (
        <PageLayout
            width="dashboard"
            header={
                <PageHeader
                    title={m.control_title()}
                    subtitle={m.control_subtitle()}
                />
            }
        >
            {!engineOnline() ? (
                <div class="offline-board" role="status">
                    <WifiOff size={20} aria-hidden="true" />
                    <div>
                        <strong>{m.status_engine_offline()}</strong>
                        <p>{m.status_engine_offline_description()}</p>
                        <a
                            class="offline-guide-link"
                            href={"/getting-started"}
                        >
                            {m.getting_started()}
                            <ArrowUpRight size={14} aria-hidden="true" />
                        </a>
                    </div>
                </div>
            ) : dashboardStore.loadError ? (
                <div class="offline-board" role="alert">
                    <WifiOff size={20} aria-hidden="true" />
                    <div>
                        <strong>{m.dashboard_load_failed_title()}</strong>
                        <p>{m.dashboard_load_failed_description()}</p>
                        <button
                            type="button"
                            onClick={() => dashboardStore.refresh()}
                        >
                            {m.retry()}
                        </button>
                    </div>
                </div>
            ) : (
                <div class="control-dashboard">
                    <section
                        class={
                            isProtecting()
                                ? "status-band active"
                                : "status-band quiet"
                        }
                        aria-labelledby="protection-title"
                    >
                        <span class="status-icon" aria-hidden="true">
                            {isProtecting() ? (
                                <ShieldCheck size={22} strokeWidth={1.8} />
                            ) : (
                                <Shield size={22} strokeWidth={1.8} />
                            )}
                        </span>
                        <div class="status-copy">
                            <h2 id="protection-title">{protectionTitle()}</h2>
                            <p>{protectionDescription()}</p>
                        </div>

                        <Show
                            when={!isUnconfigured()}
                            fallback={
                                <div class="status-actions">
                                    <span class="engine-ready-pill">
                                        <span
                                            class="ready-dot"
                                            aria-hidden="true"
                                        />
                                        {m.control_engine_ready()}
                                    </span>
                                </div>
                            }
                        >
                            <div class="status-metrics">
                                <div class="inline-metric">
                                    <strong>
                                        {activeSnapshots().length}
                                        <span>
                                            {" "}
                                            / {dashboardStore.totalBlocksCount}
                                        </span>
                                    </strong>
                                    <small>{m.control_status_enforcing()}</small>
                                </div>
                                <div class="inline-metric">
                                    <strong>{totalActiveLocksCount()}</strong>
                                    <small>{m.control_metric_locks()}</small>
                                </div>
                                <div class="inline-metric">
                                    <strong>
                                        {dashboardStore.blockedAttempts.toLocaleString(
                                            getLocale(),
                                        )}
                                    </strong>
                                    <small>
                                        {m.control_metric_blocked_today()}
                                    </small>
                                </div>
                                <Show when={showResistanceMetric()}>
                                    <div class="inline-metric">
                                        <strong>
                                            {dashboardStore.resistanceInterventionsToday.toLocaleString(
                                                getLocale(),
                                            )}
                                        </strong>
                                        <small>
                                            {m.control_metric_resistance_today()}
                                        </small>
                                    </div>
                                </Show>
                            </div>
                        </Show>
                    </section>

                    <Show when={dashboardStore.totalBlocksCount > 0}>
                        <TodayCoverageBar
                            snapshots={dashboardStore.networkBlockSnapshots}
                        />
                    </Show>

                    <div class="dashboard-grid">
                        <div class="primary-column">
                            <section
                                class="surface-panel active-panel"
                                aria-labelledby="policies-panel-title"
                            >
                                <header class="panel-heading">
                                    <div class="panel-title-group">
                                        <h2 id="policies-panel-title">
                                            {m.control_policies_title()}
                                        </h2>
                                        <Show
                                            when={
                                                dashboardStore.totalBlocksCount >
                                                0
                                            }
                                        >
                                            <span class="panel-count">
                                                {dashboardStore.totalBlocksCount}
                                            </span>
                                        </Show>
                                    </div>
                                    <Show
                                        when={
                                            dashboardStore.totalBlocksCount > 0
                                        }
                                    >
                                        <div class="panel-heading-actions">
                                            <a
                                                class="header-action-btn"
                                                href={"/network-blocks/editor"}
                                            >
                                                <Plus
                                                    size={14}
                                                    aria-hidden="true"
                                                />
                                                {m.control_new_block()}
                                            </a>
                                            <a
                                                class="panel-link"
                                                href={"/network-blocks"}
                                            >
                                                {m.control_view_all_blocks()}
                                                <ArrowUpRight
                                                    size={14}
                                                    aria-hidden="true"
                                                />
                                            </a>
                                        </div>
                                    </Show>
                                </header>

                                {dashboardStore.totalBlocksCount > 0 ? (
                                    <div class="enforcement-list">
                                        <For each={visibleSnapshots()}>
                                            {(snapshot) => {
                                                const kind = () =>
                                                    blockStatusKind(snapshot);
                                                const lockLabel = () =>
                                                    blockLockLabel(snapshot);
                                                const icon = () =>
                                                    snapshot.block.icon
                                                        ? getPackIcon(
                                                              snapshot.block
                                                                  .icon,
                                                          )
                                                        : Globe;
                                                const attempts7d = () =>
                                                    blockAttempts7d().get(
                                                        snapshot.block.id,
                                                    ) ?? 0;
                                                return (
                                                    <a
                                                        class={`enforcement-row state-${kind()}`}
                                                        href={
                                                            "/network-blocks?block=" +
                                                            encodeURIComponent(
                                                                snapshot.block
                                                                    .id,
                                                            )
                                                        }
                                                    >
                                                        <span
                                                            class="policy-rail"
                                                            aria-hidden="true"
                                                        />
                                                        <span
                                                            class="policy-icon"
                                                            aria-hidden="true"
                                                        >
                                                            <Dynamic
                                                                component={icon()}
                                                                size={16}
                                                                strokeWidth={1.8}
                                                            />
                                                        </span>
                                                        <span class="policy-copy">
                                                            <span class="policy-title-line">
                                                                <strong>
                                                                    {
                                                                        snapshot
                                                                            .block
                                                                            .name
                                                                    }
                                                                </strong>
                                                                <span
                                                                    class={`policy-state-tag state-${kind()}`}
                                                                >
                                                                    {blockStatusLabel(
                                                                        snapshot,
                                                                    )}
                                                                </span>
                                                            </span>
                                                            <span class="policy-facts">
                                                                {snapshot.sitePackConnectionCount >
                                                                0 ? (
                                                                    <span>
                                                                        {snapshot.sitePackConnectionCount ===
                                                                        1
                                                                            ? m.dashboard_policy_collection_count_one()
                                                                            : m.dashboard_policy_collection_count_other(
                                                                                  {
                                                                                      count: snapshot.sitePackConnectionCount,
                                                                                  },
                                                                              )}
                                                                    </span>
                                                                ) : null}
                                                                {snapshot.userRulesCount >
                                                                0 ? (
                                                                    <span>
                                                                        {snapshot.userRulesCount ===
                                                                        1
                                                                            ? m.dashboard_policy_website_count_one()
                                                                            : m.dashboard_policy_website_count_other(
                                                                                  {
                                                                                      count: snapshot.userRulesCount,
                                                                                  },
                                                                              )}
                                                                    </span>
                                                                ) : null}
                                                                {snapshot.block
                                                                    .safeSearch ? (
                                                                    <span>
                                                                        {m.control_safe_search_badge()}
                                                                    </span>
                                                                ) : null}
                                                                {snapshot.block
                                                                    .scheduleMode ===
                                                                "always" ? (
                                                                    <span>
                                                                        {m.control_status_always_on()}
                                                                    </span>
                                                                ) : null}
                                                                {snapshot.sitePackConnectionCount ===
                                                                    0 &&
                                                                snapshot.userRulesCount ===
                                                                    0 &&
                                                                !snapshot.block
                                                                    .safeSearch ? (
                                                                    <span>
                                                                        {m.control_block_no_rules()}
                                                                    </span>
                                                                ) : null}
                                                            </span>
                                                        </span>
                                                        <span class="policy-end-meta">
                                                            <Show
                                                                when={
                                                                    attempts7d() >
                                                                    0
                                                                }
                                                            >
                                                                <span class="policy-attempts-chip">
                                                                    {m.control_metrics_last_7_short(
                                                                        {
                                                                            count: attempts7d(),
                                                                        },
                                                                    )}
                                                                </span>
                                                            </Show>
                                                            {lockLabel() ? (
                                                                <span
                                                                    class={
                                                                        snapshot
                                                                            .block
                                                                            .isLocked
                                                                            ? "sealed-note locked"
                                                                            : "sealed-note"
                                                                    }
                                                                    title={m.control_lock_explanation_short()}
                                                                >
                                                                    <LockKeyhole
                                                                        size={13}
                                                                        aria-hidden="true"
                                                                    />
                                                                    {lockLabel()}
                                                                </span>
                                                            ) : null}
                                                        </span>
                                                        <ArrowUpRight
                                                            class="row-arrow"
                                                            size={15}
                                                            aria-hidden="true"
                                                        />
                                                    </a>
                                                );
                                            }}
                                        </For>
                                        {orderedSnapshots().length >
                                        visibleSnapshots().length ? (
                                            <a
                                                class="preview-footer"
                                                href={"/network-blocks"}
                                            >
                                                {m.control_view_all_blocks()}
                                                <ArrowRight
                                                    size={15}
                                                    aria-hidden="true"
                                                />
                                            </a>
                                        ) : null}
                                    </div>
                                ) : (
                                    <div class="setup-card">
                                        <div class="setup-card-body">
                                            <h3>
                                                {m.control_setup_card_title()}
                                            </h3>
                                            <p>
                                                {m.control_setup_card_desc()}
                                            </p>
                                            <ul
                                                class="setup-capabilities"
                                                aria-label={m.control_policies_title()}
                                            >
                                                <li>
                                                    {m.control_setup_pill_categories()}
                                                </li>
                                                <li>
                                                    {m.control_setup_pill_websites()}
                                                </li>
                                                <li>
                                                    {m.control_setup_pill_locks()}
                                                </li>
                                            </ul>
                                        </div>
                                        <div class="setup-card-actions">
                                            <a
                                                class="primary-cta"
                                                href={"/network-blocks/editor"}
                                            >
                                                {m.create_block()}
                                                <ArrowRight
                                                    size={15}
                                                    aria-hidden="true"
                                                />
                                            </a>
                                        </div>
                                    </div>
                                )}
                            </section>

                            <ControlMetricsPanel
                                blockedDaily={
                                    dashboardStore.blockedAttemptsDaily
                                }
                                resistanceDaily={
                                    dashboardStore.resistanceInterventionsDaily
                                }
                                blockedByBlock={dashboardStore.blockedByBlock}
                                blockedByHour={dashboardStore.blockedByHour}
                                snapshots={
                                    dashboardStore.networkBlockSnapshots
                                }
                            />
                        </div>

                        <div class="side-column">
                            <a
                                class={
                                    dashboardStore.engineEnabled &&
                                    dashboardStore.resistanceStatus ===
                                        "operational"
                                        ? "resistance-strip active"
                                        : "resistance-strip"
                                }
                                href={"/resistance-mode"}
                            >
                                <div class="resistance-header">
                                    <span class="resistance-title-group">
                                        <span
                                            class="resistance-icon"
                                            aria-hidden="true"
                                        >
                                            <SlidersHorizontal
                                                size={16}
                                                strokeWidth={1.8}
                                            />
                                        </span>
                                        <strong>{m.resistance_state()}</strong>
                                    </span>
                                    <span
                                        class={
                                            dashboardStore.engineEnabled &&
                                            dashboardStore.resistanceStatus ===
                                                "operational"
                                                ? "resistance-badge on"
                                                : "resistance-badge"
                                        }
                                    >
                                        {resistanceLabel()}
                                    </span>
                                </div>

                                {dashboardStore.engineEnabled ? (
                                    <div class="resistance-meta">
                                        {dashboardStore.scriptsTotal > 0 ? (
                                            <span class="resistance-counter">
                                                {m.control_resistance_interventions(
                                                    {
                                                        enabled:
                                                            dashboardStore.scriptsEnabled,
                                                        total: dashboardStore.scriptsTotal,
                                                    },
                                                )}
                                            </span>
                                        ) : null}
                                        <Show
                                            when={
                                                dashboardStore.resistanceInterventionsToday >
                                                0
                                            }
                                        >
                                            <span class="resistance-interventions-pill">
                                                {m.control_metrics_resistance_today_pill(
                                                    {
                                                        count: dashboardStore.resistanceInterventionsToday,
                                                    },
                                                )}
                                            </span>
                                        </Show>
                                        {resistanceLockText() ? (
                                            <span class="resistance-lock">
                                                <LockKeyhole
                                                    size={13}
                                                    aria-hidden="true"
                                                />
                                                {resistanceLockText()}
                                            </span>
                                        ) : null}
                                    </div>
                                ) : (
                                    <p class="resistance-desc">
                                        {m.control_resistance_desc_off()}
                                    </p>
                                )}

                                <div class="resistance-footer">
                                    <span>
                                        {m.control_resistance_configure()}
                                    </span>
                                    <ArrowUpRight
                                        size={15}
                                        aria-hidden="true"
                                    />
                                </div>
                            </a>

                            {upcomingTransitions().length > 0 ? (
                                <section
                                    class="surface-panel upcoming-panel"
                                    aria-labelledby="upcoming-title"
                                >
                                    <header class="panel-heading compact">
                                        <h2 id="upcoming-title">
                                            {m.control_upcoming_title()}
                                        </h2>
                                        <Clock3 size={16} aria-hidden="true" />
                                    </header>
                                    <ol class="upcoming-list">
                                        <For
                                            each={upcomingTransitions().slice(
                                                0,
                                                4,
                                            )}
                                        >
                                            {(transition, index) => (
                                                <li
                                                    class={
                                                        index() === 0
                                                            ? "next"
                                                            : ""
                                                    }
                                                >
                                                    <span
                                                        class="timeline-rail"
                                                        aria-hidden="true"
                                                    />
                                                    <time
                                                        datetime={transition.at.toISOString()}
                                                    >
                                                        {transitionTime(
                                                            transition.at,
                                                        )}
                                                    </time>
                                                    <span class="upcoming-copy">
                                                        <strong>
                                                            {
                                                                transition.block
                                                                    .block.name
                                                            }
                                                        </strong>
                                                        <small>
                                                            {transition.kind ===
                                                            "start"
                                                                ? m.control_schedule_starts()
                                                                : m.control_schedule_ends()}
                                                        </small>
                                                    </span>
                                                </li>
                                            )}
                                        </For>
                                    </ol>
                                </section>
                            ) : (
                                <section
                                    class="surface-panel commitments-panel"
                                    aria-labelledby="commitments-title"
                                >
                                    <header class="panel-heading compact">
                                        <h2 id="commitments-title">
                                            {m.control_commitments_title()}
                                        </h2>
                                        <LockKeyhole
                                            size={16}
                                            aria-hidden="true"
                                        />
                                    </header>
                                    <div class="commitments-body">
                                        {alwaysOnActiveCount() > 0 ? (
                                            <div class="coverage-pill">
                                                <span
                                                    class="coverage-dot"
                                                    aria-hidden="true"
                                                />
                                                {m.control_commitments_coverage_24_7()}
                                            </div>
                                        ) : null}
                                        {totalActiveLocksCount() > 0 ? (
                                            <div class="commitments-summary">
                                                <strong>
                                                    {totalActiveLocksCount() ===
                                                    1
                                                        ? m.control_commitments_active_one()
                                                        : m.control_commitments_active_other(
                                                              {
                                                                  count: totalActiveLocksCount(),
                                                              },
                                                          )}
                                                </strong>
                                                {earliestLockEnd() ? (
                                                    <p class="commitments-date">
                                                        {m.until_date({
                                                            date:
                                                                formatShortDate(
                                                                    earliestLockEnd()!.toISOString(),
                                                                ) ?? "",
                                                        })}
                                                    </p>
                                                ) : null}
                                            </div>
                                        ) : (
                                            <div class="commitments-summary muted">
                                                <strong>
                                                    {m.control_commitments_none_title()}
                                                </strong>
                                                <p>
                                                    {m.control_commitments_none_desc()}
                                                </p>
                                            </div>
                                        )}
                                    </div>
                                </section>
                            )}

                            <nav
                                class="quick-links"
                                aria-label={m.control_title()}
                            >
                                <a class="quick-link" href={"/site-packs"}>
                                    <FolderTree size={15} aria-hidden="true" />
                                    <span>{m.control_quick_categories()}</span>
                                    <ArrowUpRight
                                        size={14}
                                        aria-hidden="true"
                                    />
                                </a>
                                <a class="quick-link" href={"/getting-started"}>
                                    <BookOpen size={15} aria-hidden="true" />
                                    <span>{m.control_quick_guide()}</span>
                                    <ArrowUpRight
                                        size={14}
                                        aria-hidden="true"
                                    />
                                </a>
                            </nav>
                        </div>
                    </div>
                </div>
            )}
        </PageLayout>
    );
}
