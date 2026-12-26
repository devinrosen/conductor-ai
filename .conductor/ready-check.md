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
