import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
    getAccountInfo,
    refreshAccount,
    triggerContentUpdate,
} from "$engine-client";
import type { AccountInfoResponse } from "$engine-client";

vi.mock("$engine-client", () => ({
    getAccountInfo: vi.fn(),
    refreshAccount: vi.fn(),
    triggerContentUpdate: vi.fn(),
}));

const accountResponse = (isPro: boolean, isConnected = isPro) =>
    ({
        data: {
            isConnected,
            isPro,
            tosAccepted: true,
        } satisfies AccountInfoResponse,
    }) as Awaited<ReturnType<typeof getAccountInfo>>;

describe("Pro activation content refresh", () => {
    let store: (typeof import("./user-store"))["userStore"];

    beforeEach(async () => {
        vi.useFakeTimers();
        vi.resetModules();
        vi.clearAllMocks();
        vi.mocked(getAccountInfo).mockResolvedValue(accountResponse(false));
        vi.mocked(refreshAccount).mockResolvedValue(accountResponse(false));
        vi.mocked(triggerContentUpdate).mockResolvedValue(
            {} as Awaited<ReturnType<typeof triggerContentUpdate>>,
        );
        ({ userStore: store } = await import("./user-store"));
        await store.fetch();
    });

    afterEach(() => {
        store?.destroy();
        vi.useRealTimers();
    });

    it("does not block a local account read behind a pending remote refresh", async () => {
        let finish!: (value: ReturnType<typeof accountResponse>) => void;
        vi.mocked(refreshAccount).mockReturnValueOnce(
            new Promise((resolve) => {
                finish = resolve;
            }),
        );
        const remote = store.refreshAfterLoginOrEntitlementChange();
        vi.mocked(getAccountInfo).mockResolvedValueOnce(
            accountResponse(false, true),
        );
        await store.fetch();
        expect(store.accountInfoLoaded).toBe(true);
        expect(store.tosAccepted).toBe(true);
        finish(accountResponse(false, true));
        await remote;
    });

    it("uses Free on a remote failure and keeps the account and accepted terms", async () => {
        vi.mocked(refreshAccount).mockResolvedValueOnce(accountResponse(true));
        await store.refreshAfterLoginOrEntitlementChange();
        vi.mocked(refreshAccount).mockRejectedValueOnce(
            new TypeError("offline"),
        );
        await store.refreshAfterLoginOrEntitlementChange();
        expect(store.isPro).toBe(false);
        expect(store.isConnected).toBe(true);
        expect(store.tosAccepted).toBe(true);
        vi.mocked(refreshAccount).mockResolvedValueOnce(accountResponse(true));
        await store.refreshAfterLoginOrEntitlementChange();
        expect(store.isPro).toBe(true);
    });

    it("can defer an unavailable legal read without marking terms accepted", async () => {
        store.accountInfoLoaded = false;
        store.tosAccepted = false;
        store.accountLoadStatus = "loading";
        vi.mocked(getAccountInfo).mockReturnValueOnce(new Promise(() => {}));
        const pending = store.fetch();
        store.deferAccountCheck();
        expect(store.accountLoadStatus).toBe("deferred");
        expect(store.isPro).toBe(false);
        expect(store.tosAccepted).toBe(false);
        await vi.advanceTimersByTimeAsync(3001);
        await pending;
        expect(store.accountLoadStatus).toBe("deferred");
        await store.fetch();
        expect(store.accountInfoLoaded).toBe(true);
        expect(store.accountLoadStatus).toBe("ready");
    });

    it("distinguishes a connected Free account from a disconnected one", async () => {
        vi.mocked(refreshAccount).mockResolvedValue(
            accountResponse(false, true),
        );
        await store.refreshAfterLoginOrEntitlementChange();
        expect(store.isConnected).toBe(true);
        expect(store.isPro).toBe(false);
        expect(triggerContentUpdate).not.toHaveBeenCalled();
        vi.mocked(refreshAccount).mockResolvedValue(
            accountResponse(false, false),
        );
        await store.refreshAfterLoginOrEntitlementChange();
        expect(store.isConnected).toBe(false);
    });

    it("only asks the engine to sync when Pro is confirmed, once per entitlement", async () => {
        expect(store.isPro).toBe(false);
        expect(triggerContentUpdate).not.toHaveBeenCalled();

        vi.mocked(refreshAccount).mockResolvedValue(accountResponse(true));
        await store.refreshAfterLoginOrEntitlementChange();
        // The content download starts without blocking account verification.
        await Promise.resolve();
        await Promise.resolve();
        expect(store.isPro).toBe(true);
        expect(triggerContentUpdate).toHaveBeenCalledTimes(1);
        expect(store.proContentRevision).toBe(1);

        await store.refreshAfterLoginOrEntitlementChange();
        expect(triggerContentUpdate).toHaveBeenCalledTimes(1);
    });

    it("refreshes available packs after a partial update failure and retries later", async () => {
        const log = vi.spyOn(console, "error").mockImplementation(() => {});
        try {
            vi.mocked(triggerContentUpdate).mockResolvedValueOnce({
                error: {
                    code: "partial_failure",
                    status: 503,
                    error: "one pack unavailable",
                },
            } as Awaited<ReturnType<typeof triggerContentUpdate>>);
            vi.mocked(refreshAccount).mockResolvedValue(accountResponse(true));
            await store.refreshAfterLoginOrEntitlementChange();
            await Promise.resolve();
            await Promise.resolve();

            // Some metadata can already be saved, despite a partial download error.
            expect(store.proContentRevision).toBe(1);
            expect(triggerContentUpdate).toHaveBeenCalledTimes(1);
            await store.refreshAfterLoginOrEntitlementChange();
            expect(triggerContentUpdate).toHaveBeenCalledTimes(1);

            vi.mocked(getAccountInfo).mockResolvedValue(accountResponse(true));
            await vi.advanceTimersByTimeAsync(60_001);
            await store.refreshAfterLoginOrEntitlementChange();
            await Promise.resolve();
            await Promise.resolve();
            expect(triggerContentUpdate).toHaveBeenCalledTimes(2);
            expect(store.proContentRevision).toBeGreaterThanOrEqual(2);
        } finally {
            log.mockRestore();
        }
    });

    it("keeps Pro and installed content while release metadata is offline, then retries", async () => {
        const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
        const errorLog = vi
            .spyOn(console, "error")
            .mockImplementation(() => {});
        try {
            vi.mocked(triggerContentUpdate).mockResolvedValueOnce({
                error: {
                    code: "content_update_unavailable",
                    status: 503,
                    error: "release metadata temporarily unavailable",
                },
            } as Awaited<ReturnType<typeof triggerContentUpdate>>);
            vi.mocked(refreshAccount).mockResolvedValue(accountResponse(true));
            vi.mocked(getAccountInfo).mockResolvedValue(accountResponse(true));

            await store.refreshAfterLoginOrEntitlementChange();
            await Promise.resolve();
            await Promise.resolve();

            expect(store.isPro).toBe(true);
            expect(store.proContentRevision).toBe(0);
            expect(triggerContentUpdate).toHaveBeenCalledTimes(1);
            expect(warn).toHaveBeenCalledOnce();
            expect(errorLog).not.toHaveBeenCalled();

            await store.refreshAfterLoginOrEntitlementChange();
            expect(triggerContentUpdate).toHaveBeenCalledTimes(1);

            await vi.advanceTimersByTimeAsync(60_001);
            await store.refreshAfterLoginOrEntitlementChange();
            await Promise.resolve();
            await Promise.resolve();
            expect(triggerContentUpdate).toHaveBeenCalledTimes(2);
            expect(store.isPro).toBe(true);
            expect(store.proContentRevision).toBe(1);
        } finally {
            warn.mockRestore();
            errorLog.mockRestore();
        }
    });

    it("syncs again if a previously active Pro account is reactivated", async () => {
        vi.mocked(refreshAccount).mockResolvedValue(accountResponse(true));
        await store.refreshAfterLoginOrEntitlementChange();
        await Promise.resolve();
        await Promise.resolve();
        expect(store.proContentRevision).toBe(1);

        vi.mocked(refreshAccount).mockResolvedValue(accountResponse(false));
        await store.refreshAfterLoginOrEntitlementChange();
        vi.mocked(refreshAccount).mockResolvedValue(accountResponse(true));
        await store.refreshAfterLoginOrEntitlementChange();
        await Promise.resolve();
        await Promise.resolve();
        expect(triggerContentUpdate).toHaveBeenCalledTimes(2);
        expect(store.proContentRevision).toBe(2);
    });
});
