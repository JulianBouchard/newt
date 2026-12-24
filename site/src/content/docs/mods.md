---
title: "Mods"
description: Add your own parts to newt without forking it. What a mod can change, how to build one in, and how to configure it.
---

A mod changes how newt itself works, without you having to fork it. You can use one to keep conversations in a different database, talk to a model newt doesn't support yet, or get a ping when a turn fails.

A mod is a Rust crate that gets compiled into your newt. It isn't loaded as a plugin while newt runs, so it's as fast as newt's own code.

:::note[Do you need a mod?]
If you want to give your agent a new tool or more data, you don't. That goes in your [agent core](../agent-core/) or an [extra server](../extra-servers/), and you don't have to rebuild anything.
:::

## Build a newt with mods

The easiest way is [Customize your newt](../customize/). You pick what you want, and it gives you the command and the `server.toml`. To do it yourself, run `newt build` with the mods you want:

```sh
newt build newt-mod-clock=git:https://github.com/JulianBouchard/newt#v2.9.0
```

That gives you your own newt at `./newt`. You need Rust and git to build it, but not to run it.

| Argument | What it does |
|---|---|
| `NAME=git:URL#TAG` | A mod from a git repository, at a tag or a commit. |
| `NAME=path:DIR` | A mod in a folder on your machine, for when you're writing one. |
| `--features redb,sled` | Adds the redb or sled store. The released newt already has redb, but a newt you build only has the ones you list here. |
| `--out PATH` | Where to put your newt. The default is `./newt`. |
| `--newt SOURCE` | Which version of newt to build, written the same way as a mod. It has to be 2.9.0 or later. The default is the version you're running. |

A mod made for newt 2.9.0 also builds into 2.9.3, so you don't have to wait for the mod to put out a new release. newt's own dependencies stay on the versions it was tested with. The first build takes a while, and building again with the same mods takes seconds.

Curious what it does? `newt build` writes a small Cargo project in `.newt-build` and builds that. Its `main` starts newt and adds your mods in the order you listed them:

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

No Rust on your machine? Docker can build it for you, and you don't have to clone the repository either:

```sh
docker build -f Dockerfile.mods -t my-newt \
  --build-arg MODS="newt-mod-clock=git:https://github.com/JulianBouchard/newt#v2.9.0" \
  https://github.com/JulianBouchard/newt.git#v2.9.0
```

`MODS` takes the same arguments as `newt build`. Run the image like the normal newt image, with your `server.toml` at `/etc/newt/server.toml`.

## Configure a mod

A mod gets its settings from its own table in `server.toml`:

```toml title="server.toml"
[mods.clock]
utc_offset = "+01:00"
```

If you get the mod's name wrong, newt tells you and doesn't start. More in [Configuration](../configuration/#modsname).

A mod that adds a store or a model provider also has to be picked. You do that by name, in the same place you'd pick one of newt's own:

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

## What a mod can change

There are nine places a mod can plug into newt, called slots:

| Slot | What a mod can do there | How many | What newt comes with |
|---|---|---|---|
| Capability | Give the agent tools, add to the system prompt, tell it something at the start of each turn, or change tool results before it sees them | As many as you like | Pages, skills, `remember`, `memory`, `search_history` |
| Observer | Hear about everything that happens, live | As many as you like | The event log, OTLP traces |
| History policy | Decide what each turn leaves in history | One | `retained`, `keep_all_tool_calls` |
| Failure policy | Decide if a failed turn runs again or newt gives up on it | One | `give_up_after` |
| Store | Keep newt's data somewhere else | One per mod, picked with `[database] mod` | Postgres, embedded Postgres, redb, sled, memory |
| Provider | Talk to a model in a new way | One per mod, picked with a route's `protocol` | `anthropic-messages`, `openai-responses`, `openai-chat` |
| Trace enricher | Add details to a session's traces, like a customer id | One | |
| Trace redactor | Remove or change content before it's sent out in a trace | One | |
| On stop | Finish something after newt stops, like sending what's still queued | As many as you like | |

If two mods want a slot that only takes one, newt won't start and tells you which two. If your agent core sets `history` itself, that wins over a mod's history policy.

## See also

- [Showcase](../mods-showcase/): mods you can use today.
- [Write a mod](../write-a-mod/): make your own.
- [Customize your newt](../customize/): pick your parts and get the command.
