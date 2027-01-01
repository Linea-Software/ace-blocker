import { createEffect, createMemo, createSignal, onCleanup, Show } from "solid-js";
import { useLocation, useNavigate } from "@solidjs/router";
import * as m from "$lib/paraglide/messages.js";
import BlockEditor from "../_BlockEditor";
import { loadBlockEditor, type BlockEditorLoad } from "./_data";
import { engineStore } from "$lib/stores/engine";

export default function BlockEditorPage() {
    const navigate = useNavigate();
    const location = useLocation();
    const requestedId = createMemo(() =>
        new URLSearchParams(location.search).get("block"),
    );
    const section = createMemo(() =>
        new URLSearchParams(location.search).get("section"),
    );
    const [data, setData] = createSignal<BlockEditorLoad>({
        block: null,
        requestedId: null,
        engineOffline: false,
        loadError: false,
    });
    const [loading, setLoading] = createSignal(true);
    const returnToList = () => navigate("/network-blocks");

    // Solid Router keeps a matched component mounted when only search params
    // change. Every request carries its identity, and stale RPC responses must
    // never overwrite the draft for the currently selected block.
    let requestGeneration = 0;
    onCleanup(() => {
        ++requestGeneration;
    });
    async function refresh(id: string | null = requestedId()) {
        const generation = ++requestGeneration;
        setLoading(true);
        try {
            const loaded = await loadBlockEditor(id);
            if (generation !== requestGeneration) return;
            setData(loaded);
        } catch (error) {
            if (generation !== requestGeneration) return;
            console.error("Failed to load network block editor", error);
            setData({
                block: null,
                requestedId: id,
                engineOffline: false,
                loadError: true,
            });
        } finally {
            if (generation === requestGeneration) setLoading(false);
        }
    }

    createEffect(
        () => ({
            id: requestedId(),
            ready: engineStore.isReady,
        }),
        ({ id, ready }) => {
            // Engine initialization owns the initial reachability check.
            // Do not read its reactive fields again inside the effect callback.
            if (ready) void refresh(id);
        },
    );

    createEffect(
        () => !!data().block,
        (editing) => {
            document.title = `${editing ? m.edit_block() : m.create_block()} · ${m.app_name()}`;
        },
    );

    return (
        <>
            <Show
                when={!loading() && data().requestedId === requestedId()}
                fallback={
                    <div role="status" class="editor-error">
                        {m.loading_block_configuration()}
                    </div>
                }
            >
                <Show
                    when={
                        !data().engineOffline &&
                        !data().loadError &&
                        (!requestedId() || data().block)
                    }
                    fallback={
                        <main
                            class="editor-error"
                            role="alert"
                            data-requested-block={requestedId() ?? "new"}
                        >
                            <h1>{m.network_blocks_load_failed_title()}</h1>
                            <p>{m.network_blocks_load_failed_description()}</p>
                            <a href="/network-blocks">{m.cancel()}</a>
                        </main>
                    }
                >
                    <BlockEditor
                        block={data().block}
                        initialSection={
                            section() === "schedule" ? "schedule" : "content"
                        }
                        onClose={returnToList}
                        onSave={() => {
                            void returnToList();
                        }}
                    />
                </Show>
            </Show>
            <style>{`
                .editor-error { max-width: 660px; margin: 50px auto; padding: 26px; border: 1px solid var(--border); background: var(--card); border-radius: 6px; }
                .editor-error h1 { font: 600 22px var(--font-sans); }
                .editor-error p { margin: 10px 0; color: var(--muted-foreground); font-size: 13px; }
                .editor-error a { text-decoration: underline; text-underline-offset: 3px; font-size: 13px; font-weight: 600; }
            `}</style>
        </>
    );
}
