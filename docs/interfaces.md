# Interfaces

An interface is anything someone outside the code relies on: a screen, an API route or live event, an MCP tool, a command and its `--json`, a setting, the workflow language, a line a script prints, a notification or hook, and runkon's public types. It is designed first, for the one who uses it. The internals follow.

## Before work starts

The ticket shows the interface as its user meets it, before it says anything about code:

| User | The ticket shows |
|---|---|
| A person | A picture of the screen, or the command and what it prints |
| An app or a service | The request and the answer as JSON, one example for each case, errors included |
| An agent | The tool call or command, its answer, and a refusal |
| A host of a runkon crate | The types, and a few lines of code that use them |

It also says who reads it today, and what happens to the versions already installed.

## Who decides

| Change | What it needs |
|---|---|
| No change to an interface | Nothing |
| Adds to one, or adds a public type to a runkon crate, and follows the rules below | The ticket shows it. The ready check compares it with the rules. No approval |
| A new route, live event, tool, command or screen, a change that breaks a reader, or an exception to a rule | The owner's approval before the work starts: the label `design-approved` on the issue, added by the owner |

The plan and the code don't change an approved interface. If it turns out not to work, the work stops and says why.

## Rules for all of them

1. **One thing, one name.** The same thing has the same name on the screen, in the API, in a command and in a setting.
2. **What can't be true can't be said.** Kinds that exclude each other are one value with a `kind`, not several flags. Fields that only make sense together are one object.
3. **No stand-in values.** No 0, -1 or empty text for "none" or "no limit".
4. **Empty is `null`, and the field is there.** Its description says what `null` means. A field that a `kind` doesn't have is left out.
5. **An error has a `code` for programs and a `message` for people.** The message says what to do next. Codes don't change.
6. **Add, don't change.** A new field may come at any time, so readers ignore what they don't know. Removing or renaming one is a break.

## One function for each action

An action changes something: it creates, removes, answers, syncs or starts. Each action has one function in `conductor-core`, or in `runkon-ops` for what runkon owns. The CLI, the MCP server and the API server call it.

- **It takes a typed request and gives a typed result.** A refusal has a code. The request says who asks, when a rule depends on it.
- **It holds every rule and every follow-up:** checks, defaults, what is recorded, what is synced afterwards.
- **An interface only** reads its input, asks a person when it needs to, calls the function, and shows the result in its own form.
- **Following up is part of the action.** Two calls that belong together, such as registering a repo and noting its visibility, are one function.
- **Not every interface has to offer every action.** That is a decision of the ticket. But the second interface to offer one never copies the first.
- **When an action has its function,** the manager methods below it that no interface needs any more become `pub(crate)`. Then the compiler keeps the rule.

Reads may call a manager directly. A read that joins or filters in the same way for two interfaces has one function too.

Older actions don't all follow this. A ticket that changes what such an action does moves it into one function first. A ticket that only changes its wording or its output leaves it.

## For apps and services

7. The top of an answer is an object, never a bare list, so a field can be added.
8. A thing has an `id` that never changes and isn't used again. Names are for people. The exception is a thing that is its name, such as a setting, a watch mode or a pool: whatever has that name is that thing, so it needs no `id`.
9. A list has a limit and says when there is more.
10. An answer to a change is the new state, so that a client needn't ask again.
11. Times are RFC 3339 and end in `_at`, or `until` for an end. A number has its unit in its name (`cost_cap_usd`, `elapsed_secs`). A duration that someone sets is text, as in the settings (`"1h"`).

## For agents

12. A short answer first: what matters for the next step. Details are asked for by name.
13. A refusal says whether to stop, wait or do something else, and names the command.
14. A new tool needs a reason why an existing one can't do it. Each one costs every agent some attention.
15. What only a person may do has no MCP tool.

## For commands

16. Output for a program goes to stdout, words for a person to stderr.
17. `--json` has the same names and shapes as the API.
18. Each outcome that a script has to tell apart has its own exit code.

An existing interface that breaks a rule is changed by a ticket of its own, not on the side. The ready check ([`.conductor/ready-check.md`](../.conductor/ready-check.md)) holds a ticket that breaks rule 2, 3, 4, 5, 7 or 8 without a reason. The other rules only go into its note.

Screens follow the app's own design guide. Settings also follow [Naming a setting](setting-names.md).
