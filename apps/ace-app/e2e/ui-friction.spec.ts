import { expect, test } from "@playwright/test";

test.describe("Desktop UI friction", () => {
    test("Developer settings expose local license and consent controls in dev", async ({
        page,
    }) => {
        await page.setViewportSize({ width: 800, height: 600 });
        await page.goto("/settings");

        // Browser-only smoke: controls are rendered, but no privileged RPC is
        // called because the real engine is only available inside Tauri.
        await expect(
            page.getByText("Developer diagnostics", { exact: true }),
        ).toBeAttached();
        await expect(page.locator("#debug-license-policy option")).toHaveText([
            "Default (saved license)",
            "Free (simulated)",
            "Pro (simulated)",
        ]);
        await expect(
            page.getByRole("button", {
                name: "Replay consent dialog",
                includeHidden: true,
            }),
        ).toHaveCount(1);
    });

    test("Categories keeps its primary action visible in a small window", async ({
        page,
    }) => {
        await page.setViewportSize({ width: 800, height: 600 });
        await page.goto("/site-packs");

        const importAction = page.getByRole("button", {
            name: /Create Custom List/,
        });
        await expect(importAction).toBeVisible({ timeout: 15_000 });
        const bounds = await importAction.boundingBox();
        expect(bounds).not.toBeNull();
        expect(bounds!.width).toBeGreaterThan(100);
        expect(bounds!.x + bounds!.width).toBeLessThanOrEqual(800);

        // Feature labels do not change on hover or keyboard focus.
        const label = importAction.locator(".action-label");
        await expect(label).toHaveText("Create Custom List");
        const initialWidth = (await importAction.boundingBox())!.width;
        await importAction.hover();
        await expect(label).toHaveText("Create Custom List");
        expect((await importAction.boundingBox())!.width).toBe(initialWidth);
        await importAction.focus();
        await expect(label).toHaveText("Create Custom List");

        const search = page.getByRole("searchbox", {
            name: /Search categories and Custom Lists/,
        });
        await search.fill("social");
        await page.getByRole("button", { name: "Clear search" }).click();
        await expect(search).toHaveValue("");
    });

    test("Navigation remains reachable when window height is constrained", async ({
        page,
    }) => {
        await page.setViewportSize({ width: 800, height: 300 });
        await page.goto("/getting-started");
        const settingsLink = page.getByRole("navigation").getByRole("link", {
            name: "Settings",
        });
        await expect(settingsLink).toBeAttached({ timeout: 15_000 });
        await settingsLink.scrollIntoViewIfNeeded();
        await expect(settingsLink).toBeInViewport();
    });

    test("Recovery replaces unavailable pages without duplicate alerts and restores the current route", async ({ page }) => {
        await page.goto("/network-blocks");
        await expect(page.getByRole("heading", { name: "Network Blocks" })).toBeVisible();
        await page.evaluate(async () => {
            const path = "/src/lib/stores/engine.ts";
            const loaded = performance.getEntriesByType("resource")
                .map(entry => new URL(entry.name))
                .filter(url => url.pathname === path).at(-1);
            const { engineStore } = await import(
                /* @vite-ignore */ loaded ? loaded.pathname + loaded.search : path
            );
            const fixture = { connected: false, retryCount: 0, store: engineStore };
            (window as any).__recoveryFixture = fixture;
            // Presentation fixture only: never calls or mutates a native service.
            engineStore.refresh = async () => {
                fixture.retryCount++;
                engineStore.lastCheckedAt = Date.now();
                engineStore.isAlive = fixture.connected;
                engineStore.lastCheck = fixture.connected ? "ok" : "connection_failed";
                return fixture.connected;
            };
            engineStore.isAlive = false;
            engineStore.outageSince = Date.now();
            engineStore.lastCheckedAt = Date.now();
            engineStore.lastCheck = "connection_failed";
        });

        const recovery = page.getByTestId("recovery-screen");
        const nav = page.getByRole("navigation");
        await expect(recovery).toBeVisible();
        await expect(recovery).toHaveAttribute("data-state", "reconnecting");
        await expect(recovery.getByRole("heading", { name: "Protection unavailable" })).toBeVisible();
        await expect(page.getByTestId("recovery-status-strip")).toHaveCount(0);
        await expect(page.getByRole("heading", { name: "Network Blocks" })).toHaveCount(0);
        await expect(page.getByRole("button", { name: "Create Block" })).toHaveCount(0);
        await recovery.getByRole("button", { name: "Troubleshoot" }).click();
        await expect(recovery.getByText(/restart your computer/)).toBeVisible();
        await recovery.getByText("Technical details", { exact: true }).click();
        await expect(recovery.getByText("Could not contact Ace Engine.")).toBeVisible();
        await expect(recovery.locator("textarea")).toHaveValue(/Last check: connection_failed/);

        await page.evaluate(() => {
            const store = (window as any).__recoveryFixture.store;
            store.lastCheckedAt = store.outageSince + 20_000;
        });
        await expect(recovery).toHaveAttribute("data-state", "unavailable");
        await recovery.getByRole("button", { name: "Retry now" }).click();
        expect(await page.evaluate(() => (window as any).__recoveryFixture.retryCount)).toBeGreaterThan(0);

        for (const [label, route] of [["Control", "/"], ["Resistance", "/resistance-mode"], ["Categories", "/site-packs"]]) {
            await nav.getByRole("link", { name: label, exact: true }).click();
            await expect(page).toHaveURL(new RegExp(route + "$"));
            await expect(recovery).toBeVisible();
            await expect(page.getByTestId("recovery-status-strip")).toHaveCount(0);
        }
        for (const label of ["Help", "Guide", "Settings"]) {
            await nav.getByRole("link", { name: label, exact: true }).click();
            await expect(recovery).toHaveCount(0);
            await expect(page.getByTestId("recovery-status-strip")).toBeVisible();
        }
        await expect(page.getByRole("button", { name: "Dark", exact: true })).toBeVisible();
        await expect(page.getByText("Developer diagnostics", { exact: true })).toHaveCount(0);
        await nav.getByRole("link", { name: "Blocks", exact: true }).click();
        await expect(recovery).toBeVisible();
        for (const width of [1200, 800, 400, 320]) {
            await page.setViewportSize({ width, height: 800 });
            expect(await recovery.evaluate(e => e.scrollWidth <= e.clientWidth + 1)).toBe(true);
        }
        await page.setViewportSize({ width: 1200, height: 800 });
        await page.screenshot({path: "test-results/ui-audit/recovery-mode.png"});
        await page.evaluate(() => { (window as any).__recoveryFixture.connected = true; });
        await recovery.getByRole("button", { name: "Retry now" }).click();
        await expect(recovery).toHaveCount(0);
        await expect(page.getByRole("heading", { name: "Network Blocks" })).toBeVisible();
        await expect(page).toHaveURL(/\/network-blocks$/);
        await expect(page.getByText("Adult websites", { exact: true })).toBeVisible();
    });

    test("Control fills large screens without overflowing compact windows", async ({
        page,
    }) => {
        await page.setViewportSize({ width: 1200, height: 800 });
        await page.goto("/");
        await expect(
            page.getByRole("heading", { name: "Control" }),
        ).toBeVisible({
            timeout: 15_000,
        });

        // Browser-only layout fixture: never calls/mutates the real engine.
        await page.evaluate(async () => {
            const storeModules = [
                "/src/lib/stores/engine.ts",
                "/src/lib/stores/dashboard.ts",
                "/src/lib/stores/user-store.ts",
            ];
            const [{ engineStore }, { dashboardStore }, { userStore }] =
                await Promise.all(
                    storeModules.map((modulePath) => {
                        // HMR appends ?t=...; a bare import would create a second
                        // store instance and leave the actual Control view offline.
                        const loaded = performance
                            .getEntriesByType("resource")
                            .map((entry) => new URL(entry.name))
                            .filter((url) => url.pathname === modulePath)
                            .at(-1);
                        return import(
                            /* @vite-ignore */ loaded
                                ? loaded.pathname + loaded.search
                                : modulePath
                        );
                    }),
                );
            userStore.accountInfoLoaded = true;
            userStore.tosAccepted = true;
            dashboardStore.loadError = false;
            dashboardStore.isLoading = false;
            dashboardStore.activeBlocksCount = 7;
            dashboardStore.totalBlocksCount = 7;
            dashboardStore.blockedAttempts = 12;
            dashboardStore.engineEnabled = true;
            dashboardStore.resistanceStatus = "operational";
            dashboardStore.networkBlockSnapshots = Array.from(
                { length: 7 },
                (_, index) => ({
                    block: {
                        id: `test-${index}`,
                        name: `Policy ${index}`,
                        isActive: true,
                        enabled: true,
                        isLocked: index === 0,
                        scheduleMode: index === 0 ? "scheduled" : "always",
                        lockState: {
                            state: index === 0 ? "active" : "inactive",
                        },
                    },
                    scheduleEntries:
                        index === 0
                            ? [
                                  {
                                      startTime: "06:00",
                                      endTime: "22:00",
                                      sunday: true,
                                      monday: true,
                                      tuesday: true,
                                      wednesday: true,
                                      thursday: true,
                                      friday: true,
                                      saturday: true,
                                  },
                              ]
                            : [],
                    sitePackConnectionCount: 1,
                    userRulesCount: 2,
                }),
            ) as typeof dashboardStore.networkBlockSnapshots;
            engineStore.isAlive = true;
        });

        // The browser fixture has no onboarding state from the native app.
        // Dismiss its welcome dialog so visual checks inspect the actual board.
        const skipSetup = page.getByRole("button", { name: "Skip setup" });
        if (await skipSetup.isVisible()) await skipSetup.click();

        const board = page.locator(".control-dashboard");
        await expect(board).toBeVisible();
        await expect(board.locator(".status-band")).toBeVisible();
        await expect(board.locator(".inline-metric")).toHaveCount(4);
        await expect(board.getByTestId("control-today-coverage")).toBeVisible();
        await expect(board.getByTestId("control-metrics-panel")).toBeVisible();
        await expect(board.locator(".enforcement-row")).toHaveCount(6);
        await expect(board.locator(".preview-footer")).toBeVisible();
        await expect(board.locator(".sealed-note")).toHaveCount(1);
        await expect(board.locator(".upcoming-list li")).toHaveCount(4);
        await expect(
            board.getByRole("heading", { name: "Upcoming schedule" }),
        ).toBeVisible();
        await expect(
            board.getByRole("link", { name: /Resistance/ }),
        ).toBeVisible();
        await expect(
            board.getByRole("heading", {
                name: "What does locking a block do?",
            }),
        ).toHaveCount(0);

        for (const width of [1600, 1200, 800, 580, 400, 320]) {
            await page.setViewportSize({ width, height: 800 });
            const measurements = await board.evaluate((element) => {
                const grid = element.querySelector(".dashboard-grid")!;
                const pageLayout = element.closest(".page-layout")!;
                return {
                    layoutWidth: pageLayout.getBoundingClientRect().width,
                    columnCount:
                        getComputedStyle(grid).gridTemplateColumns.split(" ")
                            .length,
                    scrollWidth: element.scrollWidth,
                    clientWidth: element.clientWidth,
                };
            });
            expect(measurements.layoutWidth).toBeLessThanOrEqual(1280);
            expect(measurements.scrollWidth).toBeLessThanOrEqual(
                measurements.clientWidth + 1,
            );
            expect(measurements.columnCount).toBe(width >= 1200 ? 2 : 1);
            if (width === 1200 || width === 580) {
                await page.screenshot({
                    path: `test-results/ui-audit/control-populated-${width}.png`,
                    fullPage: true,
                });
            }
        }
    });

    test("Control keeps policies, local activity charts, and Resistance aligned with a single active block", async ({
        page,
    }) => {
        await page.goto("/");
        const board = page.locator(".control-dashboard");
        await expect(board).toBeVisible();
        for (const scheduled of [false, true]) {
            await page.evaluate(async (scheduled) => {
                const modulePath = "/src/lib/stores/dashboard.ts";
                const loaded = performance.getEntriesByType("resource")
                    .map(entry => new URL(entry.name))
                    .filter(url => url.pathname === modulePath).at(-1);
                const { dashboardStore } = await import(
                    /* @vite-ignore */ loaded ? loaded.pathname + loaded.search : modulePath
                );
                dashboardStore.networkBlockSnapshots = [{
                    block: {
                        id: "single-policy", name: "Social platforms",
                        isActive: true, enabled: true, isLocked: false,
                        scheduleMode: scheduled ? "scheduled" : "always",
                        lockState: { state: "inactive" },
                    },
                    scheduleEntries: scheduled ? [{
                        startTime: "06:00", endTime: "22:00",
                        sunday: true, monday: true, tuesday: true, wednesday: true,
                        thursday: true, friday: true, saturday: true,
                    }] : [],
                    sitePackConnectionCount: 1, userRulesCount: 0,
                }];
                dashboardStore.totalBlocksCount = 1;
                dashboardStore.activeBlocksCount = 1;
            }, scheduled);
            await expect(board.locator(".enforcement-row")).toHaveCount(1);
            if (scheduled) {
                await expect(board.locator(".upcoming-list li")).toHaveCount(4);
            } else {
                await expect(board.locator(".commitments-panel")).toBeVisible();
            }
            for (const width of [1600, 1200, 800, 400, 320]) {
                await page.setViewportSize({ width, height: 800 });
                const layout = await board.evaluate(node => {
                    const active = node.querySelector(".active-panel")!.getBoundingClientRect();
                    const metrics = node.querySelector(".metrics-panel")!.getBoundingClientRect();
                    const resistance = node.querySelector(".resistance-strip")!.getBoundingClientRect();
                    return {
                        metricsGap: metrics.top - active.bottom,
                        metricsOffset: Math.abs(metrics.left - active.left),
                        metricsWidthDiff: Math.abs(metrics.width - active.width),
                        topAlignDiff: Math.abs(resistance.top - active.top),
                        sideBySide: resistance.left >= active.right - 1,
                        stackedBelow: resistance.top >= metrics.bottom - 1,
                        overflow: node.scrollWidth > node.clientWidth + 1,
                    };
                });
                expect(layout.metricsGap).toBeGreaterThanOrEqual(13);
                expect(layout.metricsGap).toBeLessThanOrEqual(15);
                expect(layout.metricsOffset).toBeLessThanOrEqual(1);
                expect(layout.metricsWidthDiff).toBeLessThanOrEqual(1);
                if (width >= 1200) {
                    expect(layout.sideBySide).toBe(true);
                    expect(layout.topAlignDiff).toBeLessThanOrEqual(1);
                } else {
                    expect(layout.stackedBelow).toBe(true);
                }
                expect(layout.overflow).toBe(false);
                if (width === 1200 || width === 400) {
                    await page.screenshot({
                        path: `test-results/ui-audit/control-single-${scheduled}-${width}.png`,
                        fullPage: true,
                    });
                }
            }
        }

        // Capture metrics panel screenshots in both light and dark modes (including tabs).
        await page.setViewportSize({ width: 1200, height: 900 });
        const metricsPanel = board.getByTestId("control-metrics-panel");
        await metricsPanel.scrollIntoViewIfNeeded();
        for (const dark of [false, true]) {
            await page.evaluate(
                (value) => document.documentElement.classList.toggle("dark", value),
                dark,
            );
            await expect(metricsPanel).toHaveCSS(
                "background-color",
                dark ? "rgb(32, 45, 69)" : "rgb(249, 248, 244)",
            );
            await metricsPanel.getByRole("tab", { name: "14 days" }).click();
            await page.screenshot({
                path: `test-results/ui-audit/control-metrics-14d-${dark ? "dark" : "light"}.png`,
            });
            await metricsPanel.getByRole("tab", { name: "By hour" }).click();
            await page.screenshot({
                path: `test-results/ui-audit/control-metrics-hour-${dark ? "dark" : "light"}.png`,
            });
            await metricsPanel.getByRole("tab", { name: "By block" }).click();
            await page.screenshot({
                path: `test-results/ui-audit/control-metrics-block-${dark ? "dark" : "light"}.png`,
            });
        }
        await page.evaluate(() => document.documentElement.classList.remove("dark"));
    });

    test("Control shows a direct create action without extra panels when empty", async ({
        page,
    }) => {
        await page.setViewportSize({ width: 900, height: 700 });
        await page.goto("/");

        // Wait for the initial browser snapshot before replacing its data.
        await expect(page.locator(".control-dashboard .enforcement-row")).toHaveCount(3);

        // Only simulate the browser's reactive UI stores. No engine IPC is used.
        await page.evaluate(async () => {
            const storeModules = [
                "/src/lib/stores/engine.ts",
                "/src/lib/stores/dashboard.ts",
                "/src/lib/stores/user-store.ts",
            ];
            const [{ engineStore }, { dashboardStore }, { userStore }] =
                await Promise.all(
                    storeModules.map((modulePath) => {
                        const loaded = performance
                            .getEntriesByType("resource")
                            .map((entry) => new URL(entry.name))
                            .filter((url) => url.pathname === modulePath)
                            .at(-1);
                        return import(
                            /* @vite-ignore */ loaded
                                ? loaded.pathname + loaded.search
                                : modulePath
                        );
                    }),
                );
            userStore.accountInfoLoaded = true;
            userStore.tosAccepted = true;
            dashboardStore.loadError = false;
            dashboardStore.isLoading = false;
            dashboardStore.totalBlocksCount = 0;
            dashboardStore.networkBlockSnapshots = [];
            dashboardStore.blockedAttempts = 0;
            engineStore.isAlive = true;
        });

        const skipSetup = page.getByRole("button", { name: "Skip setup" });
        if (await skipSetup.isVisible()) await skipSetup.click();

        const board = page.locator(".control-dashboard");
        await expect(board.locator(".status-band")).toBeVisible();
        await expect(board.locator(".enforcement-row")).toHaveCount(0);
        await expect(board.locator(".resistance-strip")).toBeVisible();
        await expect(
            board.getByRole("link", { name: "Create Block" }),
        ).toHaveAttribute("href", /\/network-blocks\/editor/);
        await expect(
            board.getByRole("heading", {
                name: "What does locking a block do?",
            }),
        ).toHaveCount(0);

        const dimensions = await board.evaluate((node) => ({
            scrollWidth: node.scrollWidth,
            clientWidth: node.clientWidth,
        }));
        expect(dimensions.scrollWidth).toBeLessThanOrEqual(
            dimensions.clientWidth + 1,
        );
        await page.screenshot({
            path: "test-results/ui-audit/control-empty.png",
            fullPage: true,
        });
    });
});

test("official Pro packs remain identifiable for Free and Pro accounts", async ({
    page,
}) => {
    await page.goto("/site-packs");
    await page.evaluate(async () => {
        const svelteModule = new URL(
            "/src/test-fixture-runtime.ts",
            location.origin,
        ).pathname;
        const [{ mount }, { default: SitePackRow }] = await Promise.all([
            import(/* @vite-ignore */ svelteModule),
            import(
                /* @vite-ignore */ "/src/lib/components/ace/domain/SitePackRow.tsx"
            ),
        ]);
        const row = {
            id: "server-managed-uuid",
            name: "Gaming Websites — Pro",
            description: "Official gaming category",
            icon: "gaming",
            isRemote: true,
            isSynced: true,
            isBundled: false,
            isLocked: false,
            entriesCount: 2345,
            requiresPro: true,
            lastUpdatedAt: null,
            version: "2026.11.1",
        };
        for (const isPro of [false, true]) {
            const fixture = document.createElement("div");
            fixture.dataset.testid = isPro ? "pro-pack" : "free-pack";
            document.body.append(fixture);
            mount(SitePackRow, {
                target: fixture,
                props: {
                    pack: row,
                    isPro,
                    subtitle: "Curated by Ace",
                    onSelect: () => {},
                },
            });
        }
    });
    await expect(page.locator('[data-testid="free-pack"]')).toContainText(
        "Pro required",
    );
    await expect(page.locator('[data-testid="pro-pack"]')).toContainText(
        "2,345 sites",
    );
});

test("Resistance logos use the bundled brand colors", async ({ page }) => {
    await page.goto("/getting-started");
    await page.evaluate(async () => {
        const svelteModule = new URL(
            "/src/test-fixture-runtime.ts",
            location.origin,
        ).pathname;
        const [{ mount }, { default: ScriptSections }] = await Promise.all([
            import(/* @vite-ignore */ svelteModule),
            import(
                /* @vite-ignore */ "/src/routes/resistance-mode/_components/ScriptSections.tsx"
            ),
        ]);
        const fixture = document.createElement("div");
        fixture.dataset.testid = "script-brands";
        document.body.append(fixture);
        mount(ScriptSections, {
            target: fixture,
            props: {
                scripts: [
                    {
                        id: "1",
                        name: "Reduce shorts",
                        domain: "youtube.com",
                        description: "",
                        isEnabled: true,
                    },
                    {
                        id: "2",
                        name: "Quiet feed",
                        domain: "reddit.com",
                        description: "",
                        isEnabled: true,
                    },
                ],
                settings: null,
                engineOnline: true,
                isPro: true,
                locked: false,
                onToggleScript: () => {},
                onToggleDomain: () => {},
                onSync: () => {},
            },
        });
    });
    await page.getByTestId("rm-category-disclosure-feeds").click();
    await expect(page.locator('[data-site-brand-icon="FF0000"]')).toBeVisible();
    await expect(page.locator('[data-site-brand-icon="FF4500"]')).toBeVisible();
    await expect(page.locator('[data-site-brand-icon="FF0000"]')).toHaveCSS(
        "color",
        "rgb(255, 0, 0)",
    );
    await expect(page.locator('[data-site-brand-icon="FF0000"] svg')).toHaveCSS(
        "fill",
        "rgb(255, 0, 0)",
    );
});

test("Free users can inspect Pro Resistance interventions without changing them", async ({
    page,
}) => {
    await page.goto("/getting-started");
    await page.evaluate(async () => {
        const svelteModule = new URL(
            "/src/test-fixture-runtime.ts",
            location.origin,
        ).pathname;
        const [{ mount }, { default: ScriptSections }] = await Promise.all([
            import(/* @vite-ignore */ svelteModule),
            import(
                /* @vite-ignore */ "/src/routes/resistance-mode/_components/ScriptSections.tsx"
            ),
        ]);
        const host = document.createElement("div");
        document.body.append(host);
        mount(ScriptSections, {
            target: host,
            props: {
                scripts: [
                    {
                        id: "youtube_hide_feed",
                        domain: "youtube.com",
                        name: "Hide feed",
                        description: "Hide recommended videos",
                        isEnabled: true,
                        requiresPro: true,
                    },
                ],
                settings: { enabled: true, enforcementStatus: "operational" },
                engineOnline: true,
                isPro: false,
                locked: false,
                onToggleScript: () => {
                    throw new Error("Free toggles must not mutate");
                },
                onToggleGroup: () => {
                    throw new Error("Free bulk toggles must not mutate");
                },
                onSync: () => {},
            },
        });
    });
    await expect(
        page.locator('[data-testid="rm-category-feeds"]'),
    ).toBeVisible();
    await page.getByTestId("rm-category-disclosure-feeds").click();
    await page
        .getByRole("button", { name: "Show interventions for youtube.com" })
        .click();
    await expect(
        page.locator('[data-testid="rm-script-switch"]'),
    ).toHaveCount(0);
    await expect(page.locator(".rm-script-upgrade")).toHaveAccessibleName("Upgrade to Pro");
});

test("Create Custom List keeps pending sources and hides technical options by default", async ({ page }) => {
    await page.setViewportSize({ width: 800, height: 600 });
    await page.goto("/site-packs");
    await page.evaluate(async () => {
        const { mount } = await import(/* @vite-ignore */ "/src/test-fixture-runtime.ts");
        const { default: ImportPackModal } = await import(/* @vite-ignore */ "/src/routes/site-packs/_ImportPackModal.tsx");
        const host = document.createElement("div");
        document.body.append(host);
        mount(ImportPackModal, { target: host, props: { open: true } });
    });
    const dialog = page.getByRole("dialog", { name: "Create Custom List" });
    await expect(dialog).toBeVisible();
    const create = dialog.getByRole("button", { name: "Create List", exact: true });
    const name = dialog.getByRole("textbox", { name: "List Name" });
    await expect(name).toBeFocused();
    await expect(create).toBeDisabled();
    await expect(dialog.getByLabel("List Format")).toBeHidden();
    await expect(dialog.getByRole("button", { name: "Import a file" })).toBeVisible();
    await name.fill("Focus websites");
    await expect(create).toBeDisabled();
    const websites = dialog.getByRole("textbox", { name: "Websites", exact: true });
    await websites.fill("example.com\nexample.org");
    await expect(create).toBeEnabled();
    await dialog.getByRole("button", { name: "Use online list" }).click();
    await dialog.getByRole("textbox", { name: "Source URL" }).fill("not a URL");
    await dialog.getByRole("button", { name: "Enter websites" }).click();
    await expect(websites).toHaveValue("example.com\nexample.org");
    await create.click();
    await expect(dialog.getByRole("alert")).toContainText("Enter a valid");
    await expect(dialog.getByRole("textbox", { name: "Source URL" })).toHaveValue("not a URL");
    await dialog.getByRole("textbox", { name: "Source URL" }).fill("https://example.net/list.txt");
    await dialog.getByRole("button", { name: "Add to list" }).click();
    await dialog.getByRole("button", { name: "Enter websites" }).click();
    await expect(websites).toHaveValue("example.com\nexample.org");
    await dialog.getByRole("button", { name: "Add to list" }).click();
    await expect(dialog.getByText("2 sources", { exact: true })).toBeVisible();
    await dialog.getByText("Advanced options", { exact: true }).click();
    await expect(dialog.getByLabel("List Format")).toHaveValue("auto");
    await expect(dialog.getByLabel("List Description")).toBeVisible();
    await create.focus();
    await page.keyboard.press("Tab");
    await expect(dialog.getByRole("button", { name: "Close", exact: true })).toBeFocused();
});

test("Custom List icon picker stays inside the window and above dialog footer", async ({
    page,
}) => {
    await page.setViewportSize({ width: 880, height: 720 });
    await page.goto("/site-packs");
    await page.evaluate(async () => {
        const runtime = new URL("/src/test-fixture-runtime.ts", location.origin)
            .pathname;
        const [{ mount }, { default: ImportPackModal }] = await Promise.all([
            import(/* @vite-ignore */ runtime),
            import(
                /* @vite-ignore */ "/src/routes/site-packs/_ImportPackModal.tsx"
            ),
        ]);
        const host = document.createElement("div");
        document.body.append(host);
        mount(ImportPackModal, { target: host, props: { open: true } });
    });
    const dialog = page.getByRole("dialog").first();
    await expect(dialog).toBeVisible();
    await dialog.getByText("Advanced options", { exact: true }).click();
    await dialog.getByRole("button", { name: "Choose icon" }).click();
    const iconPanel = page.locator('[data-slot="popover-content"]');
    await expect(iconPanel).toBeVisible();

    const desktop = await iconPanel.evaluate((el) => {
        const box = el.getBoundingClientRect();
        const trigger = document
            .querySelector('button[aria-label="Choose icon"]')!
            .getBoundingClientRect();
        return {
            left: box.left,
            right: box.right,
            top: box.top,
            bottom: box.bottom,
            triggerLeft: trigger.left,
            width: innerWidth,
            height: innerHeight,
        };
    });
    expect(desktop.left).toBeGreaterThanOrEqual(10);
    expect(desktop.right).toBeLessThanOrEqual(desktop.width - 10);
    expect(desktop.top).toBeGreaterThanOrEqual(10);
    expect(desktop.bottom).toBeLessThanOrEqual(desktop.height - 10);
    expect(desktop.right).toBeLessThan(desktop.triggerLeft);
    await page.screenshot({
        path: "test-results/ui-audit/32-picker-fixed-desktop.png",
    });

    await page.setViewportSize({ width: 430, height: 680 });
    await expect(iconPanel).toBeVisible();
    const compact = await iconPanel.evaluate((el) => {
        const box = el.getBoundingClientRect();
        return {
            left: box.left,
            right: box.right,
            top: box.top,
            bottom: box.bottom,
            width: innerWidth,
            height: innerHeight,
        };
    });
    expect(compact.left).toBeGreaterThanOrEqual(10);
    expect(compact.right).toBeLessThanOrEqual(compact.width - 10);
    expect(compact.top).toBeGreaterThanOrEqual(10);
    expect(compact.bottom).toBeLessThanOrEqual(compact.height - 10);
    await page.screenshot({
        path: "test-results/ui-audit/33-picker-fixed-compact.png",
    });
});

test("Lock setup explains each mode and rejects an unscheduled or undated hard lock", async ({
    page,
}) => {
    await page.setViewportSize({ width: 840, height: 720 });
    await page.goto("/network-blocks");
    // A local Svelte component fixture; no privileged engine request is sent.
    await page.evaluate(async () => {
        const runtime = new URL("/src/test-fixture-runtime.ts", location.origin)
            .pathname;
        const [{ mount }, { default: LockModal }] = await Promise.all([
            import(/* @vite-ignore */ runtime),
            import(
                /* @vite-ignore */ "/src/routes/network-blocks/_components/_LockModal.tsx"
            ),
        ]);
        const fixture = document.createElement("div");
        document.body.append(fixture);
        mount(LockModal, {
            target: fixture,
            props: {
                open: true,
                onEditSchedule: (selected: { name: string }) => {
                    document.documentElement.dataset.lockScheduleRequested =
                        selected.name;
                },
                block: {
                    id: "lock-fixture",
                    name: "Focus",
                    enabled: true,
                    isActive: true,
                    isLocked: false,
                    lockState: { state: "inactive" },
                    schedules: [],
                },
            },
        });
    });
    const dialog = page.getByRole("dialog");
    await expect(
        dialog.getByRole("heading", { name: "Protect this Network Block" }),
    ).toBeVisible();
    await expect(
        dialog.getByRole("button", { name: /Reflection lock/ }),
    ).toHaveAttribute("aria-pressed", "true");
    await dialog
        .getByRole("button", { name: /During scheduled hours/ })
        .click();
    await expect(dialog.getByRole("alert")).toContainText("Add a schedule");
    await expect(
        dialog.getByRole("button", { name: "Review lock" }),
    ).toBeDisabled();
    await dialog.getByRole("button", { name: "Edit block schedule" }).click();
    await expect(page.locator("html")).toHaveAttribute(
        "data-lock-schedule-requested",
        "Focus",
    );
    await dialog.getByRole("button", { name: /Until a date and time/ }).click();
    await page.mouse.move(1, 1);
    for (const dark of [false, true]) {
        await page.evaluate((value) => document.documentElement.classList.toggle("dark", value), dark);
        await expect(dialog).toHaveCSS("background-color", dark ? "rgb(43, 57, 82)" : "rgb(253, 251, 247)");
        await expect(dialog.locator("header")).toHaveCSS("background-color", dark ? "rgb(38, 52, 76)" : "rgb(240, 239, 233)");
        await expect(dialog.getByRole("button", { name: /Until a date and time/ })).toHaveCSS("background-color", dark ? "rgb(57, 75, 102)" : "rgb(225, 227, 222)");
        await expect(dialog.locator('input[type="date"]')).toHaveCSS("background-color", dark ? "rgb(57, 75, 102)" : "rgb(225, 227, 222)");
        await expect(dialog.locator("..")).toHaveCSS("background-color", dark ? "rgba(8, 12, 22, 0.65)" : "rgba(20, 29, 50, 0.55)");
        await page.screenshot({ path: `test-results/lock-midnight-porcelain-${dark ? "dark" : "light"}.png` });
    }

    await expect(dialog.getByRole("alert")).toContainText(
        "Choose a date and time",
    );
    await expect(
        dialog.getByRole("button", { name: "Review lock" }),
    ).toBeDisabled();
    await dialog.getByRole("button", { name: /Reflection lock/ }).click();
    await expect(
        dialog.getByRole("button", { name: "Enable reflection lock" }),
    ).toBeEnabled();
});

test("Reviewing a scheduled lock only offers removal outside active hours", async ({
    page,
}) => {
    await page.goto("/network-blocks");
    await page.evaluate(async () => {
        const runtime = new URL("/src/test-fixture-runtime.ts", location.origin)
            .pathname;
        const [{ mount }, { default: LockModal }] = await Promise.all([
            import(/* @vite-ignore */ runtime),
            import(
                /* @vite-ignore */ "/src/routes/network-blocks/_components/_LockModal.tsx"
            ),
        ]);
        mount(LockModal, {
            target: document.body,
            props: {
                open: true,
                block: {
                    id: "lock-fixture",
                    name: "Work hours",
                    enabled: true,
                    isActive: false,
                    isLocked: false,
                    lockState: { state: "active_during_schedule" },
                    schedules: [
                        { monday: true, startTime: "09:00", endTime: "17:00" },
                    ],
                },
            },
        });
    });
    const dialog = page.getByRole("dialog");
    await expect(
        dialog.getByRole("heading", { name: "Review protection" }),
    ).toBeVisible();
    await dialog.getByRole("button", { name: "Remove scheduled lock" }).click();
    await expect(
        dialog.getByText("The scheduled lock will be removed.", {
            exact: false,
        }),
    ).toBeVisible();
    await dialog
        .getByRole("button", { name: "Remove scheduled lock" })
        .last()
        .click();
    await expect(
        dialog.getByText("Remove the scheduled lock?", { exact: false }),
    ).toBeVisible();
    await expect(
        dialog.getByRole("button", { name: "Confirm removal" }),
    ).toBeVisible();
});

test("An expired time lock offers explicit removal", async ({ page }) => {
    await page.goto("/network-blocks");
    await page.evaluate(async () => {
        const runtime = new URL("/src/test-fixture-runtime.ts", location.origin)
            .pathname;
        const [{ mount }, { default: LockModal }] = await Promise.all([
            import(/* @vite-ignore */ runtime),
            import(
                /* @vite-ignore */ "/src/routes/network-blocks/_components/_LockModal.tsx"
            ),
        ]);
        mount(LockModal, {
            target: document.body,
            props: {
                open: true,
                block: {
                    id: "expired-lock-fixture",
                    name: "Focus",
                    enabled: true,
                    isActive: false,
                    isLocked: false,
                    lockState: {
                        state: "active_until_lock_end",
                        end: "2025-01-01T12:00:00",
                    },
                    schedules: [],
                },
            },
        });
    });
    const dialog = page.getByRole("dialog");
    await expect(dialog.getByText(/Expired on/)).toBeVisible();
    await dialog.getByRole("button", { name: "Remove expired lock" }).click();
    await expect(
        dialog.getByText(/expired time lock will be removed/),
    ).toBeVisible();
    await dialog
        .getByRole("button", { name: "Remove expired lock" })
        .last()
        .click();
    await expect(
        dialog.getByRole("button", { name: "Confirm removal" }),
    ).toBeVisible();
});

test("An active scheduled lock cannot be removed from its review modal", async ({
    page,
}) => {
    await page.goto("/network-blocks");
    await page.evaluate(async () => {
        const runtime = new URL("/src/test-fixture-runtime.ts", location.origin)
            .pathname;
        const [{ mount }, { default: LockModal }] = await Promise.all([
            import(/* @vite-ignore */ runtime),
            import(
                /* @vite-ignore */ "/src/routes/network-blocks/_components/_LockModal.tsx"
            ),
        ]);
        mount(LockModal, {
            target: document.body,
            props: {
                open: true,
                block: {
                    id: "active-lock-fixture",
                    name: "Work hours",
                    enabled: true,
                    isActive: true,
                    isLocked: true,
                    lockState: { state: "active_during_schedule" },
                    schedules: [
                        { monday: true, startTime: "09:00", endTime: "17:00" },
                    ],
                },
            },
        });
    });
    const dialog = page.getByRole("dialog");
    await expect(
        dialog.getByRole("heading", { name: "Review protection" }),
    ).toBeVisible();
    await expect(
        dialog.getByText(
            "Changes are restricted during the current scheduled period.",
        ),
    ).toBeVisible();
    await expect(
        dialog.getByRole("button", { name: "Remove scheduled lock" }),
    ).toHaveCount(0);
    await expect(
        dialog.getByRole("button", { name: "Close" }).first(),
    ).toBeVisible();
});

for (const isPro of [false, true]) {
    test(`Categories list shows one aligned row per family (${isPro ? "Pro" : "Free"})`, async ({ page }) => {
        await page.setViewportSize({ width: 1180, height: 840 });
        await page.addInitScript((pro) => {
            const base = { description: "", icon: null, isRemote: true, isSynced: false, entriesCount: 0, isBundled: false, isLocked: false };
            const sitePacks = [
                { ...base, id: "pack-adult-free", name: "Adult Websites — Free", requiresPro: false },
                { ...base, id: "pack-adult-pro", name: "Adult Websites — Pro", requiresPro: true },
                { ...base, id: "pack-gambling-free", name: "Gambling Websites — Free", requiresPro: false },
                { ...base, id: "pack-gambling-pro", name: "Gambling Websites — Pro", requiresPro: true },
                { ...base, id: "pack-ai-tools-pro", name: "AI Tools Websites — Pro", requiresPro: true },
            ];
            localStorage.setItem("ace:onboarding:v1", JSON.stringify({ wizardCompleted: true, tourCompleted: true }));
            Object.assign(window, {
                isTauri: true,
                __TAURI_INTERNALS__: {
                    invoke: async (cmd: string, args: { op?: string }) => {
                        if (cmd === "system_locale") return "en-US";
                        if (cmd === "engine_call") {
                            if (args?.op === "getAllSitePacks") return { sitePacks };
                            if (args?.op === "getDashboardSnapshot") return { blockedAttempts: 0, blocks: [], resistanceModeSettings: null };
                            if (args?.op === "getAccountInfo" || args?.op === "refreshAccount") return { isConnected: pro, isPro: pro, tosAccepted: true };
                            if (args?.op === "ping" || args?.op === "triggerContentUpdate") return null;
                        }
                        throw new Error("Unsupported fixture operation");
                    },
                    transformCallback: () => 1, unregisterCallback: () => {},
                },
            });
        }, isPro);
        await page.goto("/site-packs");
        const familyRows = page.getByTestId("site-pack-family");
        await expect(familyRows).toHaveCount(3);
        await expect(familyRows.nth(0)).toHaveAttribute("aria-label", "Adult Content");
        await expect(familyRows.nth(1)).toHaveAttribute("aria-label", "Gambling");
        await expect(familyRows.nth(2)).toHaveAttribute("aria-label", "AI Tools");
        const adult = familyRows.filter({ hasText: "Adult Content" });
        const row = adult.getByTestId("site-pack-row");
        await expect(row).toHaveCount(1);
        await expect(row.getByTestId("site-pack-row-icon")).toHaveCount(1);
        if (isPro) {
            await expect(row.getByTestId("site-pack-row-coverage")).toContainText("153,512 sites with Free");
            await expect(row.getByTestId("site-pack-tier-comparison")).toHaveCount(0);
        } else {
            await expect(row.getByTestId("site-pack-tier-comparison")).toHaveText("2,644,357 sites with Pro");
        }
        await expect(row.getByTestId("site-pack-row-coverage")).toContainText(isPro ? "2,644,357 sites" : "153,512 sites");
        await expect(page.getByTestId("category-family-options")).toHaveCount(0);
        await page.screenshot({ path: `test-results/categories-${isPro ? "pro" : "free"}-desktop.png` });
        await page.setViewportSize({ width: 390, height: 750 });
        await page.screenshot({ path: `test-results/categories-${isPro ? "pro" : "free"}-mobile.png` });
        expect(await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)).toBeLessThanOrEqual(1);
    });
}

test("Pro upgrade CTA is amber and feature gates stay neutral in both themes", async ({ page }) => {
    await page.goto("/settings");
    await page.evaluate(async () => {
        const [{ mount }, { default: UpgradeToProButton }, { default: ProGatedButton }] = await Promise.all([
            import(/* @vite-ignore */ "/src/test-fixture-runtime.ts"),
            import(/* @vite-ignore */ "/src/lib/components/UpgradeToProButton.tsx"),
            import(/* @vite-ignore */ "/src/lib/components/ProGatedButton.tsx"),
        ]);
        const fixture = document.createElement("div");
        fixture.dataset.testid = "upgrade-palette-fixture";
        fixture.style.cssText = "position:fixed;inset:auto 20px 20px 20px;z-index:200;display:flex;gap:12px;background:var(--card);padding:20px";
        document.body.append(fixture);
        const direct = document.createElement("div");
        const feature = document.createElement("div");
        fixture.append(direct, feature);
        mount(UpgradeToProButton, { target: direct, props: {} });
        mount(ProGatedButton, { target: feature, props: { label: "Import Custom List", isPro: false } });
        Object.assign(window, { __openedAccountUrl: null });
        window.open = ((url: string | URL | undefined) => {
            Object.assign(window, { __openedAccountUrl: String(url) });
            return null;
        }) as typeof window.open;
    });
    const fixture = page.getByTestId("upgrade-palette-fixture");
    const upgrade = fixture.getByRole("button", { name: "Upgrade to Pro", exact: true });
    const gated = fixture.getByRole("button", { name: /Import Custom List/ });
    for (const dark of [false, true]) {
        await page.evaluate((value) => document.documentElement.classList.toggle("dark", value), dark);
        await expect(upgrade).toHaveCSS("background-color", "rgb(255, 176, 0)");
        await expect(upgrade).toHaveCSS("color", "rgb(20, 29, 50)");
        await expect(upgrade.locator("svg.lucide-crown")).toBeVisible();
        await expect(gated).toHaveCSS("background-color", dark ? "rgb(32, 45, 69)" : "rgb(249, 248, 244)");
        await expect(gated.locator(".pro-flag")).toHaveCSS("color", dark ? "rgb(255, 197, 51)" : "rgb(154, 93, 0)");
        const marker = gated.locator(".pro-flag svg.lucide-crown");
        await expect(marker).toBeVisible();
        await expect(marker).toHaveCSS("background-color", "rgba(0, 0, 0, 0)");
        await expect(marker).toHaveCSS("color", dark ? "rgb(255, 197, 51)" : "rgb(154, 93, 0)");
        await page.screenshot({ path: `test-results/upgrade-palette-${dark ? "dark" : "light"}.png` });
    }
    await upgrade.click();
    expect(await page.evaluate(() => (window as any).__openedAccountUrl)).toMatch(/\/get-pro$/);
    await page.evaluate(() => Object.assign(window, { __openedAccountUrl: null }));
    await gated.click();
    expect(await page.evaluate(() => (window as any).__openedAccountUrl)).toMatch(/\/get-pro$/);
});
