# Italian Glossary & Style Rules (it-IT)

> Mirror of the canonical Italian glossary in `ace-blocker-site/docs/ITALIAN_TERMINOLOGY.md`. Keep both files aligned.
> Pair with [`LLM_LOCALIZATION_WORKFLOW.md`](LLM_LOCALIZATION_WORKFLOW.md) for desktop writing rules and checks.

## Register & Tone

- **Always use informal `tu` (`ti`, `tuo`, `puoi`)** across app, site, FAQ, and emails. Never switch to `Lei`.
- Write natural, everyday Italian—short sentences, active verbs, zero bureaucratic filler.
- Never use generic `blocco` for both **Network Block** and **Lock** when it could confuse the user.

## Approved Terminology

| English concept               | Italian term                                     | Action / state / usage notes                                                                                                    |
| ----------------------------- | ------------------------------------------------ | ------------------------------------------------------------------------------------------------------------------------------- |
| Network Block                 | **blocco di rete**                               | Sites/categories linked to a schedule. Use **blocco** alone only when the context is clearly website filtering.                 |
| Lock / time-lock              | **protezione** (context: **protezione a tempo**) | Prevents disabling or weakening active rules. Does **not** add sites or extend hours. Action: **Proteggi**. State: **Protetto**. |
| Schedule                      | **programmazione** / **orari**                   | Days and times when a block applies. Prefer **orari** in tight UI space.                                                        |
| Resistance Mode               | **modalità Resistenza**; short: **Resistenza**   | Reduces distractions on supported sites (feeds, video, colors, delays). Not a Network Block.                                    |
| Categories                    | **categorie**                                    | Curated lists provided by Ace (some Free, full catalog Pro).                                                                    |
| Custom Lists                  | **liste personalizzate**                         | User-imported domain lists (Pro).                                                                                               |
| Downloaded vs enabled         | **scaricata** vs **aggiunta al blocco**          | Downloading a list does not enforce it. Add it to a Network Block with active hours.                                            |
| Blocking attempts             | **tentativi bloccati**                           | Counts blocked access attempts, not unique domains.                                                                             |
| Settings                      | **Impostazioni**                                 | Same label everywhere: nav, headings, tooltips, instructions.                                                                   |
| Free / Pro                    | **Free**, **Pro**                                | Keep plan names unchanged.                                                                                                      |
| Recurring payment             | **pagamento ricorrente**                         | Never *prezzo ricorrente*. Distinguish charge, renewal, price, and cancellation.                                                |
| Authenticated product release | **versione verificata**                          | Never *release autenticate*. Verified does not automatically mean installable.                                                  |
| Private by Design             | **Progettato per la privacy**                    | Avoid the stiff legal calque *Privacy fin dalla progettazione* in UI/marketing; keep exact legal wording only in Privacy/Terms. |

## Plurals & Agreement

Provide complete strings for **zero, one, and many** using `countMessage` (or explicit keys):

- `Nessun blocco`, `1 blocco`, `2 blocchi`
- `Nessun tentativo`, `1 tentativo`, `2 tentativi`
- `Nessuna visita`, `1 visita`, `2 visite`

Do not inflect invariable loanwords (`record`, `account`, `backup`).

## Known English-Source Ambiguities

Fix these in `apps/ace-app/messages/en.json` first rather than patching them only in Italian:

- `category_apply_note` — clarify that a downloaded list is not active until added to a Network Block with a schedule.
- `onboarding_resistance_toggle_hint` — remove obsolete reference to adjustable intensity levels.
- `onboarding_welcome_body` — state accurately what requires Pro (or avoid implying Resistance is Free).
- `tour_blocked_attempts_body` — clarify that the counter tracks blocked **attempts**, not unique sites.

## Verification

- Obtain independent legal review for Privacy, Terms, encryption, backup, and data-retention claims before publication.
- Check placeholders, run `bun run i18n:audit` and `bun run check`, and inspect real light/dark and narrow-width screenshots.
