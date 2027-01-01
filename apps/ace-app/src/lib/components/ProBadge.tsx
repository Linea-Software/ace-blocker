import { Crown } from "@lucide/solid";
import { cn } from "$lib/utils.js";
import * as m from "$lib/paraglide/messages.js";

export default function ProBadge(props: { class?: string }) {
    return (
        <span
            class={cn(
                "inline-flex shrink-0 items-center gap-1 text-[11px] font-medium text-[var(--ace-pro-ink)]",
                props.class,
            )}
        >
            <Crown size={13} strokeWidth={2} aria-hidden="true" class="shrink-0" />
            <span>{m.pro_badge()}</span>
        </span>
    );
}
