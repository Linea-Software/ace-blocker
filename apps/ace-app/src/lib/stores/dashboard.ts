import { reactiveFields } from "./reactive-fields";
import { getDashboardSnapshot } from "$engine-client";
import {
    type BlockMetricSummary,
    type DailyMetricPoint,
    type EnforcementStatus,
    type NetworkBlockSchema,
    type NetworkBlockSnapshot,
} from "$engine-client";

const EMPTY_HOURLY: number[] = Array.from({ length: 24 }, () => 0);

class DashboardStore {
    isLoading = true;
    loadError = false;
    /** Today's aggregate blocked-attempts count (computed locally from block
     *  decisions; no usage or per-site data). */
    blockedAttempts: number = 0;
    blockedAttemptsDaily: DailyMetricPoint[] = [];
    resistanceInterventionsDaily: DailyMetricPoint[] = [];
    resistanceInterventionsToday: number = 0;
    blockedByBlock: BlockMetricSummary[] = [];
    blockedByHour: number[] = [...EMPTY_HOURLY];

    activeBlocksCount = 0;
    totalBlocksCount = 0;
    networkBlocks: NetworkBlockSchema[] = [];
    networkBlockSnapshots: NetworkBlockSnapshot[] = [];

    engineEnabled = false;
    isLocked = false;
    lockEndRaw: string | null = null;
    resistanceStatus: EnforcementStatus = "disabled";
    scriptsEnabled = 0;
    scriptsTotal = 0;

    constructor() {
        reactiveFields(this, [
            "isLoading",
            "loadError",
            "blockedAttempts",
            "blockedAttemptsDaily",
            "resistanceInterventionsDaily",
            "resistanceInterventionsToday",
            "blockedByBlock",
            "blockedByHour",
            "activeBlocksCount",
            "totalBlocksCount",
            "networkBlocks",
            "networkBlockSnapshots",
            "engineEnabled",
            "isLocked",
            "lockEndRaw",
            "resistanceStatus",
            "scriptsEnabled",
            "scriptsTotal",
        ]);
    }

    async refresh(): Promise<boolean> {
        this.loadError = false;
        // Single batch call replaces the previous dashboard polling.
        const response = await getDashboardSnapshot();

        if (response.error || !response.data) {
            console.error("Dashboard Polling - Batch Error:", response.error);
            this.loadError = true;
            this.isLoading = false;
            return false;
        }

        const snapshot = response.data;

        // Blocked-attempts aggregate (local, block decisions only)
        if (typeof snapshot?.blockedAttempts === "number") {
            this.blockedAttempts = snapshot.blockedAttempts;
        }

        if (snapshot?.metrics) {
            this.blockedAttemptsDaily =
                snapshot.metrics.blockedAttemptsDaily ?? [];
            this.resistanceInterventionsDaily =
                snapshot.metrics.resistanceInterventionsDaily ?? [];
            this.resistanceInterventionsToday =
                snapshot.metrics.resistanceInterventionsToday ?? 0;
            this.blockedByBlock = snapshot.metrics.blockedByBlock ?? [];
            this.blockedByHour =
                snapshot.metrics.blockedByHour?.length === 24
                    ? snapshot.metrics.blockedByHour
                    : [...EMPTY_HOURLY];
        }

        // Network blocks
        if (snapshot?.blocks) {
            this.networkBlockSnapshots = snapshot.blocks;
            this.networkBlocks = snapshot.blocks.map((s) => s.block);
            this.totalBlocksCount = this.networkBlocks.length;
            this.activeBlocksCount = this.networkBlocks.filter(
                (b) => b.isActive,
            ).length;
        }

        // Resistance mode settings
        if (snapshot?.resistanceModeSettings) {
            const settings = snapshot.resistanceModeSettings;
            this.engineEnabled = settings.enabled;
            this.isLocked = settings.isLocked;
            this.lockEndRaw = settings.lockEnd || null;
            this.resistanceStatus = settings.enforcementStatus;
            this.scriptsEnabled = settings.scriptsEnabled ?? 0;
            this.scriptsTotal = settings.scriptsTotal ?? 0;
        }

        this.isLoading = false;
        return true;
    }
}

export const dashboardStore = new DashboardStore();
