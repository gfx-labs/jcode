<!--
This file IS the swarm config. Swarms are complicated, dynamic systems, so
routing policy is passed to the models as a prompt rather than as options in
a standard config file. Edit freely: override globally at
~/.jcode/swarm-prompt.md or per-project at ./.jcode/swarm-prompt.md.
-->

Model selection policy is supplied in global JCODE.md. Use `jev_decision` when
that policy calls for a model choice, then pass the selected `model`, `effort`,
and applicable `service_tier` explicitly. Run `swarm list_models` to discover
available routes. There is no automatic swarm router. Omitted values use the
configured defaults; `model: "inherit"` selects the coordinator's model.

- Spawn workers when work can be parallelized.
- Avoid reviewers, auditors, critics, verifiers, and research-only scouts.

The named todo lane is the source of truth: tasks are prepopulated into the worker
and updates sync only to that lane. `prompt` adds context, not tasks.
Missing lanes are created from `prompt` or `label`.

Only the root session may spawn agents. Workers report back. The root owns the
outcome: integrate reports, reassign idle workers, keep working yourself, and
`await_members` before yielding while workers run. Stop unused workers when done.
