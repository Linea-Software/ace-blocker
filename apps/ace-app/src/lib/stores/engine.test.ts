import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const mocks = vi.hoisted(() => ({
    ping: vi.fn(),
    snapshot: vi.fn(),
    native: vi.fn(() => true),
}));
vi.mock("@tauri-apps/api/core", () => ({ isTauri: mocks.native }));
vi.mock("$engine-client", () => ({ ping: mocks.ping }));
vi.mock("./dashboard", () => ({ dashboardStore: { refresh: mocks.snapshot } }));

describe("protection recovery state", () => {
    beforeEach(() => {
        vi.useFakeTimers();
        vi.setSystemTime(new Date("2026-12-02T10:00:00Z"));
        vi.stubGlobal("window", {});
        vi.resetModules();
        vi.clearAllMocks();
        mocks.native.mockReturnValue(true);
        mocks.ping.mockResolvedValue({ error: { code: "transport_unavailable" } });
        mocks.snapshot.mockResolvedValue(true);
    });

    afterEach(() => {
        vi.clearAllTimers();
        vi.useRealTimers();
        vi.unstubAllGlobals();
    });

    it("starts without claiming protection, then escalates a persistent outage", async () => {
        let resolvePing!: (value: unknown) => void;
        mocks.ping.mockReturnValueOnce(new Promise(resolve => { resolvePing = resolve; }));
        const { engineStore } = await import("./engine");
        expect(engineStore.connection).toBe("starting");
        expect(engineStore.checking).toBe(true);
        const firstCheck = engineStore.refresh();
        expect(engineStore.refresh()).toBe(firstCheck);
        resolvePing({ error: { code: "transport_unavailable" } });
        expect(await firstCheck).toBe(false);
        expect(engineStore.connection).toBe("reconnecting");
        expect(engineStore.lastCheck).toBe("connection_failed");
        expect(mocks.snapshot).not.toHaveBeenCalled();
        await vi.advanceTimersByTimeAsync(20_001);
        expect(engineStore.connection).toBe("unavailable");
        expect(mocks.ping).toHaveBeenCalledTimes(3);
    });

    it("keeps the UI unavailable until both ping and a fresh snapshot succeed", async () => {
        const { engineStore } = await import("./engine");
        expect(await engineStore.refresh()).toBe(false);
        mocks.ping.mockResolvedValue({});
        mocks.snapshot.mockResolvedValue(false);
        expect(await engineStore.refresh()).toBe(false);
        expect(engineStore.lastCheck).toBe("status_failed");
        expect(engineStore.isAlive).toBe(false);
        mocks.snapshot.mockResolvedValue(true);
        expect(await engineStore.refresh()).toBe(true);
        expect(engineStore.connection).toBe("connected");
        expect(engineStore.outageSince).toBeNull();
        expect(mocks.snapshot).toHaveBeenCalledTimes(2);

        // A healthy routine ping need not fetch the complete dashboard.
        await engineStore.refresh();
        expect(mocks.snapshot).toHaveBeenCalledTimes(2);
        mocks.ping.mockRejectedValueOnce(new Error("unavailable"));
        expect(await engineStore.refresh()).toBe(false);
        expect(engineStore.connection).toBe("reconnecting");
        mocks.snapshot.mockRejectedValueOnce(new Error("unreadable"));
        expect(await engineStore.refresh()).toBe(false);
        expect(engineStore.lastCheck).toBe("status_failed");
        expect(engineStore.isAlive).toBe(false);
    });

    it("does not claim a native service or make native RPCs in browser preview", async () => {
        mocks.native.mockReturnValue(false);
        const { engineStore } = await import("./engine");
        expect(await engineStore.refresh()).toBe(true);
        expect(engineStore.isTauri).toBe(false);
        expect(mocks.ping).not.toHaveBeenCalled();
        expect(mocks.snapshot).not.toHaveBeenCalled();
    });
});
