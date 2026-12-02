import { createSignal, onSettled, Show } from "solid-js";
import { ShieldAlert, RefreshCw, ChevronDown, ArrowUpRight, Copy, Check } from "@lucide/solid";
import * as m from "$lib/paraglide/messages.js";
import { getLocale } from "$lib/paraglide/runtime";
import { engineStore } from "$lib/stores/engine";
import "./RecoveryScreen.css";

export default function RecoveryScreen() {
    const [troubleshoot, setTroubleshoot] = createSignal(false);
    const [copied, setCopied] = createSignal(false);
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
    const diagnosticReport = () => [
        "Ace Blocker — protection connection",
        "Connection: " + engineStore.connection,
        "Last check: " + engineStore.lastCheck,
        "Checked at: " + (engineStore.lastCheckedAt === null ? "unknown" : new Date(engineStore.lastCheckedAt).toISOString()),
        "Platform: " + (navigator.userAgent.includes("Windows") ? "Windows" : navigator.userAgent.includes("Linux") ? "Linux" : navigator.userAgent.includes("Mac") ? "macOS" : "unknown"),
    ].join("\n");

    async function copyReport() {
        setCopied(false);
        try {
            await navigator.clipboard.writeText(diagnosticReport());
            setCopied(true);
        } catch {
            report?.focus();
            report?.select();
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
                    <textarea ref={report} readonly aria-label={m.recovery_details()} value={diagnosticReport()} rows={5} />
                    <button type="button" class="recovery-copy" onClick={() => void copyReport()}>
                        {copied() ? <Check size={14} aria-hidden="true" /> : <Copy size={14} aria-hidden="true" />}
                        {copied() ? m.recovery_copied() : m.recovery_copy()}
                    </button>
                </details>
            </div>
        </section>
    );
}
