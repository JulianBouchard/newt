---
title: "Write a mod"
description: Start from a template that already works, change what you need, test it, and share it so anyone can add it with one command.
---

A [mod](../mods/) is a normal Rust crate with one public function, `newt_mod()`. Everything you need to write one is in `newt::mods`.

## Start from the template

```sh
cargo generate --git https://github.com/JulianBouchard/newt --tag v2.9.0 templates/mod --name newt-mod-hello
cd newt-mod-hello
cargo test
```

The template already works. It adds a note to the end of every agent's system prompt, and you change it into what you need. To try it, build a newt with it from the same folder:

```sh
newt build newt-mod-hello=path:.
```

## What's in a mod

Here's a small mod that adds a note to the system prompt, without the part that writes the note:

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

- `NAME` is what the mod is called in `server.toml`, here `[mods.hello]`. Use lowercase letters, digits, `-` and `_`.
- `Config` is your mod's settings, read from that table. If a setting has no default, people have to set it or newt won't start. Keep `deny_unknown_fields`, so a typo fails loudly.
- `install` runs once when newt starts, and it's where you plug your code into newt. Check your settings and environment variables here too: if you return an error, newt doesn't start and says which mod it was. You can spawn Tokio tasks from it.

## Pick a slot

A slot is a place where a mod plugs in. Most mods only need one, so jump to yours.

### Capability

Use this to give the agent tools, add to its system prompt, or tell it something at the start of each turn. newt makes a new one for every turn and drops it when the turn ends, so you can keep that turn's data in it.

```rust
impl CapabilitySource for Clocks {
    fn for_turn(&self, turn: TurnScope<'_>) -> Option<Box<dyn Capability>> {
        Some(Box::new(Clock::now()))
    }
}
```

`turn.agent` is the agent's name. Return `None` if your mod has nothing to do for that agent. Only `tools` and `call` are required, the rest is up to you:

| Method | What it does |
|---|---|
| `tools` | Lists your tools. They can be `ephemeral` or `durable`, but not `outward`. Tools that send something belong in an MCP server. |
| `system` | Adds text to the end of the system prompt. Keep it the same for the whole session, or you lose the prompt cache. |
| `opening` | Adds text at the start of the turn, before the context from your app. You can load something here, but set your own timeout, because the turn waits for you. |
| `call` | Runs one of your tools. |
| `journals` | Says if newt saves what you returned, so a turn that picks up after a crash uses it again. The default is `true`. |
| `after_step` | Sees the tool results after each model step, and can change them. |

Your tool names have to be different from every other tool the agent has. For a full example, look at the clock mod in `mods/clock`. It tells the agent the time at the start of each turn and adds a `clock_now` tool.

### Observer

Use this to hear about everything newt does, as it happens. You get each turn's events, and the server's own, like a new event coming in or a turn being saved.

```rust
impl EventSink for Counter {
    fn emit(&self, event: Event) { /* a turn's event */ }
}

impl Observer for Counter {
    fn server(&self, event: &ServerEvent) { /* the server's event */ }
}
```

The session waits while your code runs, so keep it quick. If you need to do something slow, like a network call, put it in a queue and do it in your own task.

### History policy

Use this to decide what the agent still sees of a turn once it's over. If the agent core sets `history` itself, newt uses that instead.

```rust
impl HistoryPolicy for Compact {
    fn commit(&self, turn: TurnRecord<'_>) -> Vec<Message> { /* ... */ }
}
```

Keep a tool call and its result together. Model providers reject one without the other, so newt won't save a turn like that. You don't have to start from zero, you can build on newt's own `Retained` and `KeepAllToolCalls`.

### Failure policy

Use this to decide if a failed turn runs again, or if newt gives up and sets its events aside as dead letters. It replaces `[runner] give_up_after`.

```rust
impl FailurePolicy for Alerting {
    fn on_failure(&self, failure: &FailedTurn<'_>) -> AfterFailure {
        AfterFailure::Retry
    }
}
```

newt doesn't ask you about a turn that already did something outside your system, like sending a message. Those always run again. For a full example, look at `mods/dead-letter-webhook`, which posts every turn it gives up on to a webhook.

### Store

Use this to keep newt's data in a different database. People turn it on with `[database] mod = "<NAME>"`.

```rust
slots.storage(|settings| async move {
    Ok(Store::new(MyStore::connect(settings.max_pending).await?))
})?;
```

Is your database a key-value store? Then there's less to write. You implement `Engine` and newt does the rest, the same way it does for redb and sled.

```rust
slots.kv_engine(|| Ok(MyEngine::open("data")?))?;
```

Either way, run newt's storage tests on it. There are about 25, and they check that your store behaves like newt's own:

```rust title="tests/storage_contract.rs"
use newt::mods::{KvStore, Store};

newt::mods::storage_contract!(|caps| {
    Store::new(KvStore::new(MyEngine::default()).with_max_pending(caps))
});
```

Add `tokio` with `macros` and `rt-multi-thread` to your dev-dependencies. If your store writes to disk, add `tempfile` too and use `storage_contract!(in_temp_dir, |dir: PathBuf, caps| ...)`, so each test gets its own empty folder.

### Provider

Use this to talk to a model newt doesn't support yet. You implement `Model`, the same trait newt's own providers use, and people turn it on by putting your mod's name in a route's `protocol`.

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

You only have to make the call. newt already limits how many run at once, and retries if a call fails before anything was streamed. `request.model` is the model from the route, and `route.key` is its API key. Send the key however your model wants it, because `api_key_header` doesn't work on these routes.

### Trace hooks and stop work

- `slots.trace_enricher(...)` adds details to a session's traces, like a customer id or their plan.
- `slots.trace_redactor(...)` removes or changes content before it's sent out in a trace.
- `slots.on_stop(async { ... })` runs last, after newt has stopped and every turn has ended. Send whatever you still have queued here.

## Test it

You can test a mod with normal unit tests, without running newt. `Slots::default()`, `TurnScope { .. }` and `FailedTurn::new` give you what newt would pass in:

```rust
#[test]
fn a_bad_offset_is_refused_by_name() {
    let mut slots = Slots::default();
    let error = ClockMod.install(settings_with("CET"), &mut slots).unwrap_err();
    assert!(error.to_string().contains("`CET`"));
}
```

Then build a newt with it and try it with your own `server.toml`.

## Share it

Push your mod to a public git repository and tag a release. Then anyone can add it with one command:

```sh
newt build newt-mod-hello=git:https://github.com/you/newt-mod-hello#v0.1.0
```

Want it on [the showcase](../mods-showcase/)? Open a pull request that adds it to `site/src/data/mods.toml`. If it's a store and your CI runs the storage tests, it gets a badge for that.
