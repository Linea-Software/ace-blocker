import { onSettled } from "solid-js";
import { reactiveFields } from "$lib/stores/reactive-fields";
import * as m from "$lib/paraglide/messages.js";
import { userStore } from "$lib/stores/user-store";
import { KeyRound, CircleCheck, Crown } from "@lucide/solid";
import UpgradeToProButton from "$lib/components/UpgradeToProButton";
import { openAccountPage } from "$lib/utils/account-browser";
import { logout } from "$lib/engine-client";
import { invoke, isTauri } from "@tauri-apps/api/core";
import "./_LicenseSection.css";

export default function LicenseSection() {
    const state = {
        linkActive: false,
        cancelling: false,
        signingOut: false,
        linkMessage: null as string | null,
        linkFailure: false,
    };
    reactiveFields(state, [
        "linkActive",
        "cancelling",
        "signingOut",
        "linkMessage",
        "linkFailure",
    ]);
    let disposed = false;

    async function stopLink() {
        if (!state.linkActive || state.cancelling || !isTauri()) return;
        state.cancelling = true;
        try {
            await invoke("desktop_auth_cancel");
        } catch {
            state.cancelling = false;
        }
    }

    onSettled(() => () => {
        disposed = true;
        if (state.linkActive && isTauri())
            void invoke("desktop_auth_cancel").catch(() => {});
    });

    async function signIn() {
        if (state.linkActive || state.signingOut) return;
        state.linkActive = true;
        state.linkFailure = false;
        state.linkMessage = null;
        try {
            if (!isTauri()) {
                await openAccountPage("sign-in");
                return;
            }
            const result = await invoke<"linked" | "cancelled" | "expired">(
                "desktop_auth_start",
            );
            if (result === "linked") {
                await userStore.refreshAfterLoginOrEntitlementChange();
                // Re-read the committed engine state even if the refresh
                // coalesced with an earlier, pre-login focus event.
                await userStore.fetch();
                if (!disposed) state.linkMessage = m.device_link_success();
            } else if (result === "expired" && !disposed) {
                state.linkMessage = m.device_link_expired();
                state.linkFailure = true;
            }
        } catch {
            if (!disposed) {
                state.linkMessage = m.device_link_failed();
                state.linkFailure = true;
            }
        } finally {
            if (!disposed) {
                state.linkActive = false;
                state.cancelling = false;
            }
        }
    }

    async function disconnect() {
        if (state.linkActive || state.signingOut) return;
        state.signingOut = true;
        state.linkFailure = false;
        state.linkMessage = null;
        try {
            const { error } = await logout();
            if (error) throw new Error("Logout failed");
            await userStore.refreshAfterLoginOrEntitlementChange();
            await userStore.fetch();
        } catch {
            state.linkFailure = true;
            state.linkMessage = m.desktop_auth_disconnect_failed();
        } finally {
            state.signingOut = false;
        }
    }

    return (
        <section class="settings-section ace-settings-license">
            <header>
                <span class="section-mark" aria-hidden="true">
                    <KeyRound size={16} />
                </span>
                <div>
                    <h2>{m.license()}</h2>
                    <p>{m.settings_license_description()}</p>
                </div>
            </header>
            <div class={userStore.isPro ? "license-row pro" : "license-row"}>
                <span class="plan-mark" aria-hidden="true">
                    {userStore.isPro ? (
                        <CircleCheck size={18} />
                    ) : (
                        <Crown size={18} />
                    )}
                </span>
                <div class="plan-copy">
                    <h3>
                        {userStore.isPro
                            ? m.pro_status_active()
                            : m.pro_status_inactive()}
                    </h3>
                    <span>
                        {userStore.isPro
                            ? m.pro_unlock_thanks()
                            : m.settings_license_upgrade_description()}
                    </span>
                    {userStore.accountInfoLoaded ? (
                        <span>
                            {userStore.isConnected
                                ? m.desktop_auth_connected()
                                : m.desktop_auth_disconnected()}
                        </span>
                    ) : null}
                </div>
                <div class="license-actions">
                    {!userStore.isPro ? <UpgradeToProButton /> : null}
                    {userStore.accountInfoLoaded ? (
                        userStore.isConnected ? (
                            <button
                                type="button"
                                class="sign-in-action"
                                disabled={state.linkActive || state.signingOut}
                                onClick={disconnect}
                            >
                                {m.desktop_auth_disconnect()}
                            </button>
                        ) : (
                            <button
                                type="button"
                                class="sign-in-action"
                                disabled={state.linkActive || state.signingOut}
                                onClick={signIn}
                            >
                                {m.device_link_start()}
                            </button>
                        )
                    ) : null}
                </div>
            </div>
            {state.linkActive || state.linkMessage ? (
                <div class="device-link-panel" role="status" aria-live="polite">
                    {state.linkActive ? (
                        <>
                            <p class="font-semibold">{m.device_link_title()}</p>
                            <p class="mt-1">{m.device_link_instructions()}</p>
                            <p>{m.device_link_waiting()}</p>
                            <button
                                type="button"
                                class="sign-in-action"
                                disabled={state.cancelling}
                                onClick={stopLink}
                            >
                                {m.device_link_cancel()}
                            </button>
                        </>
                    ) : (
                        <p
                            class={
                                state.linkFailure
                                    ? "device-link-error"
                                    : undefined
                            }
                        >
                            {state.linkMessage}
                        </p>
                    )}
                </div>
            ) : null}
        </section>
    );
}
