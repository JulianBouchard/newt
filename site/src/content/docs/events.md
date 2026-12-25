---
sidebar:
  label: "Send events"
title: "Send events from your app"
description: Post events to a session, follow its turns on the live feed, read its history, and delete it.
---

Your app talks to newt over a small HTTP API. The agent and the session key go in the path, and the agent's token goes in `Authorization: Bearer`.

| Method and path | What it does |
|---|---|
| `POST /v1/agents/{agent}/sessions/{key}/events` | Send an event |
| `POST /v1/agents/{agent}/sessions/{key}/timers` | Send an event later |
| `GET /v1/agents/{agent}/sessions/{key}` | Session status |
| `GET /v1/agents/{agent}/sessions/{key}/live` | Live feed |
| `GET /v1/agents/{agent}/sessions/{key}/history` | What history kept |
| `POST /v1/agents/{agent}/sessions/{key}/fork` | Copy the session (see [Try a change on real conversations](../replay/)) |
| `DELETE /v1/agents/{agent}/sessions/{key}` | Delete the session |
| `GET /healthz` | 200 when Postgres answers, no auth |

A session is one conversation with one person, and the key is whatever you call it, like `ana`. It starts with its first event.

## Send an event

Something happened, the person wrote, an order shipped, a reminder is due. Post it:

```json
{ "id": "m1", "text": "Remind me to call the bank tomorrow." }
```

`id` is yours, and posting the same one twice is safe, the second one is ignored. `text` is what the agent reads. newt answers `202` right away and runs the turn in the background.

A few optional fields:

- `policy`: by default an event that arrives while a turn is running joins it between model calls, so the agent sees a follow-up message before it replies. Set `queue` to make it wait for the next turn instead.
- `priority`: set `background` for events nobody is waiting on, like a nightly check, so they leave room for the ones a person is waiting on.
- `meta`: any JSON you want back later. The agent never sees it, but your agent core gets it in `newt/turn` and `newt/turn_end`.

All the fields and status codes are in [Protocol 5.1](../protocol/#51-post-events).

## Send a picture

Someone sends a photo. Put its URL in `images`:

```json
{ "id": "m2", "text": "Does this look infected?", "images": ["https://files.example.com/m2.jpg?signature=..."] }
```

newt loads it when the turn starts and the model sees it. A signed URL is fine, as long as it works for a few minutes. If a picture doesn't load, the agent gets told, so it can ask for it again instead of making something up.

The model sees a picture only in the turn it came with. After that, history says `[image]`, because pictures are big and you'd pay for them again on every later turn. If the agent may need it again, give it a tool that returns the picture, and put a name for it in the text, like `photo m2`. [Any tool can return one](../tools/#what-a-result-can-send-back).

This needs a model that takes images. PNG, JPEG, GIF and WebP work, up to 3.75 MB each and 10 per event.

newt won't fetch a URL that points inside your own network, because these URLs often come straight from the people using your app. If your storage has a private address, or you're trying this on localhost, set `private_image_urls = true` under [`[runner]`](../config/#runner).

## Send an event later

Want the agent to check in on Monday at nine? Set a timer. It's the same event, with a `due_at`:

```sh
curl localhost:7878/v1/agents/assistant/sessions/ana/timers \
  -H "Authorization: Bearer $TOKEN" \
  -d '{ "id": "check-in", "due_at": "2027-01-04T09:00:00+01:00", "text": "Ask Ana how her first week went." }'
```

When it's time, newt puts the event in Ana's session, and the agent answers it with the whole conversation in front of it. It goes off once, even if newt crashes halfway or you run several of them. If newt was down at nine, it goes off when newt is back.

For something that repeats, say how with `repeat` in place of `due_at`:

```sh
curl localhost:7878/v1/agents/assistant/sessions/ana/timers \
  -H "Authorization: Bearer $TOKEN" \
  -d '{ "id": "digest", "repeat": { "cron": "0 9 * * 1-5", "timezone": "Europe/Lisbon" }, "text": "Send Ana her morning digest." }'
```

That's nine in the morning in Lisbon, Monday to Friday, summer and winter. `from` and `until` say when it starts and ends. Cron can't say "every two weeks", so there's also `every_minutes`, counted from `from`. If newt was down for three mornings, Ana gets one digest when it's back, not three.

Post the same `id` again to change it. `GET .../timers` lists what's set and `DELETE .../timers/check-in` cancels it.

The agent can do this itself. Set `timers = true` for it in `server.toml` and it gets a `set_timer` and a `cancel_timer` tool, so when it says "I'll check back on Thursday", it does. It writes itself a note, and gets the note back when the timer goes off. It also gets told what time it is at the start of each turn, since models don't know.

Ask it for something every Monday and it can set a timer that repeats, and cancel it when you've had enough. Each time costs a turn, so [set a daily budget](#cap-what-a-conversation-can-cost) if you're worried about that.

[Protocol 5.11](../protocol/#511-timers) has the details.

## Show progress in your app

```sh
curl -N localhost:7878/v1/agents/assistant/sessions/ana/live -H "Authorization: Bearer $TOKEN"
```

The feed is server-sent events: `received`, `turn_started`, `turn_steered`, `tool_started`, `tool_progress`, `tool_finished`, then `turn_completed` or `turn_failed`. When there's no answer, `retrying` says newt will try again and why it couldn't, like an agent core that's down, and `gave_up` says it won't. `turn_started` also says which model the turn uses and whether it started the conversation over. If a tool has to [wait for a yes](../extra-servers/#ask-before-a-tool-runs), there's an `approval_needed` too. Apart from that one, frames carry names, counts and timings, never message text, so it's safe to show "searching…" or a typing indicator from it. Resume with `Last-Event-ID` after a disconnect.

The person's replies don't come through the feed. They go out through your own tool, like `send_message`, or from the `reply` in [`newt/turn_end`](../agent-core/#do-something-after-each-turn-newtturn_end).

## Let people stop an answer

Building a stop button? Cancel the turn that's running:

```sh
curl -X POST localhost:7878/v1/agents/assistant/sessions/ana/cancel -H "Authorization: Bearer $TOKEN"
```

If your app shows the answer as it's written (`live_stream = true`), the agent remembers it up to where it stopped. So "no, shorter" works. A tool call that's already running still finishes, and what it did stays in history.

[Protocol 5.9](../protocol/#59-post-cancel) has the details.

## Cap what a conversation can cost

One conversation that goes in circles can burn a lot of tokens. Tell newt what your models cost and what a session may spend a day, both in dollars:

```toml
[models.default]
chain = ["openai"]
price = { input = 2.5, cached = 0.25, output = 15 }  # per million tokens

[agents.assistant]
max_dollars_per_day = 2
```

The turn that goes over still finishes, so nobody's left without an answer halfway. After it, new events get a `429` with `budget_reached`, and you can tell the person to come back tomorrow. Timers and events that were already waiting run then too. The day ends at midnight UTC.

`GET /v1/agents/assistant/sessions/ana` tells you what a session has `spent_today`.

## Delete a customer's data

`DELETE` removes everything newt stored for the session: its events, timers, history, checkpoints, journal and live feed. Use it when a customer leaves or asks you to erase their data, newt never deletes history on its own. If a turn is running you get a `409`, so try again once it's done.

## See also

- [Protocol, section 5](../protocol/#5-event-api-called-by-your-application): every field and status code.
- [Try a change on real conversations](../replay/).
