import { createMemo, createSignal, For, Show } from "solid-js";
import { Button } from "$lib/components/ui/button/solid";
import { Input } from "$lib/components/ui/input/solid";
import { Trash2, Plus, CircleAlert, ChevronDown } from "@lucide/solid";
import * as m from "$lib/paraglide/messages.js";
import type { UserDefinedRulesDelta } from "$lib/deltas/user-defined-rules-delta";
import type { TempId } from "$lib/deltas/common";
import { websiteHostname, parseWebsiteList } from "./website-input";

export interface SectionRulesProps {
    delta: UserDefinedRulesDelta;
    disabled?: boolean;
    isLocked?: boolean;
}

const WEBSITES_PER_PAGE = 20;

export default function SectionRules(props: SectionRulesProps) {
    const [websiteInput, setWebsiteInput] = createSignal("");
    const [regexInput, setRegexInput] = createSignal("");
    const [websiteSearch, setWebsiteSearch] = createSignal("");
    const [websitePage, setWebsitePage] = createSignal(0);

    const activeRules = createMemo(() =>
        props.delta.currentRules.map((rule) => ({
            id: rule.id,
            rule: rule.rule,
            isTemp: !props.delta.isInitialRule(rule.id),
            type: rule.ruleType,
        })),
    );
    const domainRules = createMemo(() =>
        activeRules().filter((item) => item.type === "domain"),
    );
    const regexRules = createMemo(() =>
        activeRules().filter((item) => item.type === "regex"),
    );

    const parsedInput = createMemo(() => {
        const raw = websiteInput().trim();
        if (!raw) {
            return {
                websites: [] as string[],
                skipped: [] as string[],
                isMulti: false,
                error: null as string | null,
            };
        }
        const tokens = raw.split(/[\s,;]+/).filter(Boolean);
        const existingDomains = domainRules().map((item) => item.rule);
        if (tokens.length === 1) {
            const domain = websiteHostname(tokens[0]);
            if (!domain) {
                return {
                    websites: [],
                    skipped: tokens,
                    isMulti: false,
                    error: m.error_invalid_domain_format(),
                };
            }
            if (
                existingDomains.some((existing) => existing.toLowerCase() === domain)
            ) {
                return {
                    websites: [],
                    skipped: tokens,
                    isMulti: false,
                    error: m.website_already_added(),
                };
            }
            return { websites: [domain], skipped: [], isMulti: false, error: null };
        }
        const parsed = parseWebsiteList(raw, existingDomains);
        return {
            websites: parsed.websites,
            skipped: parsed.skipped,
            isMulti: true,
            error:
                parsed.websites.length === 0
                    ? m.error_invalid_domain_format()
                    : null,
        };
    });

    const filteredWebsites = createMemo(() =>
        domainRules().filter((item) =>
            item.rule
                .toLowerCase()
                .includes(websiteSearch().trim().toLowerCase()),
        ),
    );
    const websitePages = createMemo(() =>
        Math.max(1, Math.ceil(filteredWebsites().length / WEBSITES_PER_PAGE)),
    );
    const displayedWebsitePage = createMemo(() =>
        Math.min(websitePage(), websitePages() - 1),
    );
    const visibleWebsites = createMemo(() =>
        filteredWebsites().slice(
            displayedWebsitePage() * WEBSITES_PER_PAGE,
            (displayedWebsitePage() + 1) * WEBSITES_PER_PAGE,
        ),
    );

    function addWebsites() {
        const sites = parsedInput().websites;
        if (sites.length === 0 || props.disabled) return;
        for (const site of sites) props.delta.addRule(site, "domain");
        setWebsiteInput("");
    }

    function addRegexRule() {
        const value = regexInput().trim();
        if (!value || props.disabled) return;
        props.delta.addRule(value, "regex");
        setRegexInput("");
    }

    function removeRule(id: string | TempId, isTemp: boolean) {
        if (isTemp) props.delta.removeTempRule(id as TempId);
        else if (!props.isLocked) props.delta.removeRule(id.toString());
    }

    const renderRule = (item: {
        id: string;
        rule: string;
        isTemp: boolean;
    }) => (
        <div class="group flex min-w-0 items-center gap-2 px-3 py-2">
            <code
                class="min-w-0 flex-1 truncate font-mono text-xs"
                title={item.rule}
            >
                {item.rule}
            </code>
            <Button
                variant="ghost"
                size="icon"
                class="text-muted-foreground hover:text-destructive size-7 shrink-0"
                title={
                    !item.isTemp && props.isLocked
                        ? m.cannot_remove_rule_locked()
                        : m.delete()
                }
                aria-label={
                    !item.isTemp && props.isLocked
                        ? m.cannot_remove_rule_locked()
                        : m.delete()
                }
                disabled={
                    !!props.disabled || (!item.isTemp && !!props.isLocked)
                }
                onClick={() => removeRule(item.id, item.isTemp)}
            >
                <Trash2 class="size-3.5" aria-hidden="true" />
            </Button>
        </div>
    );

    return (
        <div class="space-y-4" id="rules">
            <div class="space-y-2">
                <div class="flex flex-col gap-2 sm:flex-row sm:items-start">
                    <textarea
                        rows={2}
                        placeholder={m.website_url_placeholder()}
                        value={websiteInput()}
                        onInput={(event) =>
                            setWebsiteInput(event.currentTarget.value)
                        }
                        onKeyDown={(event) => {
                            if (
                                event.key === "Enter" &&
                                !event.shiftKey &&
                                !parsedInput().isMulti
                            ) {
                                event.preventDefault();
                                addWebsites();
                            }
                        }}
                        class="min-h-[44px] w-full flex-1 resize-y rounded-[5px] border border-input bg-card px-3 py-2.5 text-sm leading-snug text-foreground placeholder:text-muted-foreground focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-ring disabled:opacity-50"
                        aria-label={m.specific_website_input_label()}
                        disabled={props.disabled}
                    />
                    <Button
                        onClick={addWebsites}
                        disabled={
                            !!props.disabled ||
                            parsedInput().websites.length === 0
                        }
                        class="h-11 shrink-0 gap-1.5 rounded-[5px] shadow-none"
                        aria-label={m.add_specific_website()}
                    >
                        <Plus class="size-4" aria-hidden="true" />
                        {parsedInput().isMulti &&
                        parsedInput().websites.length > 1
                            ? `${m.block_bulk_add_action()} (${parsedInput().websites.length})`
                            : m.add_specific_website()}
                    </Button>
                </div>
                <Show
                    when={parsedInput().error}
                    fallback={
                        <Show
                            when={parsedInput().isMulti}
                            fallback={
                                <p class="text-muted-foreground text-xs leading-relaxed">
                                    {m.website_url_scope_hint()} ·{" "}
                                    {m.block_bulk_add_hint()}
                                </p>
                            }
                        >
                            <p class="text-muted-foreground font-mono text-xs">
                                {parsedInput().websites.length} ·{" "}
                                {parsedInput().skipped.length}{" "}
                                {m.block_bulk_skipped()}
                            </p>
                        </Show>
                    }
                >
                    <p class="text-destructive text-xs">
                        {parsedInput().error}
                    </p>
                </Show>
            </div>

            <Show
                when={domainRules().length > 0}
                fallback={
                    <p class="text-muted-foreground text-xs">
                        {m.no_rules_added()}
                    </p>
                }
            >
                <Show when={domainRules().length > 5}>
                    <Input
                        placeholder={m.block_websites_search()}
                        aria-label={m.block_websites_search()}
                        value={websiteSearch()}
                        onInput={(event) => {
                            setWebsiteSearch(event.currentTarget.value);
                            setWebsitePage(0);
                        }}
                        class="bg-card h-9 rounded-[5px]"
                    />
                </Show>
                <div class="border-border divide-border divide-y overflow-hidden rounded-[5px] border bg-card">
                    <For each={visibleWebsites()}>
                        {(item) => renderRule(item)}
                    </For>
                </div>
                <Show
                    when={
                        domainRules().length > WEBSITES_PER_PAGE ||
                        !!websiteSearch().trim()
                    }
                >
                    <div class="flex flex-wrap items-center justify-between gap-3">
                        <p class="text-muted-foreground text-xs">
                            {m.block_websites_showing({
                                count: visibleWebsites().length,
                                total: filteredWebsites().length,
                            })}
                        </p>
                        <Show when={websitePages() > 1}>
                            <div class="flex items-center gap-2">
                                <Button
                                    size="sm"
                                    variant="outline"
                                    disabled={displayedWebsitePage() === 0}
                                    onClick={() =>
                                        setWebsitePage(
                                            Math.max(
                                                0,
                                                displayedWebsitePage() - 1,
                                            ),
                                        )
                                    }
                                >
                                    {m.block_websites_prev()}
                                </Button>
                                <span class="text-muted-foreground font-mono text-xs">
                                    {m.block_websites_page({
                                        page: displayedWebsitePage() + 1,
                                        pages: websitePages(),
                                    })}
                                </span>
                                <Button
                                    size="sm"
                                    variant="outline"
                                    disabled={
                                        displayedWebsitePage() >=
                                        websitePages() - 1
                                    }
                                    onClick={() =>
                                        setWebsitePage(
                                            displayedWebsitePage() + 1,
                                        )
                                    }
                                >
                                    {m.block_websites_next()}
                                </Button>
                            </div>
                        </Show>
                    </div>
                </Show>
            </Show>

            <details
                class="editor-advanced-disclosure"
                open={regexRules().length > 0 ? true : undefined}
            >
                <summary class="editor-advanced-summary">
                    <span>
                        {m.use_regex()}
                        <Show when={regexRules().length > 0}>
                            <span class="editor-advanced-count">
                                {regexRules().length}
                            </span>
                        </Show>
                    </span>
                    <ChevronDown
                        size={15}
                        class="editor-advanced-chevron"
                        aria-hidden="true"
                    />
                </summary>
                <div class="mt-3 space-y-3">
                    <p class="text-muted-foreground text-xs leading-relaxed">
                        {m.advanced_matching_description()}
                    </p>
                    <div class="flex gap-2">
                        <Input
                            placeholder={m.advanced_mode_placeholder()}
                            value={regexInput()}
                            onInput={(event) =>
                                setRegexInput(event.currentTarget.value)
                            }
                            onKeyDown={(event) => {
                                if (event.key === "Enter") addRegexRule();
                            }}
                            class="bg-card rounded-[5px] font-mono text-xs"
                            aria-label={m.advanced_matching_input_label()}
                            disabled={props.disabled}
                        />
                        <Button
                            onClick={addRegexRule}
                            size="icon"
                            disabled={!!props.disabled || !regexInput().trim()}
                            class="shrink-0 rounded-[5px] shadow-none"
                            aria-label={m.add_advanced_match()}
                        >
                            <Plus class="size-4" aria-hidden="true" />
                        </Button>
                    </div>
                    <div class="text-muted-foreground flex items-start gap-1.5 text-xs leading-relaxed">
                        <CircleAlert
                            class="mt-0.5 size-3.5 shrink-0"
                            aria-hidden="true"
                        />
                        <span>{m.advanced_mode_warning()}</span>
                    </div>
                    <Show when={regexRules().length > 0}>
                        <div class="border-border divide-border divide-y overflow-hidden rounded-[5px] border bg-card">
                            <For each={regexRules()}>
                                {(item) => renderRule(item)}
                            </For>
                        </div>
                    </Show>
                </div>
            </details>
        </div>
    );
}
