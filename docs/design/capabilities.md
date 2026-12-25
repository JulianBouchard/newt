# Capabilities: a small engine and optional mods

Status: built on the `remove-batch-tool` branch, November 2026. Server side, `Prepared::capabilities()` (`crates/newt-server/src/runner/capabilities.rs`) builds each turn's list.

## Goal

newt-core runs a turn: model calls, tool calls, the journal, how a turn ends, and what
becomes history. Everything an agent can do on top of that, such as reading pages,
loading skills or remembering facts, is a **capability**. An agent's turn is the engine
plus a list of capabilities, and leaving one out removes it without a trace.

The structure must hold whether or not these later arrive: a better memory system,
SQLite instead of Postgres, agents with no workspace, subagents, crons and schedules,
and serverless deployment.

## Rules

1. **Everything that starts work is an event in a session's inbox.** HTTP events,
   cron ticks, a subagent's result and background jobs all arrive the same way, so
   none of them needs a new kind of turn. A subagent ends its parent's turn; the
   child's result is an event that resumes the parent later.
2. **A turn is the engine plus a list of capabilities.** The engine acts only on its
   own tools (`end_turn`, `checkpoint`) and on tools from MCP servers. A capability
   brings its own tools, adds text to the prompt, runs its own calls, and sees every
   result of a model step.
3. **Capabilities are built for one turn and keep nothing after it.** Anything that
   must last lives in an MCP server or behind a store. This is the 50k-session rule
   applied to mods.
4. **Storage belongs to the server, behind its store traits.** Neither the engine nor
   a capability touches a database. SQLite is a second store, with no change to the
   engine.
5. **Drive modes are assemblies.** The long-running loops, a serverless tick and a turn
   run inside a request all call the same "run this session now".
6. **A capability cannot change how a turn ends.** Only `end_turn`, `checkpoint`, a
   tool's `ends_turn` and the turn's limits end it. This rule waits for a use case
   before it is loosened.

## The trait

```rust
pub trait Capability: Send + Sync {
    fn tools(&self) -> Vec<ToolDef>;
    fn system(&self) -> Option<String> { None }
    fn opening(&self) -> BoxFuture<'_, Option<String>> { ready(None) }
    fn journals(&self) -> bool { true }
    fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, ToolOutput>;
    fn replayed(&self, _call: &ToolCall, _output: &ToolOutput) {}
    fn call_context(&self, _context: &mut CallContext) {}
    fn after_step(&self, _step: &mut [StepResult<'_>]) {}
}
```

- `tools`: what the capability offers, filtered by the agent's `builtin_tools`. If
  every tool of a capability is filtered out, it takes no part in the turn: no prompt
  text, no opening, no hooks.
- `system`: text added to the end of the system prompt. It is part of the frozen
  prefix, so it must not change between turns of a session. Example: the skills index.
- `opening`: text that opens the turn as a harness note, before the server's context.
  It may wait, but it bounds its own wait. Example: the page index.
- `call`: runs one of its own calls. The engine plans these calls like host calls:
  `ephemeral` ones may start while the model is still streaming, the others wait for
  the whole response. The engine journals their outputs when `journals` is true, and
  hands the journaled output back on replay instead of running the call again.
- `replayed`: a journaled output of its own call that the engine reused after a crash,
  so turn-local state, such as which skills are loaded, can catch up.
- `call_context`: what every MCP call is told. Examples: `newt/skills_loaded`,
  `newt/pages_read`.
- `after_step`: every result of a model step, after the step ran, with whether it was
  replayed. The workspace uses it to apply `newt/invalidates`, pages and links, and to
  note changed pages in the result.

Capability calls never count as effects: effects are what a retry could repeat outside
newt, and a capability keeps nothing outside the turn. Capability tools are `ephemeral`
or `durable`, never `outward`: sends belong to MCP servers, which get idempotency keys.

## What stays in core

- The turn loop, the journal, history policies, steering and events.
- `end_turn` and `checkpoint`, because they are how a turn ends.
- `Extensions`, a JSON map on `ToolDef`, `ToolOutput` and `CallContext` that the
  engine carries, journals with a result and never reads. Each capability owns its
  keys and gives typed helpers for them: `PageChanges` for a result's `invalidate`,
  `pages` and `prefetch`, `declare_invalidations` for a tool, `newt/pages_read` and
  `newt/skills_loaded` for a call. A result's keys are the ones its journaled form
  always had, so no stored turn changes. The server copies a call's extensions into
  the MCP `_meta` it sends.
- `BuiltinTools`, the `builtin_tools` setting. It filters tools by name, whoever
  defines them; a name it does not list is always offered, so a new capability needs
  no change here.
- The trace and span ids a turn derives for each call's `traceparent`, so a tool call
  carries its trace before any exporter has seen the turn.
- NUL stripping of what tools and models return, so the history the model saw is the
  history every store can keep.

Core touches no disk, no network and no database: sinks that write (the server's JSONL
log, newt-otlp's exporter), the provider clients (newt-providers) and every store live
outside it.

## What moves to `newt-capabilities`

| Module | From core | The capability |
|---|---|---|
| `workspace` | the page engine (cache, listing, refresh, search, read-ahead, templates) and `read_file`, `glob`, `grep` | `Pages`: the page index as its opening, waiting at most `page_index_wait`; reads; page changes after each step; `pages_read` |
| `skills` | `Skill`, the index, `load_skill` | `Skills`: the index as system text, loading (served skills through `SkillSource`, which replaces `ToolHost::load_skill`), `skills_loaded` |
| `memory` | `remember` | `Memory`: one durable fact per call, kept in history by its summary |

`TurnInput` loses `workspace` and `skills` and gains `capabilities: &[&dyn Capability]`.
`TurnSettings` loses `page_index_wait`. The server builds the three capabilities for
each turn from what it prepared and passes them in.

## How the future list lands

| Later | Where it lands |
|---|---|
| Better memory | A capability replacing `Memory`: `recall` and `remember` tools, recalled facts as its opening, consolidation as a background event |
| SQLite | A second implementation of the server's store traits |
| No workspace | The server leaves `Pages` out |
| Subagents | A capability whose tool posts an event to a child session (rule 1) |
| Timers (built) | A `session_timers` table; the sweep posts each due timer's event (server) |
| Repeating schedules | A recurrence on a timer, or the agent sets the next one when one goes off |
| Serverless | A drive mode (rule 5) |

None of these needs a new engine concept.

## Left for later

- The server's store is still one Postgres type; the traits for SQLite come with
  SQLite.
- Splitting `newt-capabilities` into one crate per capability is a move of files, done
  when one of them needs its own dependencies.
