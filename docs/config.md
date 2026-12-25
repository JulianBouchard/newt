# Configuration

Newt reads one TOML file. The path is the `NEWT_CONFIG` environment variable, or `server.toml` in the working directory. `server.example.toml` in the repository root is a complete working example; a test parses it, so it stays valid.

Every table rejects unknown keys. Secrets are never in the file: the file holds the names of environment variables, and newt refuses to start if one is unset. A bad file fails at startup with a message naming the key.

Other environment variables:

| Variable | Default | Meaning |
|---|---|---|
| `NEWT_CONFIG` | `server.toml` | Path to the config file. |
| `RUST_LOG` | `info` | Log filter (`tracing` env-filter syntax). |
| `HOSTNAME` | `newt` | Prefix of the runner's lease owner id, which is `{HOSTNAME}-{pid}-{uuid}`. Shows up as `lease_owner` in the session status. |

At startup newt connects to Postgres and applies the files in `migrations/`, then starts listening.

## `[server]`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `listen` | socket address | required | Address the HTTP API binds to, for example `"127.0.0.1:7878"`. Plain HTTP; terminate TLS in front. `/healthz` and `/metrics` answer without auth on the same address, so keep it off the public internet or route only `/v1` to it. |

## `[database]`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `url_env` | string | none | Name of the environment variable that holds the Postgres connection URL. |
| `embedded` | path | none | Run newt's own Postgres with its data in this directory instead. |
| `redb` | path | none | Keep everything in a redb file at this path instead of Postgres. Built into the released newt; a build of your own needs the `redb` feature. |
| `sled` | path | none | Keep everything in a sled directory at this path instead of Postgres. Needs a build with the `sled` feature. |
| `memory` | boolean | `false` | Keep everything in newt's memory. Nothing reaches a disk, and every session is gone when newt stops. Good for trying newt and for tests. |
| `mod` | string | none | Keep everything in the store a mod offers, by the mod's name. The newt must be built with that mod (`newt build`, see `[mods.<name>]`). |
| `durability` | `"full"`, `"relaxed"` or `"glass"` | `"full"` with `url_env`, `"relaxed"` otherwise | What a crash can cost you, against how fast newt is. See below. |
| `max_connections` | integer, at least 1 | `10` | Size of the Postgres connection pool. newt opens every connection at startup, so a burst of sessions does not wait for the pool to grow. |

### `durability`

| Value | If newt crashes | If the machine crashes or loses power |
|---|---|---|
| `full` | Nothing is lost. | Nothing is lost. |
| `relaxed` | On Postgres nothing is lost. On redb and sled, at most the last half second is. | At most the last second is lost on Postgres, the last half second on redb and sled. |
| `glass` | As `relaxed`, and a turn that was running starts over, so what it wrote or sent happens again. | As `relaxed`, and `embedded` Postgres can be damaged for good. |

`full` waits for the disk on every commit, `relaxed` doesn't. `glass` also keeps no journal of a running turn, and runs `embedded` Postgres without `fsync`. Stopping newt normally loses nothing on any of them.

On Postgres this is `synchronous_commit` for newt's connections. redb and sled write to disk every half second and when newt stops.

### Which store

Set exactly one of `url_env`, `embedded`, `redb`, `sled`, `memory` and `mod`. On one machine `embedded` is the recommended choice: as fast as redb and sled until the machine is saturated, with its default `relaxed` durability, and a crash of newt loses nothing (see `docs/storage.md`). `redb` and `sled` are embedded key-value stores: one newt process owns the file, so they suit a single machine and never several instances, and nothing needs to run beside newt. Both keep the same sessions, leases, journal and live feed as Postgres and pass the same storage tests; the differences are in `docs/storage.md`. With `embedded`, newt downloads the Postgres 18 binaries for this platform once (zonky's builds from Maven Central, which bring their own libraries; into `~/.theseus/postgresql`, checked against their published hash), creates the database in `<embedded>/data` on the first start, runs the server on a free local port while newt runs and stops it on exit. A server left running by a newt that was killed is stopped and restarted. It is meant for one machine: several newt instances share a Postgres you run, through `url_env`. It runs with `fsync` on, so an OS crash cannot corrupt it; its speed comes from `durability = "relaxed"`, the default for it. Postgres refuses to run as root, so neither does `embedded`; the Docker setup in `deploy/` uses its own Postgres container. Builds without the default `embedded-postgres` feature reject `embedded`.

The pool serves event accepts, turn starts and commits, journal writes, the sweeper and live feeds. Journal writes and live frames of busy sessions share statements, at most two statements of each kind at a time however many sessions are busy. Live feeds share one connection that listens; everything else holds one for a short statement or transaction. With a database on the same machine the default is enough: at 1,000 busy sessions a pool of 40 ran no more turns than 10 and took 400 MiB more memory. Raise it when the database is far away and hundreds of sessions start in the same second, up to what your Postgres allows (`max_connections` there is 100 by default, shared by every newt instance).

## `[events]`

Optional. The JSONL event file, used for local runs, sims and `newt-report`.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `jsonl` | path | none | Append one JSON line per event to this file. No file is written when it is unset. |
| `capture_content` | boolean | `false` | Keep message content (model input and output) in the file. When `false`, content is removed and only fingerprints, sizes, timings and usage remain. |

## `[runner]`

| Key | Type | Default | Meaning |
|---|---|---|---|
| `max_sessions` | integer, at least 1 | `64` | Sessions this process runs turns for at once. Others wait. |
| `reserved_interactive` | integer, less than `max_sessions` | a quarter of `max_sessions`, at least 1 (0 when `max_sessions` is 1) | Slots only interactive turns may use. Turns whose events are all `background` priority (protocol 5.1) share the other `max_sessions - reserved_interactive` slots (at least one), so a burst of background work never fills the process and leaves a live chat waiting. An interactive turn can use every slot. |
| `max_waiting` | integer, at least 1 | `4 * max_sessions` | Woken sessions that may wait for a slot at once. A wake past it is dropped and the session stays in its inbox until the next sweep (every second) finds it again, oldest first, so a burst of notifications cannot pile up unbounded tasks. Counted in `newt_wakes_dropped_total` (protocol 5.10). |
| `cache_key_buckets` | integer, at least 1, or `"auto"` | `"auto"` | How many prompt cache keys the sessions of one agent share. See below. |
| `give_up_after` | integer, at least 1 | `5` | Failed attempts after which a turn with no effects is given up and its events dead-lettered. Taking over a turn that never finished, as a crash mid-turn leaves it, counts as an attempt; a turn with an outward call is never given up. A mod that sets the failure policy decides in its place, and setting both stops newt at startup. |
| `private_image_urls` | boolean | `false` | Whether an event's `images` (protocol 5.1) may lead to an address inside newt's own network: loopback, private, link-local and the like. Off, newt refuses those, also after a redirect or a DNS lookup, as image URLs often come from the people the agent talks to. Turn it on when your own storage has such an address, as in local development. |

### `cache_key_buckets`

For `openai-responses` routes newt sends `prompt_cache_key = "{agent}/{n}"`. Anthropic routes do not use it.

Sessions of one agent share the same system prompt and tools. With one key, a brand-new session can reuse the cached system prompt that every other session has already written, so its first call is not a full miss. The cost: OpenAI spreads one key across more machines once it receives more than roughly 15 requests a minute, and a request that lands on another machine misses the cache. So each key should carry as much traffic as it can without passing that rate.

With `"auto"` newt counts each agent's model calls over the last minute and keeps every key under 12 calls a minute: it adds keys as soon as the rate needs them, up to 256 (about 3,000 calls a minute), and gives them up only after the rate has stayed low for 10 minutes, so a quiet minute does not reshuffle sessions. An agent starts with one key. A number fixes the count instead. Either way `n` comes from the session key by jump consistent hashing: a session keeps its key while the count holds, and going from n to n + 1 keys moves only one session in n + 1. A session that used its key in the last 10 minutes, while the provider still holds its prefix, keeps that key when keys are added, unless the key itself passed 12 calls in the last minute: new, idle and crowded sessions take their hashed key, and no other session moves.

### Fixed runner settings

These are constants in `RunnerConfig::default()` (`crates/newt-server/src/runner/mod.rs`) and the default failure policy, `GiveUpAfter` (`crates/newt-server/src/runner/failures.rs`), not config keys:

| Setting | Value |
|---|---|
| Lease TTL | 30 s. A heartbeat renews running leases every 10 s. |
| Sweep interval | 1 s. Each sweep wakes up to 100 sessions with pending events and no live lease. |
| Retry backoff after a failed turn | 2 s doubling per failed attempt, capped at 300 s. |
| Shutdown grace period | 8 s, then running turns are cancelled and given 5 s more. |

## `[retention]`

Optional. newt deletes rows that only serve operations once they are old. History and checkpoints are the agent's memory and are never deleted on their own: delete a whole session with `DELETE /v1/agents/{agent}/sessions/{key}` (`docs/protocol.md`, 5.6).

| Key | Type | Default | Meaning |
|---|---|---|---|
| `inbox_days` | integer | `30` | Keep events this many days after the turn that consumed them committed, dead-lettered ones included. A repeat of an event id is recognised for as long as the event is kept. `0` keeps them forever. |
| `live_days` | integer | `7` | Keep live feed frames this many days. `0` keeps them forever. |

Each instance prunes once at start and then every hour, in batches of 5,000 rows.

## `[routes.<name>]`

A route is one way to reach one model.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `protocol` | `"anthropic-messages"`, `"openai-responses"`, `"openai-chat"` or a mod's name | required | The wire protocol. `openai-chat` is Chat Completions, which vLLM, Ollama, OpenRouter, Together, Groq and most other hosts speak; it carries no reasoning between calls and sends no `prompt_cache_key`. Any other name is a provider a mod built into this newt offers; newt hands it the route's `model`, `base_url`, key and headers. |
| `model` | string | required | The provider's model id, sent in the request. |
| `base_url` | string | required | Must start with `http://` or `https://`. Newt appends `/v1/messages` for `anthropic-messages` (so use `https://api.anthropic.com`), `/responses` for `openai-responses` (so use `https://api.openai.com/v1`) and `/chat/completions` for `openai-chat` (for example `http://localhost:11434/v1` for Ollama, `https://openrouter.ai/api/v1` for OpenRouter). |
| `key_env` | string | required | Name of the environment variable that holds the API key. |
| `api_key_header` | string | none | Header that carries the key. By default `anthropic-messages` sends `x-api-key` and `openai-responses` sends `Authorization: Bearer`. Set it for gateways that use another header, such as `api-key`. A route on a mod's protocol refuses it; the mod decides how the key is sent. |
| `headers_env` | string | none | Name of an environment variable holding extra request headers as `name=value,name=value`, sent on every call next to the key, for gateways that admit a request only with a second header such as an internal token. The header that carries the key is refused here; set it with `key_env`. Values are never logged. Must be set if named. |
| `max_concurrent` | integer, at least 1 | required | Model calls in flight on this route. Further calls wait. Calls from background-priority turns may use at most `max_concurrent - 1` of the slots (at least 1), which keeps a slot free for interactive turns. |
| `replay_reasoning` | bool | `true` | `openai-responses` only. Newt asks for encrypted reasoning and sends it back on the next call of the turn. Set `false` for a gateway that can answer two calls from different backends (for example a pool of accounts, or overflow to another provider), which reject each other's encrypted reasoning with `invalid_encrypted_content`. |

Anthropic requests also send `anthropic-version: 2023-06-01`. Connect timeout is 10 s, a stream that goes silent for 300 s fails, and any one model call has a 10 minute deadline. These are constants.

## `[models.<alias>]`

A model alias is the name an agent core declares in its `model` setting, and a `newt/turn` result names in its `model` field to pick another model for one turn (`docs/protocol.md` 1.2, 1.3). The agent core picks the alias; `server.toml` decides which providers it means.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `chain` | array of route names | required | Routes to try, in order. Must be non-empty, and every name must be a route. |
| `price` | `{ input, cached, output }` | none | What the model costs, in dollars per million tokens: input read fresh, input read from the cache, and output with reasoning. Used only for `max_dollars_per_day`, which needs it on every model. One price for the whole chain, so give the highest when its routes differ. |

Each call tries the first route; a retryable failure (a network error, a timeout or deadline, HTTP 408, 409, 429 or 5xx, or an `overloaded`, `api`, `rate_limit` or `server` error from the provider) that happens before any output has streamed gets one more try on the same route after a 200 ms pause, then moves to the next route. A failure after output has started streaming is not retried, because the live feed has already shown it.

## `[agents.<name>]`

An agent is the name in the event API path (`/v1/agents/{name}/...`).

| Key | Type | Default | Meaning |
|---|---|---|---|
| `mcp` | string | required | The agent core, the MCP server that is the agent: its instructions, model and settings, tools, skills, pages and extra servers (`docs/protocol.md` section 1). `https://…` or `http://…` for one reached over Streamable HTTP, or `stdio:<command>` for one newt runs itself and talks to over stdin and stdout. |
| `token_env` | string | required | Name of the environment variable that holds the agent's token. It must be set and non-empty. The same token authenticates callers of the event API, and newt sends it to the agent core over HTTP. It is never sent to extra servers, nor over stdio. |
| `live_meta` | bool | `false` | Put each event's `meta` on its `received` frame in the live feed (protocol 5.3), so an app following the feed can show who sent what before the turn commits. Off by default because the live feed then carries whatever your app put in `meta`. |
| `live_stream` | bool | `false` | Stream the model's output on the live feed (protocol 5.3): the answer text as `text_delta` frames and each tool call's arguments as `tool_input_delta` frames, plus the full `tool_input` of every call and slim `model_call_started` / `model_call_finished` frames that mark each model call. A chat UI can show the answer, or a `send_message` tool's `text`, as it is written instead of when the turn ends. It also enables `POST .../chat` (protocol 5.7). Reasoning is never streamed. Off by default because the live feed then carries message text and tool arguments. |
| `max_pending_events` | integer, at least 1 | `100` | Unconsumed events one session of this agent may hold. `POST .../events` past it answers 429 with `Retry-After` (protocol 5.1) until a turn consumes some; a repeat of an event already held is still answered as a duplicate. |
| `memory` | `"none"`, `"remember"`, `"notes"` or `"notes+"` | `"remember"` | What the agent keeps besides the conversation. See below. |
| `timers` | bool | `false` | Give the agent `set_timer` and `cancel_timer`, to wake its own session later, and open each of its turns with the time and the timers it has set (protocol 5.11). Your app can set timers whether or not this is on. |
| `max_dollars_per_day` | number above 0 | none | What one session may spend on models a day, UTC, counted from each model's `price`. The turn that reaches it still finishes. After it, `POST .../events` answers 429 `budget_reached` until midnight UTC (protocol 5.1), and what is already in the inbox, retries and timers wait until then too. Raising it takes effect within five minutes of the restart. Counted: turns, failed ones as well, compaction and memory reviews. Not counted: a turn newt crashed in. A fork starts at 0, and so does a session deleted and made again. |
| `dry_run` | table of strings | none | Set, even empty (`[agents.<name>.dry_run]`), the agent acts for show: its `ephemeral` tools run, and its `durable` and `outward` tools are never called and answer `Done.` For trying a prompt or model on real conversations with `newt eval` or `newt-replay`. Below. |

### `memory`

| Value | What the agent gets |
|---|---|
| `none` | No memory tool. |
| `remember` | A `remember` tool that saves one fact into history. When newt sums up a long conversation, the facts are summed up with it. |
| `notes` | A `memory` tool that edits two texts: a profile of the person (up to 1,375 characters) and notes (up to 2,200). An edit that goes past a limit is refused. |
| `notes+` | The same, plus a `search_history` tool that finds messages anywhere in the conversation since its last reset, and a review of the notes every ten turns. |

Notes are kept outside history. When newt sums up the conversation it copies them word for word, so they never fade. They belong to one session, so one person's notes never reach another.

A review runs after the tenth turn is committed. The model reads the conversation again and brings the notes up to date, in at most six model calls that mostly hit the prompt cache. Nothing it says is sent or kept, and it can't use your servers' tools or a mod's. Events that arrive meanwhile wait for it. In the event log and in traces it's a turn with no events.

### `[agents.<name>.dry_run]`

```toml
[agents.assistant-canary.dry_run]
create_invoice = "Created invoice 41 for $120."
```

Each key is a tool and its value what every call of it answers, with the tool never called, whatever its retention. Give an answer to a tool whose result the agent goes on to use, and to an `ephemeral` tool that is slow, costs money or has an effect after all.

An agent on a dry run also:

- is not told how its turns end: newt sends no `newt/turn_end`.
- has the real session's name when its session is a copy. In a session called `ana~2`, `newt/turn` and `newt/session` say `ana`, so the agent core gives it what it would give `ana`. Everything from the first `~` on is dropped.

Newt's own tools (`remember`, `memory`, `set_timer`) work as always, on the copy. The tools of a mod run for real.

## `[tracing]`

Optional. Without this table, no traces are exported. With it, newt exports one trace per turn over OTLP/HTTP as JSON.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `endpoint` | string | required | OTLP traces URL; must start with `http://` or `https://`. |
| `profile` | `"generic"` or `"langfuse"` | `"generic"` | `"langfuse"` also sets Langfuse's session, observation types and usage details. |
| `headers_env` | string | none | Name of an environment variable holding request headers as `name=value,name=value`. For Langfuse: `Authorization=Basic <base64 public:secret>,x-langfuse-ingestion-version=4`. Must be set if named. |
| `capture_content` | boolean | `true` | Export the messages new to each model call and its response. When `false`, only timings, token counts and tool names are exported, the session key in `gen_ai.conversation.id` is hashed, and error text becomes `failed`. Note the default differs from `[events] capture_content`. |
| `service_name` | string | `"newt"` | The `service.name` resource attribute. |

Span ids derive from the session, turn and call, so exporting the same turn twice overwrites rather than duplicates. Export runs off the turn's path and drops events when it falls behind.

## `[mods.<name>]`

Optional. The settings of a mod built into this newt, one table per mod, named after it. A mod with no table runs with its defaults; a mod whose settings have no defaults needs its table. A table that no built-in mod reads stops newt at startup, so a typo in a mod's name never goes unnoticed. The stock `newt` has no mods: `newt build` makes one that does, as the Mods page of the docs shows.

```toml
[mods.clock]
utc_offset = "+01:00"
```

## Example

```toml
server = { listen = "127.0.0.1:7878" }
database = { url_env = "NEWT_DATABASE_URL", max_connections = 10 }
events = { jsonl = "newt-events.jsonl" }
runner = { max_sessions = 64, cache_key_buckets = "auto" }
retention = { inbox_days = 30, live_days = 7 }

[routes.openai]
protocol = "openai-responses"
model = "gpt-6.1-terra"
base_url = "https://api.openai.com/v1"
key_env = "OPENAI_API_KEY"
max_concurrent = 6

[routes.anthropic]
protocol = "anthropic-messages"
model = "claude-opus-5-5"
base_url = "https://api.anthropic.com"
key_env = "ANTHROPIC_API_KEY"
max_concurrent = 6

[models.default]
chain = ["openai", "anthropic"]

[agents.assistant]
mcp = "http://localhost:4000/mcp"
token_env = "ASSISTANT_TOKEN"

[agents.tasks]
mcp = "stdio:node ./tasks-agent/server.js"
token_env = "TASKS_TOKEN"

[tracing]
endpoint = "https://cloud.langfuse.com/api/public/otel/v1/traces"
profile = "langfuse"
headers_env = "NEWT_OTLP_HEADERS"
capture_content = true
```
