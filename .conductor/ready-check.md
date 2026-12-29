# Ready check rules

- **Setting names.** This rule applies to a ticket that adds or renames a setting in
  `.conductor/pipeline.toml`, `.conductor/verify.toml` or `~/.conductor/config.toml` and gives
  the setting's name. Read the rules in `docs/setting-names.md` from the same base branch as this
  file (`git show 'origin/<base>:docs/setting-names.md'`).
  - **Holds the ticket:** a name that breaks rule 2, 3, 4 or 5. The question names the setting and
    the rule, and suggests a better name, for example "Rule 2: `pr_checks` doesn't say what is
    true when it is on. Rename it to `runs_on_prs`, or keep it and say why."
  - **Only goes into the note, never holds the ticket:** rule 1. Add one line to the note that
    names the setting and suggests a name that reads like a sentence with its table and value.
  - **Not held for this rule:** a ticket that adds a setting without naming it (the plan names
    it), and a ticket that leaves an existing name as it is. An existing name is renamed only by a
    ticket of its own.
- **Interfaces.** This rule applies to a ticket that adds or changes something others rely on: an
  API route or live event, an MCP tool, a command or its `--json`, the workflow language, a line a
  script prints for conductor, a notification or hook, or a public type of a runkon crate.
  Settings have the rule above, and an app's screens have their own repo's rules. Read the rules
  in `docs/interfaces.md` from the same base branch as this file
  (`git show 'origin/<base>:docs/interfaces.md'`).
  - **Holds the ticket:** the new or changed interface isn't shown, as the guide's table *Before
    work starts* asks. The question names the interface and what is missing, for example "Show the
    answer of `GET /api/caller` as JSON, with a key and on a server without keys."
  - **Holds the ticket:** what it shows breaks rule 2, 3, 4, 5, 7 or 8 of the guide, and the ticket
    doesn't name the rule and say why. The question names the rule and suggests a better shape.
  - **Holds the ticket:** the owner has to approve it and hasn't. That is a new route, tool,
    command or live event, a change that breaks a reader, or an exception to a rule. A new
    field or option on something that exists needs no approval. It is approved when the issue has
    the label `design-approved` and `devinrosen` was the last to add it (`actor.login` of the
    latest `labeled` event in
    `gh api --paginate repos/devinrosen/conductor-ai/issues/<n>/events`). The question is "Add the
    design-approved label once you agree with the interface."
  - **Only goes into the note, never holds the ticket:** the other rules of the guide.
  - **Not held for this rule:** a fix that makes an interface do what its docs already say, a
    change of wording in a message or help text, and a ticket that leaves an existing interface as
    it is, even one that breaks a rule.
