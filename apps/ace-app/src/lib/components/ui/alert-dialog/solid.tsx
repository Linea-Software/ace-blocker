import type { JSX } from "@solidjs/web";
import { omit } from "solid-js";
import { makeModal } from "../solid-modal";
import { buttonVariants, type ButtonVariant } from "../button/solid";
import { cn } from "$lib/utils.js";
const C = makeModal("alert-dialog");
export const Root = C.Root,
    Trigger = C.Trigger,
    Portal = C.Portal,
    Overlay = C.Overlay,
    Content = C.Content,
    Header = C.Header,
    Body = C.Body,
    Footer = C.Footer,
    Title = C.Title,
    Description = C.Description;
export function Action(
    props: JSX.ButtonHTMLAttributes<HTMLButtonElement> & {
        variant?: ButtonVariant;
    },
) {
    const rest = omit(props, "variant", "class");
    return (
        <C.Action
            {...rest}
            class={cn(
                buttonVariants({ variant: props.variant ?? "default" }),
                props.class,
            )}
        />
    );
}
export function Cancel(props: JSX.ButtonHTMLAttributes<HTMLButtonElement>) {
    return (
        <C.Cancel
            {...props}
            class={cn(buttonVariants({ variant: "outline" }), props.class)}
        />
    );
}
export {
    Root as AlertDialog,
    Trigger as AlertDialogTrigger,
    Portal as AlertDialogPortal,
    Overlay as AlertDialogOverlay,
    Content as AlertDialogContent,
    Header as AlertDialogHeader,
    Body as AlertDialogBody,
    Footer as AlertDialogFooter,
    Title as AlertDialogTitle,
    Description as AlertDialogDescription,
    Action as AlertDialogAction,
    Cancel as AlertDialogCancel,
};
