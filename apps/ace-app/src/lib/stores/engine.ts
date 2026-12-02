import { reactiveFields } from "./reactive-fields";
import { isTauri } from "@tauri-apps/api/core";
import { ping } from "$engine-client";
import { dashboardStore } from "./dashboard";

export type ProtectionConnection = "starting" | "reconnecting" | "unavailable" | "connected";
export type ProtectionCheck = "pending" | "connection_failed" | "status_failed" | "ok";
const RETRY_MS = 10_000;
const OUTAGE_GRACE_MS = 20_000;

/** Read-only health checks. A successful ping alone cannot confirm recovery. */
class EngineStore {
    isReady = false;
    isAlive = false;
    checking = false;
    lastCheck: ProtectionCheck = "pending";
    lastCheckedAt: number | null = null;
    outageSince: number | null = null;
    private inFlight: Promise<boolean> | null = null;

    constructor() {
        reactiveFields(this, [
            "isReady", "isAlive", "checking", "lastCheck", "lastCheckedAt", "outageSince",
        ]);
        void this.init();
    }

    get connection(): ProtectionConnection {
        if (!this.isReady) return "starting";
        if (this.isAlive) return "connected";
        if (this.outageSince !== null && this.lastCheckedAt !== null &&
            this.lastCheckedAt - this.outageSince >= OUTAGE_GRACE_MS) return "unavailable";
        return "reconnecting";
    }

    private async init() {
        await this.refresh();
        if (typeof window !== "undefined") {
            setInterval(() => void this.refresh(), RETRY_MS);
        }
    }

    refresh(): Promise<boolean> {
        if (this.inFlight) return this.inFlight;
        this.inFlight = this.check().finally(() => {
            this.inFlight = null;
            this.checking = false;
        });
        return this.inFlight;
    }

    private async check(): Promise<boolean> {
        this.checking = true;
        let result: ProtectionCheck = "connection_failed";
        if (!this.isTauri) {
            // Browser preview has synthetic, read-only data, not a real service.
            result = "ok";
        } else {
            try {
                const response = await ping();
                if (!response.error) {
                    result = "status_failed";
                    // Verify a fresh snapshot on startup and after loss of contact.
                    // Keep the UI fail-closed until that read succeeds.
                    if (this.isAlive || await dashboardStore.refresh()) result = "ok";
                }
            } catch {
                // Preserve the distinction between connection and snapshot failure.
            }
        }
        const now = Date.now();
        this.lastCheck = result;
        this.lastCheckedAt = now;
        this.outageSince = result === "ok" ? null : (this.outageSince ?? now);
        this.isAlive = result === "ok";
        this.isReady = true;
        return this.isAlive;
    }

    get isTauri() {
        return typeof window !== "undefined" && isTauri();
    }
}

export const engineStore = new EngineStore();
