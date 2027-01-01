import { groupSitePackCategories } from "$lib/utils/site-pack-presentation";
import { createMemo, createSignal, Show, onSettled } from "solid-js";
import * as Alert from "$lib/components/ui/alert/solid";
import { Button } from "$lib/components/ui/button/solid";
import { Skeleton } from "$lib/components/ui/skeleton/solid";
import { Spinner } from "$lib/components/ui/spinner/solid";
import * as m from "$lib/paraglide/messages.js";
import { toast } from "solid-sonner";
import {
    getDashboardSnapshot,
    getAllSitePacks,
    getScheduleEntries,
    getNetBlockToSitePackConnections,
    getUserRules,
    type NetworkBlockSchema,
    type ScheduleMode,
    type SitePackSchema,
} from "$engine-client";
import { UserDefinedRulesDelta } from "$lib/deltas/user-defined-rules-delta";
import { ScheduleChanges } from "$lib/deltas/schedule-delta";
import { SitePacksConnectionDelta } from "$lib/deltas/site-packs-connection-delta";
import { saveNetworkBlock } from "./_save-network-block";
import { isAceCategory } from "$lib/utils/category-presentation";
import SectionGeneral from "./_components/SectionGeneral";
import SectionSafeSearch from "./_components/SectionSafeSearch";
import SectionRules from "./_components/SectionRules";
import SectionSites from "./_components/SectionSites";
import SectionSchedule from "./_components/SectionSchedule";
import {
    CircleAlert,
    ArrowLeft,
    LockKeyhole,
    ShieldCheck,
} from "@lucide/solid";
import "./block-editor.css";

export interface BlockEditorProps {
    block: NetworkBlockSchema | null;
    onSave: (block: NetworkBlockSchema) => void;
    onClose?: () => void;
    initialSection?: "content" | "schedule";
}

export default function BlockEditor(props: BlockEditorProps) {
    const [canonicalBlock, setCanonicalBlock] =
        createSignal<NetworkBlockSchema | null>(() => props.block);
    const [name, setName] = createSignal(() => props.block?.name ?? "");
    const [blockIcon, setBlockIcon] = createSignal<string | null>(
        () => props.block?.icon ?? null,
    );
    const [isSafeSearch, setIsSafeSearch] = createSignal(
        () => props.block?.safeSearch ?? false,
    );
    const [scheduleMode, setScheduleMode] = createSignal<ScheduleMode>(
        () => props.block?.scheduleMode ?? "always",
    );
    const [contentTab, setContentTab] = createSignal<"categories" | "websites">(
        "categories",
    );
    const [isSubmitting, setIsSubmitting] = createSignal(false);
    const [isLoadingData, setIsLoadingData] = createSignal(
        () => props.block !== null,
    );
    const [rulesDelta, setRulesDelta] = createSignal(
        new UserDefinedRulesDelta(),
    );
    const [scheduleDelta, setScheduleDelta] = createSignal(
        new ScheduleChanges(),
    );
    const [sitePacksDelta, setSitePacksDelta] = createSignal(
        new SitePacksConnectionDelta(),
    );
    const [availableLists, setAvailableLists] = createSignal<SitePackSchema[]>(
        [],
    );
    const [scheduleEditorOpen, setScheduleEditorOpen] = createSignal(false);
    const [dataLoadFailed, setDataLoadFailed] = createSignal(false);
    const [saveConfirmationWarning, setSaveConfirmationWarning] =
        createSignal(false);
    const [hasMoreBelow, setHasMoreBelow] = createSignal(false);
    let scrollAreaEl: HTMLDivElement | undefined;
    let contentColEl: HTMLDivElement | undefined;

    function leaveEditor() {
        if (!isSubmitting() && !scheduleEditorOpen()) props.onClose?.();
    }

    const chosenPacks = createMemo(() =>
        availableLists().filter((pack) =>
            sitePacksDelta().currentConnectedListIds.includes(pack.id),
        ),
    );
    const categoryCount = createMemo(
        () => groupSitePackCategories(chosenPacks()).length,
    );
    const customListCount = createMemo(
        () => chosenPacks().filter((pack) => !isAceCategory(pack)).length,
    );
    const totalListsSelected = createMemo(
        () => categoryCount() + customListCount(),
    );
    const websiteCount = createMemo(
        () =>
            rulesDelta().currentRules.filter(
                (rule) => rule.ruleType === "domain",
            ).length,
    );
    const regexCount = createMemo(
        () =>
            rulesDelta().currentRules.filter(
                (rule) => rule.ruleType === "regex",
            ).length,
    );
    const totalRulesSelected = createMemo(() => websiteCount() + regexCount());

    const isScheduleViolation = createMemo(() => {
        const block = canonicalBlock();
        return (
            !!block?.isLocked &&
            ((block?.scheduleMode === "always" &&
                scheduleMode() === "scheduled") ||
                (scheduleMode() === "scheduled" &&
                    !scheduleDelta().isValidForLockedBlock()))
        );
    });
    const needsSchedule = createMemo(
        () =>
            scheduleMode() === "scheduled" &&
            scheduleDelta().currentScheduleEntries.length === 0,
    );
    const targetCount = createMemo(
        () =>
            rulesDelta().currentRules.length +
            sitePacksDelta().currentConnectedListIds.length +
            (isSafeSearch() ? 1 : 0),
    );
    const needsTargets = createMemo(
        () => !canonicalBlock() && targetCount() === 0,
    );
    const safeSearchOnly = createMemo(
        () =>
            isSafeSearch() &&
            rulesDelta().currentRules.length === 0 &&
            sitePacksDelta().currentConnectedListIds.length === 0,
    );

    const invalidForSave = createMemo(
        () =>
            !name().trim() ||
            needsSchedule() ||
            needsTargets() ||
            isScheduleViolation(),
    );

    const validationMessage = createMemo(() =>
        !name().trim()
            ? m.enter_block_name_warning()
            : needsTargets()
              ? m.block_need_targets()
              : needsSchedule()
                ? m.block_need_schedule()
                : m.schedule_not_more_restrictive_warning(),
    );

    const summaryParts = createMemo(() => {
        const parts: string[] = [];
        if (categoryCount() > 0) {
            parts.push(m.block_wizard_category_count({ count: categoryCount() }));
        }
        if (customListCount() > 0) {
            parts.push(m.block_wizard_custom_count({ count: customListCount() }));
        }
        if (websiteCount() > 0) {
            parts.push(m.block_wizard_websites_count({ count: websiteCount() }));
        }
        if (regexCount() > 0) {
            parts.push(m.block_wizard_regex_count({ count: regexCount() }));
        }
        if (isSafeSearch()) {
            parts.push(m.force_safe_search());
        }
        parts.push(
            scheduleMode() === "always"
                ? m.block_mode_always()
                : m.block_wizard_period_count({
                      count: scheduleDelta().currentScheduleEntries.length,
                  }),
        );
        return parts;
    });

    async function loadData(blockId: string): Promise<boolean> {
        const [rulesRes, scheduleRes, connectionsRes, listsRes] =
            await Promise.all([
                getUserRules({ path: { network_block_id: blockId } }),
                getScheduleEntries({ path: { network_block_id: blockId } }),
                getNetBlockToSitePackConnections({
                    path: { network_block_id: blockId },
                }),
                getAllSitePacks(),
            ]);
        const failed = [
            rulesRes.error && "rules",
            scheduleRes.error && "schedule",
            connectionsRes.error && "connections",
            listsRes.error && "site packs",
        ].filter(Boolean);
        if (rulesRes.error)
            console.error("Failed to load rules:", rulesRes.error);
        const rules = rulesRes.data?.userDefinedRules ?? [];
        setRulesDelta(new UserDefinedRulesDelta(structuredClone(rules)));
        if (scheduleRes.error)
            console.error("Failed to load schedule:", scheduleRes.error);
        const entries = scheduleRes.data?.scheduleEntries ?? [];
        setScheduleDelta(
            new ScheduleChanges(
                structuredClone(entries),
                canonicalBlock()?.isLocked ?? false,
            ),
        );
        if (connectionsRes.error)
            console.error("Failed to load connections:", connectionsRes.error);
        const ids = (connectionsRes.data?.connections ?? []).map(
            (item) => item.sitePackId,
        );
        setSitePacksDelta(new SitePacksConnectionDelta([...ids]));
        if (listsRes.error)
            console.error("Failed to load site packs:", listsRes.error);
        setAvailableLists(listsRes.data?.sitePacks ?? []);
        if (ids.length === 0 && rules.length > 0) {
            setContentTab("websites");
        }
        return failed.length === 0;
    }

    onSettled(() => {
        document.title = `${canonicalBlock() ? m.edit_block() : m.create_block()} · ${m.app_name()}`;
        const updateScrollAffordance = () => {
            if (!scrollAreaEl) {
                setHasMoreBelow(false);
                return;
            }
            const remaining =
                scrollAreaEl.scrollHeight -
                scrollAreaEl.scrollTop -
                scrollAreaEl.clientHeight;
            setHasMoreBelow(remaining > 4);
        };
        scrollAreaEl?.addEventListener("scroll", updateScrollAffordance, {
            passive: true,
        });
        const resizeObserver =
            typeof ResizeObserver === "function"
                ? new ResizeObserver(() => {
                      updateScrollAffordance();
                  })
                : null;
        if (scrollAreaEl) resizeObserver?.observe(scrollAreaEl);
        if (contentColEl) resizeObserver?.observe(contentColEl);
        const mutationObserver =
            typeof MutationObserver === "function" && contentColEl
                ? new MutationObserver(() => {
                      updateScrollAffordance();
                  })
                : null;
        if (contentColEl) {
            mutationObserver?.observe(contentColEl, {
                childList: true,
                subtree: true,
                attributes: true,
                attributeFilter: ["open"],
            });
        }
        const rafId = requestAnimationFrame(updateScrollAffordance);

        void (async () => {
            try {
                if (canonicalBlock()) {
                    const loaded = await loadData(canonicalBlock()!.id);
                    if (!loaded) {
                        setDataLoadFailed(true);
                        toast.error(m.failed_to_load_block());
                    }
                } else {
                    const response = await getAllSitePacks();
                    // New-block mode can start with an empty catalog when the
                    // native engine is unavailable. Existing block edits stay
                    // fail-closed; create attempts still require a real RPC.
                    if (!response.error)
                        setAvailableLists(response.data?.sitePacks ?? []);
                }
            } catch (error) {
                console.error(
                    "Failed to initialize network block editor:",
                    error,
                );
                setDataLoadFailed(true);
                toast.error(m.failed_to_load_block());
            } finally {
                setIsLoadingData(false);
                queueMicrotask(() => {
                    if (props.initialSection === "schedule") {
                        document
                            .getElementById("block-when")
                            ?.scrollIntoView({ block: "start" });
                    }
                    updateScrollAffordance();
                });
            }
        })();

        return () => {
            cancelAnimationFrame(rafId);
            scrollAreaEl?.removeEventListener("scroll", updateScrollAffordance);
            resizeObserver?.disconnect();
            mutationObserver?.disconnect();
        };
    });

    async function handleSave() {
        if (
            !name().trim() ||
            scheduleEditorOpen() ||
            dataLoadFailed() ||
            isSubmitting() ||
            needsSchedule() ||
            needsTargets() ||
            isScheduleViolation()
        )
            return;
        setIsSubmitting(true);
        try {
            const outcome = await saveNetworkBlock({
                block: canonicalBlock()
                    ? structuredClone(canonicalBlock()!)
                    : null,
                name: name(),
                icon: blockIcon(),
                safeSearch: isSafeSearch(),
                scheduleMode: scheduleMode(),
                rules: rulesDelta(),
                schedule: scheduleDelta(),
                packs: sitePacksDelta(),
            });
            if (outcome.kind === "failed") {
                console.error("Failed to save network block:", outcome.error);
                if (!outcome.uncertain) {
                    toast.error(m.block_save_rejected());
                    return;
                }
                // Reconciliation is mandatory when the server might have committed.
                setSaveConfirmationWarning(true);
                setIsLoadingData(true);
                const snapshot = await getDashboardSnapshot();
                const previousBlock = canonicalBlock();
                const canonical =
                    previousBlock &&
                    snapshot.data?.blocks.find(
                        (item) => item.block.id === previousBlock.id,
                    );
                if (snapshot.error || !canonical) {
                    setDataLoadFailed(true);
                } else {
                    setCanonicalBlock(canonical.block);
                    setName(canonical.block.name);
                    setBlockIcon(canonical.block.icon ?? null);
                    setIsSafeSearch(canonical.block.safeSearch);
                    setScheduleMode(canonical.block.scheduleMode);
                    setDataLoadFailed(!(await loadData(canonical.block.id)));
                }
                toast.error(m.block_save_unconfirmed());
                return;
            }
            props.onSave(outcome.block);
        } catch (error) {
            console.error("Failed to save network block:", error);
            setDataLoadFailed(true);
            setSaveConfirmationWarning(true);
            toast.error(m.block_save_unconfirmed());
        } finally {
            setIsLoadingData(false);
            setIsSubmitting(false);
        }
    }

    return (
        <main
            class="block-editor-page"
            aria-label={canonicalBlock() ? m.edit_block() : m.create_block()}
        >
            <div
                ref={(el) => {
                    scrollAreaEl = el;
                }}
                class="editor-scroll-area"
            >
                <div
                    ref={(el) => {
                        contentColEl = el;
                    }}
                    class="editor-content-column"
                >
                    <header class="editor-page-header">
                <button
                    type="button"
                    class="back-link"
                    onClick={leaveEditor}
                    disabled={isSubmitting() || scheduleEditorOpen()}
                >
                    <ArrowLeft size={16} aria-hidden="true" />
                    <span>{m.network_blocks()}</span>
                </button>
                <div class="editor-title-row">
                    <h1>
                        {canonicalBlock()
                            ? m.edit_block()
                            : m.create_block()}
                    </h1>
                    <Show when={canonicalBlock()?.isLocked}>
                        <span class="locked-state">
                            <LockKeyhole size={14} aria-hidden="true" />
                            <span>{m.lock_review_title()}</span>
                        </span>
                    </Show>
                </div>
            </header>

            <div class="editor-page-body">
                <Show when={saveConfirmationWarning()}>
                    <Alert.Root variant="destructive" class="mb-4">
                        <CircleAlert aria-hidden="true" />
                        <Alert.Title>
                            {m.block_save_unconfirmed_title()}
                        </Alert.Title>
                        <Alert.Description>
                            {m.block_save_unconfirmed()}
                        </Alert.Description>
                    </Alert.Root>
                </Show>

                <Show
                    when={!isLoadingData()}
                    fallback={
                        <div
                            class="flex flex-col gap-4"
                            role="status"
                            aria-label={m.loading_block_configuration()}
                        >
                            <Skeleton class="h-24 w-full rounded-[6px]" />
                            <Skeleton class="h-64 w-full rounded-[6px]" />
                            <Skeleton class="h-32 w-full rounded-[6px]" />
                        </div>
                    }
                >
                    <Show
                        when={!dataLoadFailed()}
                        fallback={
                            <Alert.Root variant="destructive">
                                <CircleAlert aria-hidden="true" />
                                <Alert.Title>
                                    {m.failed_to_load_block_title()}
                                </Alert.Title>
                                <Alert.Description>
                                    {m.failed_to_load_block()}
                                </Alert.Description>
                            </Alert.Root>
                        }
                    >
                        <div class="editor-sections">
                            {/* 1. Identity: Icon + Name always immediately accessible */}
                            <section class="editor-card">
                                <SectionGeneral
                                    name={name()}
                                    onNameChange={setName}
                                    icon={blockIcon()}
                                    onIconChange={setBlockIcon}
                                    disabled={isSubmitting()}
                                    isLocked={
                                        canonicalBlock()?.isLocked ?? false
                                    }
                                />
                            </section>

                            {/* 2. Content: Categories & Websites tabs + compact Safe Search */}
                            <section
                                class="editor-card"
                                aria-labelledby="editor-content-heading"
                            >
                                <div class="editor-card-header">
                                    <div>
                                        <h2 id="editor-content-heading">
                                            {m.block_wizard_content_heading()}
                                        </h2>
                                    </div>
                                    <div
                                        class="editor-segment"
                                        role="tablist"
                                        aria-label={m.block_wizard_content()}
                                    >
                                        <button
                                            type="button"
                                            role="tab"
                                            id="tab-categories"
                                            aria-selected={
                                                contentTab() === "categories"
                                                    ? "true"
                                                    : "false"
                                            }
                                            aria-controls="panel-categories"
                                            class={{
                                                active:
                                                    contentTab() ===
                                                    "categories",
                                            }}
                                            onClick={() =>
                                                setContentTab("categories")
                                            }
                                        >
                                            <span>{m.site_packs()}</span>
                                            <Show
                                                when={totalListsSelected() > 0}
                                            >
                                                <span class="segment-count">
                                                    {totalListsSelected()}
                                                </span>
                                            </Show>
                                        </button>
                                        <button
                                            type="button"
                                            role="tab"
                                            id="tab-websites"
                                            aria-selected={
                                                contentTab() === "websites"
                                                    ? "true"
                                                    : "false"
                                            }
                                            aria-controls="panel-websites"
                                            class={{
                                                active:
                                                    contentTab() === "websites",
                                            }}
                                            onClick={() =>
                                                setContentTab("websites")
                                            }
                                        >
                                            <span>{m.custom_rules()}</span>
                                            <Show
                                                when={totalRulesSelected() > 0}
                                            >
                                                <span class="segment-count">
                                                    {totalRulesSelected()}
                                                </span>
                                            </Show>
                                        </button>
                                    </div>
                                </div>

                                <div class="editor-card-body">
                                    <Show when={contentTab() === "categories"}>
                                        <div
                                            role="tabpanel"
                                            id="panel-categories"
                                            aria-labelledby="tab-categories"
                                        >
                                            <SectionSites
                                                delta={sitePacksDelta()}
                                                availableLists={availableLists()}
                                                onAvailableListsChange={
                                                    setAvailableLists
                                                }
                                                isLocked={
                                                    canonicalBlock()
                                                        ?.isLocked ?? false
                                                }
                                            />
                                        </div>
                                    </Show>

                                    <Show when={contentTab() === "websites"}>
                                        <div
                                            role="tabpanel"
                                            id="panel-websites"
                                            aria-labelledby="tab-websites"
                                        >
                                            <SectionRules
                                                delta={rulesDelta()}
                                                disabled={isSubmitting()}
                                                isLocked={
                                                    canonicalBlock()
                                                        ?.isLocked ?? false
                                                }
                                            />
                                        </div>
                                    </Show>

                                    <div class="editor-safe-search-slot">
                                        <SectionSafeSearch
                                            isSafeSearch={isSafeSearch()}
                                            onSafeSearchChange={setIsSafeSearch}
                                            disabled={isSubmitting()}
                                            isLocked={
                                                canonicalBlock()?.isLocked ??
                                                false
                                            }
                                        />
                                        <Show when={safeSearchOnly()}>
                                            <p
                                                class="mt-2 text-xs leading-relaxed text-muted-foreground"
                                                data-testid="safe-search-only-hint"
                                            >
                                                {m.block_safe_search_only_hint()}
                                            </p>
                                        </Show>
                                    </div>
                                </div>
                            </section>

                            {/* 3. Schedule: compact segmented switch + optional schedule builder */}
                            <section
                                class="editor-card"
                                id="block-when"
                                aria-labelledby="editor-schedule-heading"
                            >
                                <div class="editor-card-header">
                                    <div>
                                        <h2 id="editor-schedule-heading">
                                            {m.block_when_heading()}
                                        </h2>
                                        <p class="editor-card-subtitle">
                                            {scheduleMode() === "always"
                                                ? m.block_mode_always_detail()
                                                : m.block_mode_scheduled_detail()}
                                        </p>
                                    </div>
                                    <div
                                        class="editor-segment"
                                        role="group"
                                        aria-label={m.block_when_heading()}
                                    >
                                        <button
                                            type="button"
                                            class={{
                                                active:
                                                    scheduleMode() === "always",
                                            }}
                                            aria-pressed={
                                                scheduleMode() === "always"
                                                    ? "true"
                                                    : "false"
                                            }
                                            disabled={
                                                scheduleEditorOpen() ||
                                                isSubmitting()
                                            }
                                            onClick={() =>
                                                setScheduleMode("always")
                                            }
                                        >
                                            {m.block_mode_always()}
                                        </button>
                                        <button
                                            type="button"
                                            class={{
                                                active:
                                                    scheduleMode() ===
                                                    "scheduled",
                                            }}
                                            aria-pressed={
                                                scheduleMode() === "scheduled"
                                                    ? "true"
                                                    : "false"
                                            }
                                            disabled={
                                                scheduleEditorOpen() ||
                                                isSubmitting() ||
                                                (!!canonicalBlock()?.isLocked &&
                                                    canonicalBlock()
                                                        ?.scheduleMode ===
                                                        "always")
                                            }
                                            onClick={() =>
                                                setScheduleMode("scheduled")
                                            }
                                        >
                                            {m.block_mode_scheduled()}
                                        </button>
                                    </div>
                                </div>

                                <Show when={scheduleMode() === "scheduled"}>
                                    <div class="editor-card-body">
                                        <SectionSchedule
                                            delta={scheduleDelta()}
                                            isLocked={
                                                canonicalBlock()?.isLocked ??
                                                false
                                            }
                                            hasOpenEditor={scheduleEditorOpen()}
                                            onHasOpenEditorChange={
                                                setScheduleEditorOpen
                                            }
                                        />
                                        <Show when={isScheduleViolation()}>
                                            <p
                                                class="mt-3 flex items-center gap-1.5 text-xs text-destructive"
                                                role="alert"
                                            >
                                                <CircleAlert
                                                    size={14}
                                                    aria-hidden="true"
                                                />
                                                <span>
                                                    {m.schedule_not_more_restrictive_warning()}
                                                </span>
                                            </p>
                                        </Show>
                                    </div>
                                </Show>
                            </section>
                        </div>
                    </Show>
                </Show>
            </div>
                </div>
            </div>

            <footer
                class={{
                    "editor-page-footer": true,
                    "has-more-below": hasMoreBelow(),
                }}
                data-has-more-below={hasMoreBelow() ? "true" : "false"}
            >
                <div class="editor-footer-inner">
                <div class="footer-status" aria-live="polite">
                    <Show
                        when={!scheduleEditorOpen()}
                        fallback={
                            <span class="footer-warning">
                                <CircleAlert size={14} aria-hidden="true" />
                                <span>{m.schedule_period_finish_edit()}</span>
                            </span>
                        }
                    >
                        <Show
                            when={!invalidForSave()}
                            fallback={
                                <span class="footer-hint">
                                    <CircleAlert size={14} aria-hidden="true" />
                                    <span>{validationMessage()}</span>
                                </span>
                            }
                        >
                            <span class="footer-ready">
                                <ShieldCheck size={14} aria-hidden="true" />
                                <span>{summaryParts().join(" · ")}</span>
                            </span>
                        </Show>
                    </Show>
                </div>
                <div class="footer-actions">
                    <Button
                        variant="outline"
                        disabled={isSubmitting() || scheduleEditorOpen()}
                        onClick={leaveEditor}
                    >
                        {m.cancel()}
                    </Button>
                    <Button
                        onClick={() => void handleSave()}
                        disabled={
                            isSubmitting() ||
                            isLoadingData() ||
                            dataLoadFailed() ||
                            scheduleEditorOpen() ||
                            invalidForSave()
                        }
                        class="save-action editor-primary-action"
                    >
                        <Show when={isSubmitting()}>
                            <Spinner data-icon="inline-start" />
                        </Show>
                        {isSubmitting()
                            ? canonicalBlock()
                                ? m.saving()
                                : m.creating()
                            : canonicalBlock()
                              ? m.save()
                              : m.block_button_create_activate()}
                    </Button>
                </div>
                </div>
            </footer>
        </main>
    );
}
