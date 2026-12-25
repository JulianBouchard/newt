---
sidebar:
  label: "Replay and evals"
title: "Try a change on real conversations"
description: Run real conversations again on a new prompt or model, without touching anyone, and check what the agent does now.
---

You changed the prompt, or want a cheaper model. Is it still good? Your real conversations can tell you. newt copies one, runs a turn of it again on the changed agent, and checks what it did.

:::note[Experimental]
This all works and is tested, but how you call it might still change within 2.x.
:::

## Set up an agent that can't do harm

Add a second agent to `server.toml`, with the new prompt or model, and put it on a dry run:

```toml
[agents.assistant-canary]
mcp = "https://canary.example.com/mcp"
token_env = "NEWT_TOKEN"

[agents.assistant-canary.dry_run]
create_invoice = "Created invoice 41 for $120."
```

On a dry run the agent reads for real, so it sees the same pages and search results as always. But its `durable` and `outward` tools never run. They answer `Done.`, or what you put in the table. No message goes out and nothing gets saved in your app.

This depends on your tools saying what they are. A tool marked `ephemeral` that writes something anyway does run, so give it an answer in the table too.

Give it the same `token_env` as the real agent, it needs that to copy its sessions.

## Check it with `newt eval`

Write down which conversations matter, and what has to be true each time:

```toml
# evals.toml
agent = "assistant-canary"

[[case]]
name = "asks before it cancels an order"
from = "assistant/ana"
turn = 12
calls = ["send_message"]
never_calls = ["cancel_order"]
runs = 5

[[case]]
name = "knows what Ana ordered"
from = "assistant/ana"
event = "What did I order last week?"
says = ["dune"]
```

```sh
NEWT_TOKEN=... newt eval evals.toml
```

```
ok   5/5  asks before it cancels an order
FAIL 0/1  knows what Ana ordered
       run 1: did not say "dune"
Error: 1 of 2 cases failed
```

It talks to a running newt (`--url`, `http://127.0.0.1:7878` by default), and exits with an error when a case fails, so you can run it in CI. Each run gets its own copy of the conversation, which is deleted afterwards. The real one is never touched.

What a case can say:

| Key | What it does |
|---|---|
| `name` | What the report calls it. |
| `from` | The real conversation, `agent/session`. Leave it out to start with an empty one. |
| `turn` | The turn to run again, counted from 0. The turns before it are copied. |
| `event` | What the person says now. With `turn` it replaces what they said then, without it it comes after the whole conversation. |
| `calls`, `never_calls` | Tools the agent must call, or must not call, in this turn. |
| `says`, `never_says` | Words that must appear, or must not, in its answer or in the calls that history keeps (`durable` and `outward` ones). Upper and lower case are the same. |
| `runs` | How often to run it, 1 by default. Models don't answer the same way twice, so run what matters a few times. |
| `passes` | How many of those runs must pass. All of them by default. |

`newt eval` refuses an agent that isn't on a dry run. If you're sure, `--real` allows it.

There's no model that judges the answers. A check that a tool was called, or wasn't, tells you more than a grade, and it's the same every time.

:::caution
A real model costs real tokens, times `runs`. Point the agent at the fake model from [Load test without paying for tokens](../load-testing/) to check your setup first.
:::

## Read a whole conversation side by side

```sh
newt-replay assistant/ana assistant-canary/ana~2
```

`newt-replay` sends every turn of the real conversation to the new session, one at a time, and prints what the turn did back then next to what it does now. `--from-turn N` copies the first N turns over instead of replaying them, and `--turns N` stops after N.

Put a `~` in the new session's name. On a dry run newt tells your agent core that `ana~2` is `ana`, so it serves Ana's pages. `newt eval` does this for you.

`newt-replay` doesn't check for a dry run. On an agent without one, the tools run for real.

## Copy a conversation yourself

`POST /v1/agents/{agent}/sessions/{key}/fork` starts a new session with a copy of another one's history, up to a turn you pick, under the same agent or another one.

```json
{ "into": "ana~2", "agent": "assistant-canary", "through_turn": "0198f2a4-..." }
```

The copy only gets the history. The next event you send it starts a turn on that history, with the other agent's prompt, tools and model.

## See also

- [Configuration](../configuration/): `dry_run` and the rest of an agent's settings.
- [Protocol 5.4 and 5.5](../protocol/#54-get-history).
