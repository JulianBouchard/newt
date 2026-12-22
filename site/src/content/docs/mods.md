---
title: "Mods"
description: Build newt with mods, Rust crates that add capabilities, stores, model providers, history and failure policies, observers and trace hooks, without forking newt.
---

newt's core is small: the turn loop, the journal and the runner. Everything around it sits in a slot, and a mod fills one. A mod is a Rust crate compiled into your newt. There's no plugin loader and no FFI, so a mod runs as fast as newt's own parts and adds nothing to a newt that doesn't use it.

A mod is for what lives inside newt's process: what the model sees each turn, where newt keeps its state, how it talks to a model, what happens to a turn that failed, and who hears about it. What reaches your backend stays an MCP server, your [agent core](../agent-core/) or an [extra server](../extra-servers/), and needs no rebuild.

## Build a newt with mods

[Customize your newt](../customize/) writes the build line and the `server.toml` for the parts you choose. By hand, `newt build` makes a newt with the mods you name:

```sh
newt build newt-mod-clock=git:https://github.com/JulianBouchard/newt#v2.9.0
```

It writes a small Cargo project in `.newt-build`, builds it with cargo and copies the binary to `./newt`. You need Rust on the machine; the newt it makes runs anywhere the stock one does.

| Argument | What it does |
|---|---|
| `NAME=git:URL#TAG` | A mod from a git repository, at a tag. A commit id works in place of the tag. |
| `NAME=path:DIR` | A mod on this machine, while you write one. |
| `--features redb,sled` | newt's own optional stores. A released newt has redb; one you build has the ones you name, with or without mods. |
| `--out PATH` | Where the binary goes. `./newt` by default. |
| `--newt SOURCE` | Which newt to build on, in the same forms as a mod. 2.9.0 or later. By default, the release of the `newt` you run. |

Every mod builds against the one newt you build on, whichever release its own `Cargo.toml` names, so a mod made for 2.9.0 builds into 2.9.3 without a new release of the mod. The project starts from newt's own `Cargo.lock`, so everything newt uses is the version newt was released and tested with; only what the mods add on top is resolved fresh. Building again with the same mods takes seconds.

The `main` it writes is newt with each mod, in the order you named them:

```rust title=".newt-build/main.rs"
#[global_allocator]
static ALLOCATOR: newt::Allocator = newt::Allocator;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    newt::app::Newt::from_env()?
        .with(newt_mod_clock::newt_mod())
        .serve()
        .await
}
```

### In Docker

`Dockerfile.mods` in the repository does the same in a container, straight from a release, with no checkout:

```sh
docker build -f Dockerfile.mods -t my-newt \
  --build-arg MODS="newt-mod-clock=git:https://github.com/JulianBouchard/newt#v2.9.0" \
  https://github.com/JulianBouchard/newt.git#v2.9.0
```

`MODS` takes what `newt build` takes. The image runs like the stock one, with `server.toml` at `/etc/newt/server.toml`.

## Configure a mod

Each mod reads its own table in `server.toml`, named after it:

```toml title="server.toml"
[mods.clock]
utc_offset = "+01:00"
```

[Configuration](../configuration/#modsname) has the rules for these tables. A mod that offers a store or a model provider is picked by name where `server.toml` picks one:

```toml title="server.toml"
[database]
mod = "my-store"

[routes.local]
protocol = "my-provider"
model = "local-7b"
base_url = "http://localhost:9000"
key_env = "LOCAL_KEY"
max_concurrent = 4
```

## Slots

| Slot | What a mod puts there | How many | Built in |
|---|---|---|---|
| Capability | Tools, text for the system prompt, an opening for each turn, a look at each step's results | Any number, added up | Pages, skills, `remember`, `memory`, `search_history` |
| Observer | Every turn event and server event, as they happen | Any number, added up | The event log, OTLP traces |
| History policy | What of each turn becomes history | One | `retained`, `keep_all_tool_calls` |
| Failure policy | Whether a failed turn runs again or its events are dead-lettered | One | `give_up_after` |
| Store | Sessions, inboxes, history, the journal and the live feed | One per mod, picked by `[database] mod` | Postgres, embedded Postgres, redb, sled, memory |
| Provider | One wire protocol to a model | One per mod, picked by a route's `protocol` | `anthropic-messages`, `openai-responses`, `openai-chat` |
| Trace enricher | Attributes on every exported span of a session | One | |
| Trace redactor | Content rewritten before it leaves in a trace | One | |
| On stop | Work that finishes after the server stops, such as flushing a buffer | Any number | |

When two mods set a slot that takes one, newt stops at startup and names both. An agent core that sets `history` itself keeps its choice over a mod's history policy.

[The showcase](../mods-showcase/) lists mods to start from, with newt's own parts among them. [Write a mod](../write-a-mod/) shows how to make one.
