import { reactiveFields } from "$lib/stores/reactive-fields";
import * as m from "$lib/paraglide/messages.js";
import { getLocale } from "$lib/paraglide/runtime";
import { userStore } from "$lib/stores/user-store";
import {
    exportBackup,
    importBackup,
    importBackupFromCloud,
    exportBackupToCloud,
} from "$lib/engine-client";
import * as AlertDialog from "$lib/components/ui/alert-dialog/solid";
import {
    Database,
    CloudUpload,
    RefreshCw,
    FileUp,
    FileDown,
    Save,
    History,
    ShieldAlert,
    Cloud,
} from "@lucide/solid";
import { toast } from "solid-sonner";
import UpgradeToProButton from "$lib/components/UpgradeToProButton";
import { save, open } from "@tauri-apps/plugin-dialog";
import { writeTextFile, readTextFile } from "@tauri-apps/plugin-fs";
import "./_BackupSection.css";
export default function BackupSection() {
    const state = {
        isExporting: false,
        isImporting: false,
        isCloudSyncing: false,
        isCloudRestoring: false,
        isImportConfirmOpen: false,
        lastSyncedDate: null as string | null,
        isCloudConfirmDialogOpen: false,
        cloudOperation: null as "upload" | "restore" | null,
        cloudError: null as string | null,
    };
    reactiveFields(state, [
        "isExporting",
        "isImporting",
        "isCloudSyncing",
        "isCloudRestoring",
        "isImportConfirmOpen",
        "lastSyncedDate",
        "isCloudConfirmDialogOpen",
        "cloudOperation",
        "cloudError",
    ]);
    async function handleExportLocal() {
        state.isExporting = true;
        const response = await exportBackup();

        if (response.error || !response.data) {
            console.error(response.error);
            toast.error(m.backup_export_failed());
            state.isExporting = false;
            return;
        }

        try {
            const path = await save({
                filters: [{ name: "Ace Backup", extensions: ["json"] }],
                defaultPath: `ace-backup-${new Date().toISOString().split("T")[0]}.json`,
            });

            if (path) {
                await writeTextFile(
                    path,
                    JSON.stringify(response.data, null, 2),
                );
                toast.success(m.backup_export_success());
            }
        } catch (error) {
            console.error(error);
            toast.error(m.backup_export_failed());
        } finally {
            state.isExporting = false;
        }
    }

    async function handleImportLocal() {
        state.isImporting = true;
        try {
            const path = await open({
                multiple: false,
                filters: [{ name: "Ace Backup", extensions: ["json"] }],
            });

            if (path && typeof path === "string") {
                const content = await readTextFile(path);
                const data = JSON.parse(content);
                const { error } = await importBackup({ body: data });

                if (error) {
                    console.error(error);
                    toast.error(m.backup_import_failed());
                } else {
                    toast.success(m.backup_import_success());
                }
            }
        } catch (error) {
            console.error(error);
            toast.error(m.backup_import_failed());
        } finally {
            state.isImporting = false;
            state.isImportConfirmOpen = false;
        }
    }

    function openCloudConfirmDialog(operation: "upload" | "restore") {
        if (!userStore.isPro || state.isCloudSyncing || state.isCloudRestoring)
            return;
        state.cloudError = null;
        state.cloudOperation = operation;
        state.isCloudConfirmDialogOpen = true;
    }

    function closeCloudConfirmDialog() {
        if (state.isCloudSyncing || state.isCloudRestoring) return;
        state.cloudError = null;
        state.cloudOperation = null;
        state.isCloudConfirmDialogOpen = false;
    }

    async function handleConfirmCloud(event: SubmitEvent) {
        event.preventDefault();
        if (
            !userStore.isPro ||
            !state.cloudOperation ||
            state.isCloudSyncing ||
            state.isCloudRestoring
        )
            return;

        const operation = state.cloudOperation;
        state.cloudError = null;
        if (operation === "upload") {
            state.isCloudSyncing = true;
        } else {
            state.isCloudRestoring = true;
        }

        try {
            const request =
                operation === "upload"
                    ? exportBackupToCloud()
                    : importBackupFromCloud();
            const { error } = await request;
            if (error) {
                state.cloudError = cloudErrorMessage(
                    error,
                    operation === "upload"
                        ? m.cloud_backup_failed()
                        : m.cloud_restore_failed(),
                );
            } else {
                if (operation === "upload") {
                    toast.success(m.cloud_backup_success());
                    state.lastSyncedDate = new Date().toLocaleString(
                        getLocale(),
                    );
                } else {
                    toast.success(m.cloud_restore_success());
                }
                state.cloudError = null;
                state.cloudOperation = null;
                state.isCloudConfirmDialogOpen = false;
            }
        } catch {
            // Do not log backup RPC error objects.
            state.cloudError =
                operation === "upload"
                    ? m.cloud_backup_failed()
                    : m.cloud_restore_failed();
        } finally {
            state.isCloudSyncing = false;
            state.isCloudRestoring = false;
        }
    }

    function cloudErrorMessage(
        error: unknown,
        fallbackMessage: string,
    ): string {
        const code =
            error && typeof error === "object"
                ? (error as Record<string, unknown>).code
                : undefined;

        if (code === "unauthorized" || code === "capability_required") {
            return m.cloud_backup_not_signed_in();
        }
        if (code === "forbidden" || code === "pro_plan_required") {
            return m.cloud_backup_needs_pro();
        }
        return fallbackMessage;
    }

    return (
        <>
            <section class="settings-section ace-settings-backup">
                <header>
                    <span class="section-mark" aria-hidden="true">
                        <Database size={16} />
                    </span>
                    <div>
                        <h2>{m.backup_and_restore()}</h2>
                        <p>{m.backup_and_restore_description()}</p>
                    </div>
                </header>

                <div class="backup-ledger">
                    <div class="backup-row">
                        <span class="row-mark" aria-hidden="true">
                            <Save size={17} />
                        </span>
                        <div class="row-copy">
                            <h3>{m.local_backup()}</h3>
                            <p>{m.local_backup_description()}</p>
                        </div>
                        <div class="row-actions">
                            <button
                                type="button"
                                onClick={handleExportLocal}
                                disabled={state.isExporting}
                            >
                                {state.isExporting ? (
                                    <>
                                        <RefreshCw
                                            class="spinner"
                                            size={15}
                                            aria-hidden="true"
                                        />
                                    </>
                                ) : (
                                    <>
                                        <FileUp size={15} aria-hidden="true" />
                                    </>
                                )}
                                {m.export()}
                            </button>
                            <button
                                type="button"
                                onClick={() =>
                                    (state.isImportConfirmOpen = true)
                                }
                                disabled={state.isImporting}
                            >
                                {state.isImporting ? (
                                    <>
                                        <RefreshCw
                                            class="spinner"
                                            size={15}
                                            aria-hidden="true"
                                        />
                                    </>
                                ) : (
                                    <>
                                        <FileDown
                                            size={15}
                                            aria-hidden="true"
                                        />
                                    </>
                                )}
                                {m.import()}
                            </button>
                        </div>
                    </div>

                    <div
                        class={
                            !userStore.isPro
                                ? "backup-row restricted"
                                : "backup-row"
                        }
                    >
                        <span class="row-mark" aria-hidden="true">
                            <Cloud size={17} />
                        </span>
                        <div class="row-copy">
                            <h3>{m.cloud_backup()}</h3>
                            <p>
                                {userStore.isPro
                                    ? m.cloud_backup_description()
                                    : m.cloud_backup_tagline()}
                            </p>
                            {userStore.isPro && state.lastSyncedDate ? (
                                <>
                                    <span class="last-sync">
                                        {m.last_backed_up({
                                            date: state.lastSyncedDate,
                                        })}
                                    </span>
                                </>
                            ) : null}
                        </div>
                        <div class="row-actions">
                            {userStore.isPro ? (
                                <>
                                    <button
                                        type="button"
                                        onClick={() =>
                                            openCloudConfirmDialog("upload")
                                        }
                                        disabled={
                                            state.isCloudSyncing ||
                                            state.isCloudRestoring
                                        }
                                    >
                                        {state.isCloudSyncing ? (
                                            <>
                                                <RefreshCw
                                                    class="spinner"
                                                    size={15}
                                                    aria-hidden="true"
                                                />
                                            </>
                                        ) : (
                                            <>
                                                <CloudUpload
                                                    size={15}
                                                    aria-hidden="true"
                                                />
                                            </>
                                        )}
                                        {m.upload_to_cloud()}
                                    </button>
                                    <button
                                        type="button"
                                        onClick={() =>
                                            openCloudConfirmDialog("restore")
                                        }
                                        disabled={
                                            state.isCloudSyncing ||
                                            state.isCloudRestoring
                                        }
                                    >
                                        {state.isCloudRestoring ? (
                                            <>
                                                <RefreshCw
                                                    class="spinner"
                                                    size={15}
                                                    aria-hidden="true"
                                                />
                                            </>
                                        ) : (
                                            <>
                                                <History
                                                    size={15}
                                                    aria-hidden="true"
                                                />
                                            </>
                                        )}
                                        {m.restore_from_cloud()}
                                    </button>
                                </>
                            ) : (
                                <>
                                    <UpgradeToProButton />
                                </>
                            )}
                        </div>
                    </div>
                </div>
            </section>

            <AlertDialog.Root
                open={state.isImportConfirmOpen}
                onOpenChange={(v: boolean) => {
                    if (!v && state.isImporting) return;
                    state.isImportConfirmOpen = v;
                }}
            >
                <AlertDialog.Content
                    size="sm"
                    tone="danger"
                    class="ace-settings-backup-dialog"
                    onEscapeKeyDown={(event: KeyboardEvent) => {
                        if (state.isImporting) event.preventDefault();
                    }}
                >
                    <AlertDialog.Header>
                        <div class="flex items-start gap-3">
                            <div class="import-warning shrink-0">
                                <ShieldAlert size={18} aria-hidden="true" />
                            </div>
                            <div class="flex min-w-0 flex-col gap-1">
                                <AlertDialog.Title>
                                    {m.import_backup_confirmation_title()}
                                </AlertDialog.Title>
                                <AlertDialog.Description>
                                    {m.import_backup_confirmation_description()}
                                </AlertDialog.Description>
                            </div>
                        </div>
                    </AlertDialog.Header>
                    <AlertDialog.Footer>
                        <AlertDialog.Cancel disabled={state.isImporting}>
                            {m.cancel()}
                        </AlertDialog.Cancel>
                        <AlertDialog.Action
                            variant="destructive"
                            onClick={(event) => {
                                event.preventDefault();
                                void handleImportLocal();
                            }}
                            disabled={state.isImporting}
                        >
                            {state.isImporting ? (
                                <>
                                    <RefreshCw
                                        class="spinner"
                                        size={15}
                                        aria-hidden="true"
                                    />
                                    {m.processing()}
                                </>
                            ) : (
                                <>
                                    <FileDown size={15} aria-hidden="true" />
                                    {m.confirm()}
                                </>
                            )}
                        </AlertDialog.Action>
                    </AlertDialog.Footer>
                </AlertDialog.Content>
            </AlertDialog.Root>

            <AlertDialog.Root
                open={state.isCloudConfirmDialogOpen}
                onOpenChange={(open: boolean) => {
                    state.isCloudConfirmDialogOpen = open;
                    if (!open) {
                        state.cloudError = null;
                        state.cloudOperation = null;
                    }
                }}
            >
                <AlertDialog.Content
                    size="sm"
                    tone={state.cloudOperation === "restore" ? "danger" : "default"}
                    class="ace-settings-backup-dialog"
                    onEscapeKeyDown={(event: KeyboardEvent) => {
                        if (state.isCloudSyncing || state.isCloudRestoring)
                            event.preventDefault();
                    }}
                >
                    <form
                        autocomplete="off"
                        onSubmit={handleConfirmCloud}
                        class="flex flex-col"
                    >
                        <AlertDialog.Header>
                            <AlertDialog.Title>
                                {state.cloudOperation === "upload"
                                    ? m.cloud_backup_confirm_upload_title()
                                    : m.cloud_backup_confirm_restore_title()}
                            </AlertDialog.Title>
                            <AlertDialog.Description>
                                {state.cloudOperation === "upload"
                                    ? m.cloud_backup_confirm_upload_description()
                                    : m.cloud_backup_confirm_restore_description()}
                            </AlertDialog.Description>
                        </AlertDialog.Header>
                        {state.cloudError ? (
                            <AlertDialog.Body>
                                <p class="text-destructive text-sm" role="alert">
                                    {state.cloudError}
                                </p>
                            </AlertDialog.Body>
                        ) : null}
                        <AlertDialog.Footer>
                            <AlertDialog.Cancel
                                type="button"
                                disabled={
                                    state.isCloudSyncing ||
                                    state.isCloudRestoring
                                }
                                onClick={closeCloudConfirmDialog}
                            >
                                {m.cancel()}
                            </AlertDialog.Cancel>
                            <button
                                class="cloud-confirm-submit"
                                type="submit"
                                disabled={
                                    state.isCloudSyncing ||
                                    state.isCloudRestoring
                                }
                            >
                                {state.isCloudSyncing ||
                                state.isCloudRestoring ? (
                                    <>
                                        <RefreshCw
                                            class="spinner"
                                            size={15}
                                            aria-hidden="true"
                                        />
                                        {m.processing()}
                                    </>
                                ) : state.cloudOperation === "upload" ? (
                                    <>
                                        <CloudUpload
                                            size={15}
                                            aria-hidden="true"
                                        />
                                        {m.upload_to_cloud()}
                                    </>
                                ) : (
                                    <>
                                        <History size={15} aria-hidden="true" />
                                        {m.restore_from_cloud()}
                                    </>
                                )}
                            </button>
                        </AlertDialog.Footer>
                    </form>
                </AlertDialog.Content>
            </AlertDialog.Root>
        </>
    );
}
