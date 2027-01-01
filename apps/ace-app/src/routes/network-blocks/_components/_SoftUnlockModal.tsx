import { createMemo, createSignal, onSettled, Show } from "solid-js";
import { Button } from "$lib/components/ui/button/solid";
import { Textarea } from "$lib/components/ui/textarea/solid";
import * as Dialog from "$lib/components/ui/dialog/solid";
import { toast } from "solid-sonner";
import { Lock, Hourglass } from "@lucide/solid";
import {
    initiateUnlock,
    confirmUnlock,
    type NetworkBlockSchema,
} from "$engine-client";
import * as m from "$lib/paraglide/messages.js";

export interface SoftUnlockModalProps {
    open: boolean;
    block: NetworkBlockSchema;
    onOpenChange: (open: boolean) => void;
    onSave?: () => void | Promise<void>;
}

const DEFAULT_MIN_WORDS = 20;
const DEFAULT_COOLDOWN_SECONDS = 5 * 60;

export default function SoftUnlockModal(props: SoftUnlockModalProps) {
    const [view, setView] = createSignal<"reflection" | "countdown">(
        "reflection",
    );
    const [reflectionPrompt, setReflectionPrompt] = createSignal(
        m.soft_unlock_reflection_prompt(),
    );
    const [minWords, setMinWords] = createSignal(DEFAULT_MIN_WORDS);
    const [answer, setAnswer] = createSignal("");
    const [isInitiating, setIsInitiating] = createSignal(false);
    const [challengeId, setChallengeId] = createSignal("");
    const [cooldownDeadlineMs, setCooldownDeadlineMs] = createSignal(0);
    const [remainingSeconds, setRemainingSeconds] = createSignal(0);
    const [isConfirming, setIsConfirming] = createSignal(false);
    let intervalId: ReturnType<typeof setInterval> | undefined;
    const wordCount = createMemo(
        () => answer().trim().split(/\s+/).filter(Boolean).length,
    );
    const canSubmit = () =>
        wordCount() >= minWords() && answer().trim().length > 0;
    const timerDisplay = createMemo(
        () =>
            `${String(Math.floor(remainingSeconds() / 60)).padStart(2, "0")}:${String(remainingSeconds() % 60).padStart(2, "0")}`,
    );
    const unlockLabel = createMemo(() =>
        remainingSeconds() > 0
            ? m.soft_unlock_available_in({ time: timerDisplay() })
            : m.soft_unlock_now(),
    );

    function stopTimer() {
        if (intervalId !== undefined) {
            clearInterval(intervalId);
            intervalId = undefined;
        }
    }
    function updateRemaining() {
        const remaining = Math.max(
            0,
            Math.ceil((cooldownDeadlineMs() - Date.now()) / 1000),
        );
        setRemainingSeconds(remaining);
        if (remaining === 0) stopTimer();
    }
    function startTimer() {
        stopTimer();
        updateRemaining();
        if (remainingSeconds() > 0)
            intervalId = setInterval(updateRemaining, 1000);
    }
    function resetState() {
        stopTimer();
        setView("reflection");
        setReflectionPrompt(m.soft_unlock_reflection_prompt());
        setMinWords(DEFAULT_MIN_WORDS);
        setAnswer("");
        setIsInitiating(false);
        setIsConfirming(false);
        setChallengeId("");
        setCooldownDeadlineMs(0);
        setRemainingSeconds(0);
    }
    const isBusy = () => isInitiating() || isConfirming();

    function closeModal() {
        if (isBusy()) return;
        resetState();
        props.onOpenChange(false);
    }

    onSettled(() => stopTimer);

    async function startCooldown() {
        if (!canSubmit() || isInitiating()) return;
        setIsInitiating(true);
        try {
            const result = await initiateUnlock({
                path: { network_block_id: props.block.id },
            });
            if (result.error || !result.data?.challengeId) {
                toast.error(m.soft_unlock_failed_start_cooldown());
                return;
            }
            setChallengeId(result.data.challengeId);
            const cooldownSeconds = Math.max(
                1,
                result.data.cooldownSeconds ?? DEFAULT_COOLDOWN_SECONDS,
            );
            const serverInitiatedAt = new Date(result.data.initiatedAt ?? "");
            const initiatedAt = Number.isNaN(serverInitiatedAt.getTime())
                ? new Date()
                : serverInitiatedAt;
            setCooldownDeadlineMs(
                initiatedAt.getTime() + cooldownSeconds * 1000,
            );
            setView("countdown");
            startTimer();
        } catch (error) {
            console.error("Failed to start cooldown:", error);
            toast.error(m.soft_unlock_could_not_connect());
        } finally {
            setIsInitiating(false);
        }
    }

    async function handleConfirm() {
        if (remainingSeconds() > 0 || !challengeId() || isConfirming()) return;
        setIsConfirming(true);
        try {
            const result = await confirmUnlock({
                path: { network_block_id: props.block.id },
                body: { challengeId: challengeId() },
            });
            if (result.error) {
                if (result.error.status === 425) {
                    const error = result.error as {
                        retryAfterSeconds?: number;
                        error?: string;
                    };
                    if (
                        error.retryAfterSeconds &&
                        error.retryAfterSeconds > 0
                    ) {
                        setCooldownDeadlineMs(
                            Date.now() + error.retryAfterSeconds * 1000,
                        );
                        startTimer();
                    }
                    toast.error(
                        error.retryAfterSeconds
                            ? m.soft_unlock_server_wait({
                                  seconds: error.retryAfterSeconds,
                              })
                            : m.soft_unlock_cooldown_not_elapsed(),
                    );
                    return;
                }
                toast.error(m.soft_unlock_failed_confirm());
                return;
            }
            toast.success(m.soft_unlock_success());
            resetState();
            props.onOpenChange(false);
            await props.onSave?.();
        } catch (error) {
            console.error("Failed to confirm unlock:", error);
            toast.error(m.soft_unlock_could_not_connect());
        } finally {
            setIsConfirming(false);
        }
    }

    return (
        <Dialog.Root
            open={props.open}
            onOpenChange={(open) => {
                if (!open && !isBusy()) closeModal();
            }}
        >
            <Dialog.Content
                size="md"
                showCloseButton={!isBusy()}
                onEscapeKeyDown={(event) => {
                    if (isBusy()) event.preventDefault();
                }}
                onPointerDownOutside={(event) => {
                    if (isBusy()) event.preventDefault();
                }}
            >
                <Dialog.Header>
                    <Dialog.Title class="flex items-center gap-2">
                        <Show
                            when={view() === "reflection"}
                            fallback={
                                <>
                                    <Hourglass class="size-4 shrink-0 text-muted-foreground" aria-hidden="true" />
                                    <span>{m.soft_unlock_cooldown_in_progress()}</span>
                                </>
                            }
                        >
                            <Lock class="size-4 shrink-0 text-muted-foreground" aria-hidden="true" />
                            <span>{m.soft_unlock_take_a_moment()}</span>
                        </Show>
                    </Dialog.Title>
                    <Dialog.Description>
                        {view() === "reflection"
                            ? m.soft_unlock_reflection_question()
                            : m.soft_unlock_countdown_hint()}
                    </Dialog.Description>
                </Dialog.Header>
                <Dialog.Body class="space-y-4">
                    <Show
                        when={view() === "reflection"}
                        fallback={
                            <div class="flex flex-col items-center gap-5 py-4">
                                <div class="font-mono text-5xl font-semibold tabular-nums text-foreground">
                                    {timerDisplay()}
                                </div>
                                <p class="text-sm text-muted-foreground text-center max-w-xs mx-auto">
                                    {m.soft_unlock_urge_message()}
                                </p>
                            </div>
                        }
                    >
                        <div class="rounded-sm border border-border bg-muted/40 px-4 py-3 text-sm text-muted-foreground">
                            {reflectionPrompt() || m.soft_unlock_loading()}
                        </div>
                        <div class="space-y-1.5">
                            <Textarea
                                value={answer()}
                                onInput={(event) =>
                                    setAnswer(event.currentTarget.value)
                                }
                                placeholder={m.soft_unlock_answer_placeholder()}
                                rows={4}
                                class="resize-none w-full"
                                disabled={isInitiating()}
                            />
                            <div class="flex justify-end">
                                <span
                                    class={[
                                        "font-mono text-xs",
                                        wordCount() >= minWords()
                                            ? "text-[var(--ace-success)]"
                                            : "text-muted-foreground",
                                    ]}
                                >
                                    {m.soft_unlock_words_count({
                                        count: wordCount(),
                                        minWords: minWords(),
                                    })}
                                </span>
                            </div>
                        </div>
                    </Show>
                </Dialog.Body>
                <Dialog.Footer>
                    <Show
                        when={view() === "reflection"}
                        fallback={
                            <>
                                <Button
                                    variant="outline"
                                    disabled={isBusy()}
                                    onClick={closeModal}
                                >
                                    {m.soft_unlock_changed_mind()}
                                </Button>
                                <Button
                                    class="font-semibold"
                                    onClick={() => void handleConfirm()}
                                    disabled={
                                        remainingSeconds() > 0 ||
                                        isConfirming()
                                    }
                                >
                                    {isConfirming()
                                        ? m.soft_unlock_unlocking()
                                        : unlockLabel()}
                                </Button>
                            </>
                        }
                    >
                        <Button
                            variant="outline"
                            disabled={isBusy()}
                            onClick={closeModal}
                        >
                            {m.cancel()}
                        </Button>
                        <Button
                            class="font-semibold"
                            onClick={() => void startCooldown()}
                            disabled={!canSubmit() || isInitiating()}
                        >
                            {isInitiating()
                                ? m.soft_unlock_starting()
                                : m.soft_unlock_start_cooldown()}
                        </Button>
                    </Show>
                </Dialog.Footer>
            </Dialog.Content>
        </Dialog.Root>
    );
}
