import { createSignal, onSettled, Show } from "solid-js";
import { invoke, isTauri } from "@tauri-apps/api/core";
import { save } from "@tauri-apps/plugin-dialog";
import { writeTextFile } from "@tauri-apps/plugin-fs";
import { ShieldAlert, RefreshCw, ChevronDown, ArrowUpRight, Copy, Check } from "@lucide/solid";
import * as m from "$lib/paraglide/messages.js";
import { getLocale } from "$lib/paraglide/runtime";
import { engineStore } from "$lib/stores/engine";
import "./RecoveryScreen.css";

export default function RecoveryScreen() {
    const [troubleshoot, setTroubleshoot] = createSignal(false);
    const [copied, setCopied] = createSignal(false);
    const [preview, setPreview] = createSignal<string | null>(null);
    const [consent, setConsent] = createSignal(false);
    const [operation, setOperation] = createSignal<"preview" | "submit" | "export" | null>(null);
    const [receipt, setReceipt] = createSignal<string | null>(null);
    const [feedback, setFeedback] = createSignal<"preview_failed" | "submit_failed" | "export_failed" | "exported" | "copy_manual" | null>(null);
    // Solid 2 signals are batched; this synchronous guard also prevents rapid
    // repeated clicks before disabled attributes have reached the DOM.
    let busy = false;
    const native = isTauri();
    let heading!: HTMLHeadingElement;
    let report!: HTMLTextAreaElement;
    onSettled(() => { heading.focus({ preventScroll: true }); });

    const starting = () => engineStore.connection === "starting";
    const persistent = () => engineStore.connection === "unavailable";
    const title = () => starting() ? m.recovery_starting() : m.recovery_title();
    const status = () => starting() ? m.recovery_checking() : persistent() ? m.recovery_persistent() : m.recovery_reconnecting();
    const checkResult = () => {
        switch (engineStore.lastCheck) {
            case "connection_failed": return m.recovery_connection_failed();
            case "status_failed": return m.recovery_status_failed();
            case "ok": return m.recovery_check_ok();
            default: return m.recovery_checking();
        }
    };
    const lastChecked = () => engineStore.lastCheckedAt === null
        ? "—"
        : new Date(engineStore.lastCheckedAt).toLocaleString(getLocale());
    // Deliberately allowlist coarse status fields. No raw RPC errors, paths,
    // rule contents, identifiers, credentials, or personal browsing data.
    const localStatus = () => [
        "Ace Blocker — protection connection",
        "Connection: " + engineStore.connection,
        "Last check: " + engineStore.lastCheck,
        "Checked at: " + (engineStore.lastCheckedAt === null ? "unknown" : new Date(engineStore.lastCheckedAt).toISOString()),
    ].join("\n");

    const reportText = () => preview() ?? localStatus();
    const feedbackMessage = () => {
        switch (feedback()) {
            case "preview_failed": return m.recovery_diagnostics_preview_failed();
            case "submit_failed": return m.recovery_diagnostics_submit_failed();
            case "export_failed": return m.recovery_diagnostics_export_failed();
            case "exported": return m.recovery_diagnostics_exported();
            case "copy_manual": return m.recovery_diagnostics_copy_manual();
            default: return "";
        }
    };

    async function prepareReport() {
        if (!native || busy) return;
        busy = true;
        setOperation("preview");
        setConsent(false);
        setCopied(false);
        setReceipt(null);
        setFeedback(null);
        setPreview(null);
        try {
            // Capture one snapshot. Polling may continue, but the reviewed
            // payload never changes until the user explicitly prepares another.
            const snapshot = {
                connection: engineStore.connection,
                lastCheck: engineStore.lastCheck,
                checkedAt: engineStore.lastCheckedAt === null
                    ? null : new Date(engineStore.lastCheckedAt).toISOString(),
            };
            setPreview(await invoke<string>("diagnostics_preview", { snapshot }));
        } catch {
            setFeedback("preview_failed");
        } finally {
            busy = false;
            setOperation(null);
        }
    }

    async function submitReport() {
        const body = preview();
        if (!native || busy || !body || !consent() || receipt()) return;
        busy = true;
        setOperation("submit");
        setConsent(false);
        setFeedback(null);
        try {
            const response = await invoke<{ id: string }>("diagnostics_submit", { preview: body, consent: true });
            setReceipt(response.id);
        } catch {
            // The server might have accepted a request whose reply was lost.
            // Never automatically retry; keep the exact local copy available.
            setFeedback("submit_failed");
        } finally {
            busy = false;
            setOperation(null);
        }
    }

    async function exportReport() {
        const body = preview();
        if (!native || busy || !body) return;
        busy = true;
        setOperation("export");
        setFeedback(null);
        try {
            const path = await save({ defaultPath: "ace-diagnostics.json", filters: [{ name: "JSON", extensions: ["json"] }] });
            if (path) {
                await writeTextFile(path, body);
                setFeedback("exported");
            }
        } catch {
            setFeedback("export_failed");
        } finally {
            busy = false;
            setOperation(null);
        }
    }

    async function copyReport() {
        setCopied(false);
        setFeedback(null);
        try {
            await navigator.clipboard.writeText(reportText());
            setCopied(true);
        } catch {
            report?.focus();
            report?.select();
            setFeedback("copy_manual");
        }
    }
    function retry() {
        setCopied(false);
        void engineStore.refresh();
    }

    return (
        <section class="recovery-screen" data-testid="recovery-screen" data-state={engineStore.connection} aria-labelledby="recovery-heading">
            <div class="recovery-content">
                <div class="recovery-mark" aria-hidden="true">
                    <div class="recovery-mark-inner">
                        <ShieldAlert size={58} strokeWidth={1.4} />
                    </div>
                </div>
                <span class="recovery-kicker">{m.recovery_mode()}</span>
                <h1 id="recovery-heading" ref={heading} tabindex={-1}>{title()}</h1>
                <p class="recovery-description">
                    {starting() ? m.recovery_starting_description() : m.recovery_description()}
                </p>
                <div class="recovery-progress" role="status" aria-live="polite">
                    <RefreshCw size={16} class={engineStore.checking ? "recovery-spinning" : ""} aria-hidden="true" />
                    <span>{engineStore.checking ? m.recovery_checking() : status()}</span>
                </div>
                <div class="recovery-actions">
                    <button class="recovery-primary" type="button" aria-expanded={troubleshoot() ? "true" : "false"} aria-controls={troubleshoot() ? "recovery-help" : undefined} onClick={() => setTroubleshoot(!troubleshoot())}>
                        {m.recovery_troubleshoot()} <ChevronDown size={16} aria-hidden="true" />
                    </button>
                    <button type="button" disabled={engineStore.checking} onClick={retry}>{m.recovery_retry()}</button>
                </div>
                <Show when={troubleshoot()}>
                    <section class="recovery-help" id="recovery-help">
                        <h2>{m.recovery_troubleshoot()}</h2>
                        <ol>
                            <li>{m.recovery_step_wait()}</li>
                            <li>{m.recovery_step_restart()}</li>
                            <li>{m.recovery_step_support()}</li>
                        </ol>
                        <a href="/help">{m.help_support()} <ArrowUpRight size={14} aria-hidden="true" /></a>
                    </section>
                </Show>
                <details class="recovery-details">
                    <summary>{m.recovery_details()} <ChevronDown size={14} aria-hidden="true" /></summary>
                    <dl>
                        <dt>{m.recovery_last_check()}</dt><dd>{lastChecked()}</dd>
                        <dt>{m.recovery_check_result()}</dt><dd>{checkResult()}</dd>
                    </dl>
                    <div class="recovery-diagnostics">
                        <Show when={native}>
                            <h3>{m.recovery_diagnostics_title()}</h3>
                            <p>{m.recovery_diagnostics_description()}</p>
                            <button type="button" disabled={operation() !== null} onClick={() => void prepareReport()}>
                                {preview() ? m.recovery_diagnostics_refresh() : m.recovery_diagnostics_preview()}
                            </button>
                        </Show>
                            <Show when={native && !preview()}>
                                <p>{m.recovery_diagnostics_local_only()}</p>
                            </Show>
                            <textarea ref={report} readonly aria-label={preview() ? m.recovery_diagnostics_preview() : m.recovery_details()} value={reportText()} rows={preview() ? 9 : 5} />
                            <div class="recovery-diagnostics-actions">
                                <button type="button" class="recovery-copy" disabled={operation() !== null} onClick={() => void copyReport()}>
                                    {copied() ? <Check size={14} aria-hidden="true" /> : <Copy size={14} aria-hidden="true" />}
                                    {copied() ? m.recovery_copied() : m.recovery_copy()}
                                </button>
                                <Show when={preview()}>
                                    <button type="button" disabled={operation() !== null} onClick={() => void exportReport()}>
                                        {m.recovery_diagnostics_export()}
                                    </button>
                                </Show>
                            </div>
                        <Show when={preview() && !receipt()}>
                            <label class="recovery-diagnostics-consent">
                                <input type="checkbox" checked={consent()} disabled={operation() !== null} onChange={(event) => setConsent(event.currentTarget.checked)} />
                                <span>{m.recovery_diagnostics_consent()}</span>
                            </label>
                            <button type="button" class="recovery-primary" disabled={!consent() || operation() !== null} onClick={() => void submitReport()}>
                                {operation() === "submit" ? m.recovery_diagnostics_sending() : m.recovery_diagnostics_send()}
                            </button>
                        </Show>
                        <Show when={receipt()}>
                            <p class="recovery-diagnostics-feedback" role="status">{m.recovery_diagnostics_sent({ id: receipt()! })}</p>
                        </Show>
                        <Show when={feedback()}>
                            <p class="recovery-diagnostics-feedback" role="status">{feedbackMessage()}</p>
                        </Show>
                    </div>
                </details>
            </div>
        </section>
    );
}
