import { createEffect, onSettled, Show, type ParentProps } from "solid-js";
import { useIsRouting, useLocation } from "@solidjs/router";
import * as m from "$lib/paraglide/messages.js";
import { Toaster, toast } from "solid-sonner";
import {
    CircleCheck,
    Info,
    Loader2,
    OctagonX,
    TriangleAlert,
} from "@lucide/solid";
import { initializeAppLanguage } from "$lib/utils/app-language";
import { initializeTheme, themeMode } from "$lib/utils/theme";
import { engineStore } from "$lib/stores/engine";
import { userStore } from "$lib/stores/user-store";
import { onboardingStore } from "$lib/stores/onboarding";
import TosModal from "$lib/components/TosModal";
import OnboardingWizard from "$lib/components/onboarding/OnboardingWizard";
import TutorialTour from "$lib/components/onboarding/TutorialTour";
import NavigationRail from "$lib/components/ace/structural/NavigationRail";
import RecoveryScreen from "$lib/components/ace/structural/RecoveryScreen";
import StatusStrip from "$lib/components/ace/structural/StatusStrip";
import { Router } from "./router";

function AppShell(props: ParentProps) {
    const isRouting = useIsRouting();
    const location = useLocation();
    const recovering = () => engineStore.connection !== "connected";
    const localRoute = () =>
        ["/help", "/getting-started", "/settings"].includes(
            location.pathname.replace(/\/$/, ""),
        );
    const accountDeferred = () =>
        userStore.accountLoadStatus === "deferred" &&
        !userStore.accountInfoLoaded;
    const showRecovery = () => recovering() && !localRoute();
    let previousConnection = engineStore.connection;
    createEffect(
        () => engineStore.connection,
        (connection) => {
            if (connection === "connected") {
                if (!userStore.accountInfoLoaded) void userStore.fetch();
                if (
                    previousConnection === "reconnecting" ||
                    previousConnection === "unavailable"
                ) {
                    toast.success(m.recovery_check_ok());
                }
            }
            previousConnection = connection;
        },
    );
    onSettled(() => {
        void initializeAppLanguage();
        return initializeTheme();
    });

    const legalGateLoading = () =>
        engineStore.isAlive &&
        !userStore.accountInfoLoaded &&
        !accountDeferred();
    const showTosModal = () =>
        engineStore.isAlive &&
        userStore.accountInfoLoaded &&
        !userStore.tosAccepted;
    const legalGateActive = () => legalGateLoading() || showTosModal();
    const showOnboardingWizard = () =>
        engineStore.isAlive &&
        userStore.accountInfoLoaded &&
        userStore.tosAccepted &&
        // Skip automatic first-run setup in browser previews; replay is available.
        (engineStore.isTauri || onboardingStore.wizardPreviouslyCompleted) &&
        onboardingStore.loaded &&
        !onboardingStore.wizardCompleted &&
        !onboardingStore.tourRunning;
    // The first-run wizard is a true modal: keyboard and pointer interaction
    // with the workspace must remain disabled until it is dismissed.
    const shellBlocked = () => legalGateActive() || showOnboardingWizard();
    const showTutorialTour = () =>
        engineStore.isAlive &&
        !legalGateActive() &&
        onboardingStore.loaded &&
        onboardingStore.tourRunning &&
        !onboardingStore.tourCompleted;

    return (
        <>
            <Toaster
                icons={{
                    loading: <Loader2 class="size-4 animate-spin" />,
                    success: <CircleCheck class="size-4" />,
                    error: <OctagonX class="size-4" />,
                    info: <Info class="size-4" />,
                    warning: <TriangleAlert class="size-4" />,
                }}
                position="bottom-right"
                theme={themeMode()}
                class="toaster group"
                style={{
                    "--normal-bg": "var(--popover)",
                    "--normal-text": "var(--popover-foreground)",
                    "--normal-border": "var(--border)",
                }}
            />
            <Show
                when={legalGateActive()}
                fallback={
                    <Show when={showOnboardingWizard()}>
                        <OnboardingWizard />
                    </Show>
                }
            >
                <TosModal
                    loading={legalGateLoading()}
                    loadFailed={userStore.accountLoadStatus === "error"}
                />
            </Show>
            <Show when={showTutorialTour()}>
                <TutorialTour />
            </Show>
            <div
                class="app-shell"
                inert={shellBlocked()}
                aria-hidden={shellBlocked() ? "true" : undefined}
            >
                <NavigationRail />
                <div class="workspace-column">
                    <StatusStrip showRecovery={recovering() && localRoute()} />
                    <Show when={accountDeferred()}>
                        <div class="status-strip" role="status">
                            <Info size={16} aria-hidden="true" />
                            <span>{m.account_check_deferred()}</span>
                            <button
                                type="button"
                                class="recovery-strip-link"
                                onClick={() =>
                                    void userStore.retryAccountInfo()
                                }
                            >
                                {m.retry()}
                            </button>
                        </div>
                    </Show>
                    <Show when={isRouting() && !showRecovery()}>
                        <div
                            class="workspace-navigation-progress"
                            role="status"
                            aria-label={m.ui_loading()}
                        >
                            <span aria-hidden="true" />
                        </div>
                    </Show>
                    <main
                        id="ace-workspace"
                        class="workspace ace-scrollbar"
                        aria-busy={isRouting() ? "true" : "false"}
                    >
                        <Show
                            when={!showRecovery()}
                            fallback={<RecoveryScreen />}
                        >
                            {props.children}
                        </Show>
                    </main>
                </div>
            </div>
        </>
    );
}

export default function App() {
    return <Router>{(route) => <AppShell>{route.children}</AppShell>}</Router>;
}
