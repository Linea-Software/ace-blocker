import { expect, test } from "@playwright/test";

test("diagnostics are prepared locally, require explicit consent, and submit exactly the reviewed report", async ({ page }) => {
    await page.goto("/");
    await expect(page.locator(".control-dashboard")).toBeVisible();
    await page.evaluate(async () => {
        const path = "/src/lib/stores/engine.ts";
        const loaded = performance.getEntriesByType("resource").map(entry => new URL(entry.name))
            .filter(url => url.pathname === path).at(-1);
        const { engineStore } = await import(/* @vite-ignore */ loaded ? loaded.pathname + loaded.search : path);
        const report = JSON.stringify({
            schemaVersion: 1, appVersion: "0.1.0", platform: "linux", arch: "x86_64",
            connection: "reconnecting", lastCheck: "connection_failed", checkedAt: "2026-12-02T10:00:00.000Z",
        }, null, 2);
        const calls: { name: string; args: unknown }[] = [];
        Object.assign(window, {
            isTauri: true,
            __diagnosticFixture: { calls, report },
            __TAURI_INTERNALS__: {
                invoke: async (name: string, args: unknown) => {
                    calls.push({ name, args });
                    if (name === "diagnostics_preview") return report;
                    if (name === "diagnostics_submit") return { id: "fixture-receipt" };
                    throw new Error("Non-diagnostic command blocked by fixture");
                },
            },
        });
        engineStore.refresh = async () => false;
        engineStore.isAlive = false;
        engineStore.lastCheck = "connection_failed";
        engineStore.outageSince = Date.now();
        engineStore.lastCheckedAt = Date.now();
    });
    const recovery = page.getByTestId("recovery-screen");
    await expect(recovery).toBeVisible();
    await recovery.getByText("Technical details", { exact: true }).click();
    await recovery.getByRole("button", { name: "Preview report" }).click();
    const send = recovery.getByRole("button", { name: "Send diagnostics" });
    await expect(send).toBeDisabled();
    await expect(recovery.locator("textarea")).toHaveValue(/"schemaVersion": 1/);
    const before = await page.evaluate(() => (window as any).__diagnosticFixture.calls.filter((c: any) => c.name === "diagnostics_submit"));
    expect(before).toHaveLength(0);
    await recovery.getByRole("checkbox").check();
    await expect(send).toBeEnabled();
    await send.click();
    await expect(recovery.getByText("Report sent. Reference: fixture-receipt")).toBeVisible();
    const fixture = await page.evaluate(() => (window as any).__diagnosticFixture);
    expect(fixture.calls.filter((c: any) => c.name === "diagnostics_submit")).toEqual([
        { name: "diagnostics_submit", args: { preview: fixture.report, consent: true } }
    ]);
});
