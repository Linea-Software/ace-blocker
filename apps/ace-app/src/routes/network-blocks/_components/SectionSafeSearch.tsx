import { ShieldCheck } from "@lucide/solid";
import { Label } from "$lib/components/ui/label/solid";
import { Switch } from "$lib/components/ui/switch/solid";
import * as m from "$lib/paraglide/messages.js";

export interface SectionSafeSearchProps {
    isSafeSearch: boolean;
    onSafeSearchChange: (value: boolean) => void;
    disabled?: boolean;
    isLocked?: boolean;
}

/** Stage Safe Search changes locally; the network-block editor commits them atomically. */
export default function SectionSafeSearch(props: SectionSafeSearchProps) {
    const handleChange = (checked: boolean) => {
        if (!props.disabled && !props.isLocked)
            props.onSafeSearchChange(checked);
    };
    return (
        <div
            class="rounded-[5px] border border-border bg-muted/30"
            data-testid="block-safe-search-setting"
        >
            <Label
                for="block-safe-search"
                class="flex min-h-14 w-full cursor-pointer items-center gap-3 px-3.5 py-2.5 leading-normal has-[:disabled]:cursor-not-allowed"
            >
                <ShieldCheck
                    size={17}
                    strokeWidth={1.75}
                    aria-hidden="true"
                    class="shrink-0 text-muted-foreground"
                />
                <span class="min-w-0 flex-1">
                    <span class="block text-[13px] font-semibold text-foreground">
                        {m.force_safe_search()}
                    </span>
                    <span
                        id="block-safe-search-description"
                        class="mt-0.5 block text-xs leading-relaxed text-muted-foreground"
                    >
                        {m.force_safe_search_description()}
                    </span>
                </span>
                <Switch
                    id="block-safe-search"
                    checked={props.isSafeSearch}
                    onCheckedChange={handleChange}
                    disabled={!!props.disabled || !!props.isLocked}
                    aria-describedby="block-safe-search-description"
                    aria-label={m.force_safe_search()}
                />
            </Label>
        </div>
    );
}
