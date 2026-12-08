import { reactiveFields } from "./reactive-fields";
import { isTauri } from "@tauri-apps/api/core";
import {
    getAccountInfo,
    refreshAccount,
    triggerContentUpdate,
    type AccountInfoResponse,
} from "$engine-client";

const USER_FETCH_INTERVAL_MS = 30_000;
/**
 * How long the store waits before refreshing again after a transient failure
 * (engine restarting, network blip). Use Free until the local or remote
 * account check succeeds; preserve the saved credential and consent.
 */
const TRANSIENT_FAILURE_BACKOFF_MS = 10_000;

/**
 * This is a Solid 2 reactive store that tracks a few things about the user. Right now
 * it is limited to knowing if the user is pro or not, and whether the ToS has
 * been accepted.
 *
 * Refresh model (single owner; see issue 4):
 *
 * - an immediate fetch on construction and a bounded periodic fetch while the
 *   app is open (logged-out requests are cheap local engine reads);
 * - a forced remote re-verification (typed refreshAccount RPC) when the app
 *   regains focus / becomes visible again — this is the trigger that surfaces
 *   a subscription upgrade/downgrade completed in the browser;
 * - `refreshAfterLoginOrEntitlementChange()` for callers that know an
 *   entitlement-changing action just happened (browser authorization, checkout
 *   return, engine (re)connect);
 * - failed entitlement checks use Free while preserving the local account and
 *   legal acceptance; a subsequent successful refresh can restore Pro.
 *
 * Remote refreshes are coalesced independently from local legal reads.
 */
class UserStore {
    isConnected: boolean = false;
    isPro: boolean = false;
    tosAccepted: boolean = false; // ignored until accountInfoLoaded
    accountInfoLoaded: boolean = false;
    accountLoadStatus: "loading" | "error" | "deferred" | "ready" = "loading";
    // Increments when the engine has refreshed Pro content and persisted the
    // latest site-pack catalogue; views can reload without restarting ACE.
    proContentRevision = 0;
    private proContentReady = false;
    private proContentSync: Promise<void> | null = null;
    private nextProContentAttempt = 0;
    private intervalId: ReturnType<typeof setInterval> | null = null;
    private inFlight: Promise<void> | null = null;
    private localInFlight: Promise<void> | null = null;
    private remoteRevision = 0;
    private refreshOnVisible: (() => void) | null = null;

    constructor() {
        reactiveFields(this, [
            "isConnected",
            "isPro",
            "tosAccepted",
            "accountInfoLoaded",
            "accountLoadStatus",
            "proContentRevision",
        ]);
        this.init();
    }

    async init() {
        await this.fetch();
        this.intervalId = setInterval(() => {
            void this.fetch();
            if (this.isConnected && this.accountInfoLoaded)
                void this.refreshAfterLoginOrEntitlementChange();
        }, USER_FETCH_INTERVAL_MS);
        // Refresh when the window regains focus or becomes visible — the most
        // common moment a subscription/entitlement change completes (the user
        // returns from the checkout/login page). Coalesced, so a burst of
        // focus events produces a single refresh.
        if (typeof window !== "undefined") {
            const refreshOnVisible = () => {
                if (document.visibilityState === "visible") {
                    this.refreshAfterLoginOrEntitlementChange();
                }
            };
            this.refreshOnVisible = refreshOnVisible;
            window.addEventListener("focus", refreshOnVisible);
            document.addEventListener("visibilitychange", refreshOnVisible);
        }
    }

    /** Call this to stop polling when the store is no longer needed. */
    destroy() {
        if (this.refreshOnVisible && typeof window !== "undefined") {
            window.removeEventListener("focus", this.refreshOnVisible);
            document.removeEventListener(
                "visibilitychange",
                this.refreshOnVisible,
            );
            this.refreshOnVisible = null;
        }
        if (this.transientRetryTimer !== null) {
            clearTimeout(this.transientRetryTimer);
            this.transientRetryTimer = null;
        }
        if (this.intervalId !== null) {
            clearInterval(this.intervalId);
            this.intervalId = null;
        }
    }

    /**
     * Force a remote entitlement re-verification then mirror the result.
     * Safe to call after login / logout / subscription changes / focus
     * regain: the engine skips remote requests when logged out and falls back
     * to Free on verification failure without forgetting the account.
     */
    async refreshAfterLoginOrEntitlementChange(): Promise<void> {
        await this.withCoalescing(async () => {
            try {
                const { data, error } = await refreshAccount({});
                this.remoteRevision++;
                if (error || !data) {
                    this.applyFreeFallback();
                    return;
                }
                // A remote check must not overwrite independently read legal acceptance.
                this.applyEntitlement(data);
            } catch {
                this.remoteRevision++;
                this.applyFreeFallback();
            }
        });
    }

    /**
     * Coalesces concurrent calls: while a refresh is in flight, further
     * triggers await the same operation instead of starting another request.
     */
    private async withCoalescing(
        operation: () => Promise<void>,
    ): Promise<void> {
        if (this.inFlight) return this.inFlight;
        const run = operation().finally(() => {
            this.inFlight = null;
        });
        this.inFlight = run;
        return run;
    }

    async fetch() {
        // Local legal acceptance must never share the remote refresh promise.
        if (this.localInFlight) return this.localInFlight;
        const revision = this.remoteRevision;
        const read = async () => {
            let timer: ReturnType<typeof setTimeout> | undefined;
            try {
                const result = await Promise.race([
                    getAccountInfo({}),
                    new Promise<never>((_, reject) => {
                        timer = setTimeout(
                            () =>
                                reject(
                                    new Error("Local account read timed out"),
                                ),
                            3000,
                        );
                    }),
                ]);
                if (result.error || !result.data) {
                    this.accountReadFailed();
                    return;
                }
                this.tosAccepted = result.data.tosAccepted;
                this.accountInfoLoaded = true;
                this.accountLoadStatus = "ready";
                if (revision === this.remoteRevision)
                    this.applyEntitlement(result.data);
            } catch {
                this.accountReadFailed();
            } finally {
                if (timer !== undefined) clearTimeout(timer);
            }
        };
        this.localInFlight = read().finally(() => {
            this.localInFlight = null;
        });
        return this.localInFlight;
    }

    /** Dismiss the checking screen without inventing legal acceptance. */
    deferAccountCheck() {
        if (this.accountInfoLoaded) return;
        this.applyFreeFallback();
        this.accountLoadStatus = "deferred";
        this.scheduleTransientRetry();
    }

    private applyFreeFallback() {
        this.isPro = false;
        this.proContentReady = false;
        this.nextProContentAttempt = 0;
    }

    private transientRetryTimer: ReturnType<typeof setTimeout> | null = null;

    async retryAccountInfo(): Promise<void> {
        if (this.accountInfoLoaded) return;
        if (this.accountLoadStatus !== "deferred")
            this.accountLoadStatus = "loading";
        await this.fetch();
    }

    private accountReadFailed() {
        if (!this.accountInfoLoaded && this.accountLoadStatus !== "deferred")
            this.accountLoadStatus = "error";
        this.applyFreeFallback();
        this.scheduleTransientRetry();
    }

    private scheduleTransientRetry() {
        if (this.transientRetryTimer) return;
        this.transientRetryTimer = setTimeout(() => {
            this.transientRetryTimer = null;
            this.fetch();
        }, TRANSIENT_FAILURE_BACKOFF_MS);
    }

    private applyEntitlement(data: AccountInfoResponse) {
        this.isConnected = data.isConnected;
        if (!this.accountInfoLoaded && this.accountLoadStatus === "deferred")
            return;
        this.isPro = data.isPro;

        if (data.isPro && (typeof window === "undefined" || isTauri())) {
            // Browser preview has synthetic Pro status and no engine content to sync.
            // Run once for a confirmed Pro entitlement, including after an
            // upgrade while ACE stays open. The engine handles downloads,
            // SHA validation, persistence and registration of available packs.
            void this.syncProContent();
        } else {
            // Re-activation must be able to request fresh Pro content.
            this.proContentReady = false;
            this.nextProContentAttempt = 0;
        }
    }

    private async syncProContent(): Promise<void> {
        if (
            this.proContentReady ||
            this.proContentSync ||
            Date.now() < this.nextProContentAttempt
        )
            return;

        this.proContentSync = (async () => {
            try {
                // Use the existing typed Engine RPC, never access download
                // endpoints or credentials directly from the WebView.
                const { error } = await triggerContentUpdate();
                if (!this.isPro) return;
                if (error?.code === "content_update_unavailable") {
                    // The release server is offline. Nothing was updated, so
                    // keep the installed content and leave the sync retryable.
                    console.warn(
                        "Pro content update unavailable; using installed content.",
                    );
                    this.nextProContentAttempt = Date.now() + 60_000;
                    return;
                }
                // The engine may have registered new official packs even
                // when one archive failed to download. Refresh open views
                // after every completed pass, including partial failures.
                this.proContentRevision += 1;
                if (error) throw error;
                this.proContentReady = true;
            } catch (error) {
                // Keep the confirmed entitlement even if content is offline;
                // a later account refresh can retry without hammering the server.
                if (error instanceof TypeError) {
                    console.warn(
                        "Pro content update connection unavailable; retrying later.",
                    );
                } else {
                    console.error("Could not refresh Pro content:", error);
                }
                this.nextProContentAttempt = Date.now() + 60_000;
            }
        })();
        try {
            await this.proContentSync;
        } finally {
            this.proContentSync = null;
        }
    }
}

export const userStore = new UserStore();
