import "./StatusStrip.css";
import { Show } from "solid-js";
import * as m from "$lib/paraglide/messages.js";
import { engineStore } from "$lib/stores/engine";
import { Info, ShieldAlert, ArrowUpRight } from "@lucide/solid";

export default function StatusStrip(props: { showRecovery: boolean }) {
    return (
        <>
            <Show when={!props.showRecovery && !engineStore.isTauri && engineStore.isAlive}>
                <div class="status-strip status-strip--demo" role="status">
                    <Info size={16} aria-hidden="true" />
                    <strong>{m.status_browser_demo()}</strong>
                    <span>{m.status_browser_demo_description()}</span>
                </div>
            </Show>
            <Show when={props.showRecovery}>
                <div class="status-strip" data-testid="recovery-status-strip" role="status">
                    <ShieldAlert size={16} aria-hidden="true" />
                    <strong>{engineStore.connection === "starting" ? m.recovery_starting() : m.recovery_title()}</strong>
                    <a class="recovery-strip-link" href="/">
                        {m.recovery_open()} <ArrowUpRight size={13} aria-hidden="true" />
                    </a>
                </div>
            </Show>
        </>
    );
}
