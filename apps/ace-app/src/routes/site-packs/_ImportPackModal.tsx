import { invoke, isTauri } from "@tauri-apps/api/core";
import { createMemo, createSignal, For, Show, onSettled } from "solid-js";
import { open as openFilePicker } from "@tauri-apps/plugin-dialog";
import { toast } from "solid-sonner";
import { createSitePack, type SitePackFormat, type SitePackSourceType } from "$engine-client";
import * as m from "$lib/paraglide/messages.js";
import { FileText, FileUp, Globe, Plus, Trash2, X } from "@lucide/solid";
import { Input } from "$lib/components/ui/input/solid";
import { Textarea } from "$lib/components/ui/textarea/solid";
import { Button } from "$lib/components/ui/button/solid";
import { Spinner } from "$lib/components/ui/spinner/solid";
import { Label } from "$lib/components/ui/label/solid";
import IconPicker from "./_IconPicker";
import { IncompleteSitePackImportError, waitForSitePackImport } from "./_site-pack-import";

export interface ImportPackModalProps {
    open: boolean;
    onOpenChange: (open: boolean) => void;
    onSave?: () => void | Promise<void>;
}

type ListPreview = { validWebsites: number; duplicates: number; invalidEntries: number };

type Source = {
    type: SitePackSourceType;
    format: SitePackFormat;
    value: string;
};

export default function ImportPackModal(props: ImportPackModalProps) {
    return (
        <Show when={props.open}>
            <CreateListDialog open={props.open} onOpenChange={props.onOpenChange} onSave={props.onSave} />
        </Show>
    );
}

function CreateListDialog(props: ImportPackModalProps) {
    const [packName, setPackName] = createSignal("");
    const [description, setDescription] = createSignal("");
    const [sources, setSources] = createSignal<Source[]>([]);
    const [choice, setChoice] = createSignal<SitePackSourceType>("text");
    const [format, setFormat] = createSignal<SitePackFormat>("auto");
    const [websites, setWebsites] = createSignal("");
    const [url, setUrl] = createSignal("");
    const [icon, setIcon] = createSignal<string | null>(null);
    const [pickerOpen, setPickerOpen] = createSignal(false);
    const [advanced, setAdvanced] = createSignal(false);
    const [creating, setCreating] = createSignal(false);
    const [pickingFile, setPickingFile] = createSignal(false);
    const [error, setError] = createSignal("");
    const [checkingPreview, setCheckingPreview] = createSignal(false);
    const [preview, setPreview] = createSignal<{ text: string; format: SitePackFormat; counts: ListPreview } | null>(null);
    const currentPreview = () => {
        const result = preview();
        return result?.text === websites().trim() && result.format === format() ? result.counts : null;
    };
    const busy = () => creating() || pickingFile() || checkingPreview();
    const hasPending = () => Boolean(websites().trim() || url().trim());
    const ready = createMemo(() => !!packName().trim() && (sources().length > 0 || hasPending()));
    let overlay!: HTMLDivElement;
    let dialog!: HTMLElement;
    let alive = true;

    const choices: { value: SitePackSourceType; label: () => string }[] = [
        { value: "text", label: m.custom_list_enter_websites },
        { value: "file", label: m.custom_list_import_file },
        { value: "url", label: m.custom_list_online },
    ];

    function dismiss() {
        if (!busy()) props.onOpenChange?.(false);
    }

    // The existing icon picker uses a body portal. Include its controls in the
    // focus scope rather than clipping it inside a native top-layer dialog.
    onSettled(() => {
        const previous = document.activeElement;
        const changed: HTMLElement[] = [];
        for (let node: HTMLElement | null = overlay; node?.parentElement; node = node.parentElement) {
            for (const sibling of node.parentElement.children) {
                if (sibling !== node && sibling instanceof HTMLElement && !sibling.inert) {
                    sibling.inert = true;
                    changed.push(sibling);
                }
            }
            if (node.parentElement === document.body) break;
        }
        const frame = requestAnimationFrame(() => dialog.querySelector<HTMLElement>("#custom-list-name")?.focus());
        const popup = () => pickerOpen()
            ? document.querySelector<HTMLElement>('[data-slot="popover-content"][aria-label="' + CSS.escape(m.choose_icon()) + '"]')
            : null;
        const inScope = (target: Node | null) => !!target &&
            (dialog.contains(target) || Boolean(popup()?.contains(target)));
        const focusable = () => [dialog, popup()].flatMap((root) => root
            ? Array.from(root.querySelectorAll<HTMLElement>('button:not(:disabled), input:not(:disabled), textarea:not(:disabled), select:not(:disabled), a[href], summary, [tabindex]:not([tabindex="-1"])'))
            : []).filter((el) => el.getClientRects().length > 0 && !el.closest("[inert]"));
        function keydown(event: KeyboardEvent) {
            if (event.key === "Escape") {
                event.preventDefault();
                event.stopImmediatePropagation();
                if (pickerOpen()) {
                    setPickerOpen(false);
                    dialog.querySelector<HTMLElement>('button[aria-expanded="true"]')?.focus();
                } else dismiss();
                return;
            }
            if (event.key !== "Tab") return;
            const items = focusable();
            const first = items[0], last = items[items.length - 1];
            if (!first || !last) {
                event.preventDefault();
                dialog.focus();
            } else if (!inScope(document.activeElement) ||
                (event.shiftKey ? document.activeElement === first : document.activeElement === last)) {
                event.preventDefault();
                (event.shiftKey ? last : first).focus();
            }
        }
        function focusin(event: FocusEvent) {
            if (event.target instanceof Node && !inScope(event.target)) {
                (focusable()[0] ?? dialog).focus();
            }
        }
        document.addEventListener("keydown", keydown, true);
        document.addEventListener("focusin", focusin, true);
        return () => {
            alive = false;
            cancelAnimationFrame(frame);
            document.removeEventListener("keydown", keydown, true);
            document.removeEventListener("focusin", focusin, true);
            for (const element of changed) element.inert = false;
            queueMicrotask(() => {
                if (previous instanceof HTMLElement && previous.isConnected) previous.focus();
            });
        };
    });

    function validUrl(value: string) {
        try {
            const parsed = new URL(value);
            return (parsed.protocol === "https:" || parsed.protocol === "http:") &&
                !parsed.username && !parsed.password;
        } catch {
            return false;
        }
    }

    function draftSource(type: "text" | "url"): Source | null {
        const value = (type === "text" ? websites() : url()).trim();
        if (!value) return null;
        return { type, value, format: format() };
    }

    function addDraft(type: "text" | "url") {
        const source = draftSource(type);
        if (!source || busy()) return;
        if (type === "url" && !validUrl(source.value)) {
            setError(m.custom_list_invalid_url());
            return;
        }
        setSources((previous) => [...previous, source]);
        if (type === "text") setWebsites("");
        else setUrl("");
        setError("");
    }

    async function previewWebsites() {
        const text = websites().trim();
        if (!text || busy() || !isTauri()) return;
        const selectedFormat = format();
        setCheckingPreview(true);
        setError("");
        try {
            const counts = await invoke<ListPreview>("preview_custom_list", { text, format: selectedFormat });
            if (alive) setPreview({ text, format: selectedFormat, counts });
        } catch {
            if (alive) setError(m.custom_list_preview_failed());
        } finally {
            if (alive) setCheckingPreview(false);
        }
    }

    async function selectFile() {
        if (busy()) return;
        setPickingFile(true);
        setError("");
        const selectedFormat = format();
        try {
            const result = await openFilePicker({
                multiple: false,
                filters: [{ name: m.custom_list_import_file(), extensions: ["txt", "hosts"] }],
            });
            if (alive && typeof result === "string") {
                setSources((previous) => [...previous, { type: "file", value: result, format: selectedFormat }]);
            }
        } catch {
            if (alive) setError(m.custom_list_file_error());
        } finally {
            if (alive) setPickingFile(false);
        }
    }

    async function create() {
        if (!ready() || busy()) return;
        const pendingUrl = draftSource("url");
        if (pendingUrl && !validUrl(pendingUrl.value)) {
            setChoice("url");
            setError(m.custom_list_invalid_url());
            return;
        }
        // Include both drafts, even if the user has switched input methods.
        const pendingText = draftSource("text");
        const allSources = [...sources(), ...(pendingText ? [pendingText] : []), ...(pendingUrl ? [pendingUrl] : [])];
        setError("");
        setPickerOpen(false);
        setCreating(true);
        try {
            if (isTauri()) {
                // Check manual entries again before creation, using the native parser.
                for (const source of allSources.filter(item => item.type === "text")) {
                    const counts = await invoke<ListPreview>("preview_custom_list", {
                        text: source.value, format: source.format,
                    });
                    if (counts.validWebsites === 0 || counts.invalidEntries > 0) {
                        setChoice("text");
                        setError(m.custom_list_invalid_entries());
                        setCreating(false);
                        return;
                    }
                }
            }
            const { stream } = await createSitePack({
                body: {
                    name: packName().trim(),
                    description: description().trim() || null,
                    icon: icon(),
                    sources: allSources.map((source) => ({
                        source: source.value,
                        sourceType: source.type,
                        format: source.format,
                    })),
                },
            });
            if (!stream) throw new IncompleteSitePackImportError();
            await waitForSitePackImport(stream);
        } catch (failure) {
            setError(failure instanceof IncompleteSitePackImportError
                ? m.custom_list_incomplete()
                : m.custom_list_create_error());
            setCreating(false);
            return;
        }
        toast.success(m.site_pack_created_success());
        // A refresh failure must not invite a second creation after success.
        props.onOpenChange?.(false);
        try {
            await props.onSave?.();
        } catch {
            toast.error(m.custom_list_refresh_error());
        }
    }

    function sourceLabel(source: Source) {
        if (source.type === "text") return m.custom_list_enter_websites();
        if (source.type === "file") return source.value.split(/[\\/]/).pop() || source.value;
        return source.value;
    }

    return (
        <div ref={overlay} class="fixed inset-0 z-[70] grid place-items-center ace-modal-overlay p-4" role="presentation"
            onClick={(event) => { if (event.target === event.currentTarget) dismiss(); }}>
            <section ref={dialog} role="dialog" aria-modal="true" aria-labelledby="custom-list-title"
                aria-describedby="custom-list-description" tabindex={-1}
                class="custom-list-dialog border-border bg-card flex max-h-[90dvh] w-full max-w-xl flex-col overflow-hidden rounded-md border">
                <header class="flex items-start justify-between gap-3 border-b border-border p-4">
                    <div>
                        <h2 id="custom-list-title" class="text-xl font-semibold">{m.import_custom_pack()}</h2>
                        <p id="custom-list-description" class="text-sm text-muted-foreground">{m.import_custom_pack_description()}</p>
                    </div>
                    <button type="button" class="shrink-0 p-1 text-muted-foreground hover:text-foreground"
                        aria-label={m.close()} disabled={busy()} onClick={dismiss}><X size={18} aria-hidden="true" /></button>
                </header>
                <div class="flex-1 overflow-y-auto p-4">
                    <fieldset disabled={busy()} class="flex min-w-0 flex-col gap-4">
                        <div class="grid gap-1.5">
                            <Label for="custom-list-name">{m.pack_name()}</Label>
                            <Input id="custom-list-name" value={packName()} onInput={(e) => setPackName(e.currentTarget.value)}
                                placeholder={m.import_pack_name_placeholder()} autocomplete="off" />
                        </div>
                        <div class="grid gap-2">
                            <p class="text-sm font-medium">{m.custom_list_add_heading()}</p>
                            <div class="custom-list-choices" role="group" aria-label={m.custom_list_add_heading()}>
                                <For each={choices}>{(item) => (
                                    <button type="button" aria-pressed={choice() === item.value ? "true" : "false"} onClick={() => {setChoice(item.value); setError("");}}>
                                        <Show when={item.value === "text"}><FileText size={17} aria-hidden="true" /></Show>
                                        <Show when={item.value === "file"}><FileUp size={17} aria-hidden="true" /></Show>
                                        <Show when={item.value === "url"}><Globe size={17} aria-hidden="true" /></Show>
                                        <span>{item.label()}</span>
                                    </button>
                                )}</For>
                            </div>
                            <Show when={choice() === "text"}>
                                <Label for="custom-list-websites">{m.custom_list_websites_label()}</Label>
                                <Textarea id="custom-list-websites" value={websites()} onInput={(e) => setWebsites(e.currentTarget.value)}
                                    placeholder={"example.com\nexample.org"} class="min-h-24 resize-y" />
                                <p class="text-xs text-muted-foreground">{m.custom_list_websites_help()}</p>
                                <Show when={isTauri()}>
                                    <Button type="button" variant="outline" disabled={!websites().trim() || checkingPreview()} onClick={() => void previewWebsites()}>
                                        {m.custom_list_preview()}
                                    </Button>
                                    <Show when={currentPreview()}>
                                        {(result) => <p role="status" class="text-xs text-muted-foreground">
                                            {m.custom_list_preview_counts({ valid: result().validWebsites, duplicates: result().duplicates, invalid: result().invalidEntries })}
                                        </p>}
                                    </Show>
                                </Show>
                                <Button type="button" variant="outline" disabled={!websites().trim()} onClick={() => addDraft("text")}>
                                    <Plus size={16} aria-hidden="true" />{m.custom_list_add_source()}
                                </Button>
                            </Show>
                            <Show when={choice() === "file"}>
                                <Button type="button" variant="outline" class="w-full" onClick={() => void selectFile()}>
                                    <FileUp size={16} aria-hidden="true" />{m.select_file()}
                                </Button>
                                <p class="text-xs text-muted-foreground">{m.supported_pack_files()}</p>
                            </Show>
                            <Show when={choice() === "url"}>
                                <Label for="custom-list-url">{m.source_url_label()}</Label>
                                <Input id="custom-list-url" value={url()} onInput={(e) => setUrl(e.currentTarget.value)}
                                    placeholder={m.import_source_url_placeholder()}
                                    onKeyDown={(e) => { if (e.key === "Enter") { e.preventDefault(); addDraft("url"); } }} />
                                <Button type="button" variant="outline" disabled={!url().trim()} onClick={() => addDraft("url")}>
                                    <Plus size={16} aria-hidden="true" />{m.custom_list_add_source()}
                                </Button>
                            </Show>
                        </div>
                        <Show when={sources().length > 0}>
                            <div class="grid gap-2">
                                <p class="text-sm font-medium">{sources().length === 1 ? m.one_source_added() : m.sources_added({count: sources().length})}</p>
                                <For each={sources()}>{(source) => (
                                    <div class="flex min-w-0 items-center gap-2 rounded-sm border border-border p-2">
                                        <span class="min-w-0 flex-1 truncate text-sm" title={sourceLabel(source)}>{sourceLabel(source)}</span>
                                        <Button type="button" size="icon" variant="ghost" aria-label={m.remove_source()}
                                            onClick={() => setSources((old) => old.filter((item) => item !== source))}><Trash2 size={16} aria-hidden="true" /></Button>
                                    </div>
                                )}</For>
                            </div>
                        </Show>
                        <Show when={hasPending()}><p class="text-xs text-muted-foreground" aria-live="polite">{m.custom_list_pending()}</p></Show>
                        <details open={advanced()} onToggle={(e) => {
                            setAdvanced(e.currentTarget.open);
                            if (!e.currentTarget.open) setPickerOpen(false);
                        }} class="border-t border-border pt-3">
                            <summary class="cursor-pointer text-sm font-medium">{m.custom_list_advanced()}</summary>
                            <div class="grid gap-3 pt-3">
                                <div class="grid gap-1.5">
                                    <Label for="custom-list-description-input">{m.pack_description()}</Label>
                                    <Textarea id="custom-list-description-input" value={description()} onInput={(e) => setDescription(e.currentTarget.value)} />
                                </div>
                                <div class="flex items-center justify-between gap-3">
                                    <span class="text-sm">{m.pack_icon()}</span>
                                    <IconPicker selectedIcon={icon()} onSelectedIconChange={setIcon}
                                        open={pickerOpen()} onOpenChange={setPickerOpen} label={m.choose_icon()} side="left" disabled={busy()} />
                                </div>
                                <div class="grid gap-1.5">
                                    <Label for="custom-list-format">{m.pack_format()}</Label>
                                    <select id="custom-list-format" class="h-9 w-full rounded-sm border border-border bg-card px-2 text-sm"
                                        value={format()} onChange={(e) => setFormat(e.currentTarget.value as SitePackFormat)}>
                                        <option value="auto">{m.custom_list_format_auto()}</option>
                                        <option value="standard">{m.format_default()}</option>
                                        <option value="wildcarddomains">{m.format_wildcard()}</option>
                                    </select>
                                    <p class="text-xs text-muted-foreground">{m.custom_list_format_help()}</p>
                                </div>
                            </div>
                        </details>
                    </fieldset>
                    <Show when={error()}><p role="alert" class="mt-3 text-sm text-destructive">{error()}</p></Show>
                </div>
                <footer class="flex flex-wrap items-center justify-between gap-3 border-t border-border p-4">
                    <p class="min-w-0 flex-1 text-xs text-muted-foreground" aria-live="polite">
                        {creating() ? m.creating() : m.custom_list_verified_hint()}
                    </p>
                    <div class="flex gap-2">
                        <Button type="button" variant="outline" disabled={busy()} onClick={dismiss}>{m.cancel()}</Button>
                        <Button type="button" disabled={!ready() || busy()} onClick={() => void create()}>
                            <Show when={creating()}><Spinner data-icon="inline-start" /></Show>
                            {creating() ? m.creating() : m.create_pack()}
                        </Button>
                    </div>
                </footer>
            </section>
        </div>
    );
}
