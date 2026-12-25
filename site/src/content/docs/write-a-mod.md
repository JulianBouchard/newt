---
title: "Write a mod"
description: Start a mod from the template, fill a slot, test it against newt's contracts, and share it so anyone can build it in with one line.
---

A mod is a Rust crate that depends on `newt` and exports one function, `newt_mod()`. Everything it implements comes from `newt::mods`: each slot's trait and the types it works with.

## Start from the template

```sh
cargo generate --git https://github.com/JulianBouchard/newt --tag v2.9.0 templates/mod --name newt-mod-hello
cd newt-mod-hello
cargo test
```

The template is a working mod: it adds a note to the end of every agent's system prompt. Swap its capability for the slot you need. While you work on it, build a newt with it straight from the folder:

```sh
newt build newt-mod-hello=path:.
```

## The shape of a mod

```rust title="src/lib.rs"
use newt::mods::{Mod, Slots};
use serde::Deserialize;

pub fn newt_mod() -> Hello {
    Hello
}

#[derive(Debug)]
pub struct Hello;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    note: String,
}

impl Mod for Hello {
    const NAME: &'static str = "hello";
    type Config = Settings;

    fn install(self, settings: Settings, slots: &mut Slots) -> anyhow::Result<()> {
        slots.capability(Noted(settings.note));
        Ok(())
    }
}
```

- `NAME` is the mod's table in `server.toml`, `[mods.hello]`: lowercase letters, digits, `-` and `_`.
- `Config` is read from that table. A mod with no table in `server.toml` reads an empty one, so a setting without a default has to be set. `deny_unknown_fields` turns a typo into a startup error.
- `install` puts the mod's parts into the slots. It runs inside newt's Tokio runtime before the store opens, so it can spawn tasks. An error stops newt at startup with the mod's name on it, which is the place to check an environment variable or a setting.

## Fill a slot

### Capability

A capability brings tools, text for the system prompt, an opening for the turn and a look at each step's results. newt asks a `CapabilitySource` for one at the start of every turn and drops it after, so it can hold what one turn needs.

```rust
impl CapabilitySource for Clocks {
    fn for_turn(&self, turn: TurnScope<'_>) -> Option<Box<dyn Capability>> {
        Some(Box::new(Clock::now()))
    }
}
```

Return `None` to stay out of an agent's turns; `turn.agent` names the agent. A `Capability` implements the parts it needs:

| Method | What it gives the turn |
|---|---|
| `tools` | Its tools, `ephemeral` or `durable`. Sends belong to MCP servers, so no `outward` tools here. |
| `system` | Text at the end of the system prompt. It's part of the cached prefix, so it must not change between turns of a session. |
| `opening` | Text that opens the turn, before the context from your app. It may wait, and bounds its own wait. |
| `call` | Runs one of its own tool calls. |
| `journals` | Whether its outputs are journaled, so a turn resumed after a crash reuses them. `true` by default. |
| `after_step` | Sees every result of a model step and may change it. |

Its tool names must not clash with any other tool of the turn. The clock mod is a full example: an opening with the date and time, and a `clock_now` tool.

### Observer

An observer hears every event of every turn as it happens, and the server's own: an event accepted, a session claimed, a turn committed, a compaction.

```rust
impl EventSink for Counter {
    fn emit(&self, event: Event) { /* a turn's event */ }
}

impl Observer for Counter {
    fn server(&self, event: &ServerEvent) { /* the server's event */ }
}
```

It runs on the session's task, so it must not block. One with slow work, a network call or a write, queues it and does it on a task of its own.

### History policy

Decides what of a finished turn becomes history, for agents whose agent core sets no `history` of its own.

```rust
impl HistoryPolicy for Compact {
    fn commit(&self, turn: TurnRecord<'_>) -> Vec<Message> { /* ... */ }
}
```

A tool call it keeps must keep its result, and the other way round; newt refuses a turn whose history has one without the other, since no provider accepts it back. `Retained` and `KeepAllToolCalls` are newt's own and good to build on.

### Failure policy

Decides whether a turn that failed runs again or its events are dead-lettered, in place of `[runner] give_up_after`.

```rust
impl FailurePolicy for Alerting {
    fn on_failure(&self, failure: &FailedTurn<'_>) -> AfterFailure {
        AfterFailure::Retry
    }
}
```

A turn whose tool calls already reached the outside world always runs again, so the policy is never asked about one. The dead-letter webhook mod decides as `GiveUpAfter` does and posts each turn it gives up on to a webhook.

### Store

A store keeps sessions, inboxes, history, the journal and the live feed. Offer one and `[database] mod = "<NAME>"` picks it:

```rust
slots.storage(|settings| async move {
    Ok(Store::new(MyStore::connect(settings.max_pending).await?))
})?;
```

A key-value engine is less work: implement `Engine` and newt builds its own store over it, the one redb and sled use.

```rust
slots.kv_engine(|| Ok(MyEngine::open("data")?))?;
```

Either way, run newt's storage contract against it. It's about 25 scenarios, one test each, that check a store behaves as newt's own do:

```rust title="tests/storage_contract.rs"
use newt::mods::{KvStore, Store};

newt::mods::storage_contract!(|caps| {
    Store::new(KvStore::new(MyEngine::default()).with_max_pending(caps))
});
```

It needs `tokio` with `macros` and `rt-multi-thread` among the dev-dependencies. A store on disk uses `storage_contract!(in_temp_dir, |dir: PathBuf, caps| ...)` and `tempfile`, and gets a fresh directory per scenario.

### Provider

A provider speaks one wire protocol to a model. It is a `Model`, the trait newt's own protocols implement. Offer one and a route whose `protocol` names the mod uses it:

```rust
slots.provider(|route: RouteSettings| Ok(MyProvider::new(route.base_url, route.key)))?;

impl Model for MyProvider {
    async fn stream(
        &self,
        request: &ModelRequest<'_>,
        cancel: &CancellationToken,
        on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> Result<ModelResponse, ProviderError> {
        // ...
    }
}
```

`request.model` is the route's `model`. newt holds each call to the route's `max_concurrent` and tries again on a retryable error that came before any streamed event, so the provider only makes the call. A route on a mod's protocol takes no `api_key_header`: the provider sends `route.key` however its protocol does.

### Trace hooks and stop work

- `slots.trace_enricher(...)` adds attributes to every exported span of a session: a customer id, a plan.
- `slots.trace_redactor(...)` rewrites content before it leaves in a trace.
- `slots.on_stop(async { ... })` runs after the server stops serving and its turns end, once the runner and observers are gone. Flush what you queued here.

## Test it

Every slot's trait can be called straight from a unit test. `FailedTurn::new`, `TurnScope { .. }` and `Slots::default()` build what newt would hand your mod:

```rust
#[test]
fn a_bad_offset_is_refused_by_name() {
    let mut slots = Slots::default();
    let error = ClockMod.install(settings_with("CET"), &mut slots).unwrap_err();
    assert!(error.to_string().contains("`CET`"));
}
```

Then build a newt with it and run it against your own `server.toml`.

## Share it

Push the crate to a git host and tag a release. Anyone can then build it in with one line:

```sh
newt build newt-mod-hello=git:https://github.com/you/newt-mod-hello#v0.1.0
```

To list it on [the showcase](../mods-showcase/), open a pull request that adds it to `site/src/data/mods.toml` in newt's repository. A store whose CI runs the storage contract gets the contract badge.
