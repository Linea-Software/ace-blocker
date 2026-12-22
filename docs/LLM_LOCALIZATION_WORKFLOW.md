# Ace Blocker Desktop — Writing Rules & Localization Workflow

Canonical writing rules and locale glossaries live in `ace-blocker-site/docs/`:

- Writing rules & prompts: `ace-blocker-site/docs/LLM_LOCALIZATION_WORKFLOW.md`
- Italian glossary: `ace-blocker-site/docs/ITALIAN_TERMINOLOGY.md` (local mirror: [`ITALIAN_TERMINOLOGY.md`](ITALIAN_TERMINOLOGY.md))
- German glossary: `ace-blocker-site/docs/GERMAN_TERMINOLOGY.md` (local mirror: [`../apps/ace-app/docs/GERMAN_TERMINOLOGY.md`](../apps/ace-app/docs/GERMAN_TERMINOLOGY.md))
- Spanish glossary: `ace-blocker-site/docs/SPANISH_TERMINOLOGY.md`

Use this file when working inside `ace-blocker` standalone.

## Desktop Tone & Rules

- Keep copy calm, short, and operational. No sales language, moralizing, filler intros, or exclamation marks.
- Use informal singular register (`tu`, `du/dein`, `tú`).
- One sentence, one point. Prefer active verbs over abstract nouns.
- Buttons: 1–3 words, imperative verb (`Save changes`, `Protect`, `Download`).
- Errors/warnings: state what happened and what to do next. For locks, state duration, what cannot change, and when editing resumes.
- Never imply a lock blocks more sites, a downloaded list enforces itself, or a website plan activates the desktop app.
- Never use `blocco` alone for both **Network Block** and **Lock** when it could be ambiguous.

## Procedure

1. Read `apps/ace-app/messages/en.json` and inspect the actual screen before translating. Batch 20–50 related keys per screen or flow.
2. Draft natural target-language JSON with identical keys and untouched placeholders (`{name}`, `{count}`, `{version}`). Fix ambiguous English in `en.json` **first** rather than patching it only in translations.
3. Run an independent review pass checking meaning, robotic phrasing/calques, glossary terms, placeholders/plurals, and truncation in context. Leave natural text untouched.
4. Get native-speaker review for high-risk strings (locks, deadlines, time zones, irreversible actions, privacy, updates).
5. Save only the requested `messages/{locale}.json` files without reordering unrelated entries.

## Desktop Configuration & Checks

- Only `en`, `de`, `it`, and `es` are compiled and selectable. Do not register an empty catalog in Paraglide: the compiler can emit imports for missing locale modules. Add a new locale to Paraglide settings and the language selector only when its catalog is ready. Unsupported system languages fall back to English.
- In code, import `* as m from "$lib/paraglide/messages.js"` and call `m.snake_case_key()` directly (never dynamic `m[someKey]`).
- Use `src/lib/utils/count-message.ts` (or explicit keys) for `0`, `1`, and `>1` plural agreement.
- From `apps/ace-app`, run `bun run i18n:audit` (checks EN key references, not target coverage) and `bun run check`.
- Use **Bun**, never npm/pnpm/yarn. Inspect light/dark and narrow-width screenshots after UI text changes.
