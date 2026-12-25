# Storage

newt keeps each session's inbox, lease, turn journal, history, checkpoints, notes and live feed in one store. Everything that reads or writes them goes through the `Storage` trait in `newt_server::store`; the runner and the HTTP API hold a `Store`, a cloneable handle on any backend. Four backends ship:

| Backend | `[database]` | Build | Processes |
|---|---|---|---|
| Postgres (`store::postgres`) | `url_env = "..."` or `embedded = "dir"` | default | any number sharing one database |
| redb (`store::kv::redb`) | `redb = "path/newt.redb"` | in the released newt; `--features redb` | one |
| sled (`store::kv::sled`) | `sled = "path/newt.sled"` | `--features sled` | one |
| Memory (`store::kv::memory`) | `memory = true` | default | one |

## The trait

`Storage` is about 35 methods, one per thing the runner or the API needs: accept an event, claim a lease, read the next turn's work, begin a turn, append to its journal, commit it, compact, back off, deliver turn-ends, page the live feed, fork, prune, delete. Each takes plain arguments and returns a boxed future that owns them, so the trait is object-safe (`Store` is an `Arc<dyn Storage>`) and the runner can spawn its calls. A write that names a `Lease` happens only while that lease is still held at its epoch, which is what fences a turn that lost its lease.

`listen()` subscribes to notifications: new inbox events, live frames and cancel requests. Postgres sends them with `pg_notify`, so every instance sharing the database hears them; the embedded backends keep them in the process.

`tests/storage_contract.rs` is the definition the trait's docs describe: the scenarios that go through `Storage` only, run against every backend built in. A new backend is done when they pass.

## The embedded backends

redb, sled and the memory store share one implementation, `store::kv::KvStore`. It holds newt's semantics, written once, over an `Engine` that only gets, puts, deletes and scans keys in one ordered keyspace inside a transaction that commits all or nothing. A key is a table tag, the session's agent and key (length-prefixed), and the row's own id as an order-preserving number, so a session's rows sit together and a prefix scan reads them in order. Rows are JSON. Two small indexes stand in for Postgres ones: the unconsumed inbox ids per session, and each event id's inbox row.

- **redb**: a batch is one redb write transaction; reads are snapshots that never wait for a writer.
- **sled** has no transaction that can scan, so a batch collects its changes in memory over the tree and applies them as one atomic sled batch. Applying takes a lock that reads take too, so a read of several keys never sees half a batch.

**Group commit.** A durable commit (`durability = "full"`) is a flush to disk, and on macOS that is `F_FULLFSYNC`, about 3.5 ms. One flush per write caps a store at a few hundred writes a second, and a turn makes six durable writes (accept, claim, read the work, begin, commit, release). So writes commit in groups, as Postgres's WAL does: one writer thread per store owns the write transactions, and a write hands it its body and awaits the answer without holding a thread. The writer takes every write queued, runs their bodies one after another in one batch and commits it once; every write that arrives while it flushes joins the next batch, however many there are. A lone write commits at once, so a quiet store waits for nothing. A write whose body fails or panics has its own changes undone from the batch (each write remembers what the keys it touches held before it) and the rest commit. Reads run on tokio's blocking threads, at most 128 at once. `cargo run --release -p newt-server --features redb,sled,kv-profile --example store_burst -- redb 200 3` runs the store calls of 200 turns at once with no model and prints where the time went.

Adding an engine means implementing `Engine` (`read`, `begin`), `Batch` (`commit`) and `Read`/`Write` (`get`, `range`, `put`, `delete`) for it: about 150 lines.

## Durability

`[database] durability` chooses whether a commit waits for the disk, on every backend:

- **`full`** (the default with `url_env`): every commit is on disk before newt goes on. Postgres commits with `synchronous_commit = on`; redb and sled flush each group commit.
- **`relaxed`** (the default for `embedded`, `redb` and `sled`): commits return without waiting, and a crash leaves the store consistent as of an earlier commit. What a crash can lose depends on where the commits wait for their flush:
  - Postgres (`embedded` or `url_env`) commits with `synchronous_commit = off`: the commit is in Postgres's WAL buffers, in Postgres's own process, and its WAL writer writes it out within about 0.2 to 0.6 s. A crash of newt alone loses nothing; an OS crash or power cut loses at most those last commits, and so does a crash that takes `embedded` Postgres down with newt, such as a container killed with `kill -9`.
  - redb commits with `Durability::None` and sled without a flush: the newest commits are in newt's own memory until a background thread flushes them, every half second and on shutdown. Any crash of newt (a panic, the OOM killer, `kill -9`) loses at most that last half second, and so does an OS crash. In a test that posted 20 events and killed newt at once, redb kept none and sled 7; `embedded` Postgres kept all 20.

- **`glass`**: the least protection newt has, for the most speed. `relaxed`, plus:
  - No turn journal. A turn writes nothing while it runs, and no call waits for the store. A crash runs an unfinished turn again from its events: the model is asked from the start and its writes and sends happen again, with nothing telling it the first run happened.
  - `embedded` Postgres runs with `fsync` and `full_page_writes` off, so an OS crash or power cut can corrupt the database, not just lose its last commits.
  - Kept: a turn still commits all or nothing, leases still keep one turn per session, and redb and sled still flush every half second and on shutdown, so a clean stop loses nothing.

Whatever the setting, the writes Postgres always makes with `synchronous_commit` off (journal batches that are not `durable`, live feed frames) do not wait for the disk on any backend.

Except with `glass`, whatever a crash of newt loses, it never makes a durable or outward tool call run twice under a new id. Before such a call runs, newt flushes the store, so the model response that asked for it outlives newt's process: redb and sled flush, and `embedded` Postgres flushes its WAL (a Postgres server of its own already outlives newt, but with `relaxed` a crash of its machine can still lose that response). Calls that ask at the same moment share one flush. After a crash newt resumes the turn from that response, so a call that may have run runs again with its own idempotency key, or an outward one is reported as possibly sent. Up to 2.7.1 newt did not flush there, and a crash that took the store down mid-turn asked the model again and ran every write of the step again under new ids, on `full` too. `glass` skips it along with the journal itself.

Only `glass` turns `fsync` off. An OS crash can then corrupt the whole database instead of losing its last commits. `embedded` used to run that way by default (the crate that runs it starts Postgres with `-F`); it now runs with fsync on unless `glass` asks for the risk.

What a flush costs depends on the platform. On macOS redb and sled flush with `F_FULLFSYNC`, which waits for the drive itself, about 3.5 ms; Postgres's default there is a plain `fsync`, which returns once the drive has the data in its cache, about 0.03 ms. So on a Mac `full` costs redb and sled far more than Postgres, and promises more. On Linux all three flush with `fsync`/`fdatasync`.

`store_burst`, one session running turns back to back (time to the turn's first model call, from four store calls) and 200 sessions at once (3 rounds), on the same Mac:

| | redb | sled | Postgres `embedded` | Postgres in OrbStack |
|---|---|---|---|---|
| `full`, 1 session: turn start p50 / p90 | 15.0 / 19.9 ms | 19.9 / 27.0 ms | 1.6 / 3.0 ms | 6.3 / 10.8 ms |
| `relaxed`, 1 session: turn start p50 / p90 | 0.2 / 0.3 ms | 0.3 / 0.7 ms | 0.9 / 2.2 ms | 1.6 / 3.5 ms |
| `full`, 200 sessions: wall time, turn start p90 | 0.50 s, 77 ms | 0.66 s, 82 ms | 0.23 s, 32 ms | 0.97 s, 212 ms |
| `relaxed`, 200 sessions: wall time, turn start p90 | 0.22 s, 28 ms | 0.18 s, 20 ms | 0.24 s, 27 ms | 0.50 s, 98 ms |

With `relaxed`, a turn on redb or sled starts in a fraction of a millisecond of store time: the store runs in newt's process, with no connection or round trip.

## The store alone

`examples/store_burst`: 200 sessions post at once and run their turn's store calls back to back, 3 rounds, no model and no tools (8,400 store writes, 3,600 of them durable), with `durability = "full"`.

| | Postgres | redb, one flush per write | redb, group commit | sled, one flush per write | sled, group commit |
|---|---|---|---|---|---|
| Wall time | 2.8 s | 13.7 s | 0.49 s | 48.5 s | 0.80 s |
| Commits to disk | | 3,600 | 82 | 3,600 | 98 |
| Turn's first four calls p50 / p90 | 549 / 1,281 ms | 2,588 / 2,898 ms | 49 / 67 ms | 4,367 / 6,898 ms | 82 / 86 ms |

Without group commit, redb spent 13.3 of its 13.7 s in 3.7 ms flushes and 0.2 s on everything else, and sled's batches queued behind its own flushes. Postgres here is limited by its pool of 20 connections, which the binary's default (10) would halve.

## Throughput

`store_burst` with `NEWT_STORE_SECONDS=10`: N sessions each run turns back to back for 10 seconds, every turn in a new session (14 store calls: accept, claim, read the work, begin, four journal batches and four live frames, commit, release), no model. Turns per second, on the same Mac with a load average around 12 from other work:

| Concurrency | 1 | 10 | 50 | 200 | 1,000 |
|---|---|---|---|---|---|
| `embedded`, `relaxed` | 672 | 2,759 | 2,789 | 2,774 | 2,614 |
| `embedded`, `full` | 707 | 2,462 | 2,754 | 2,528 | 2,363 |
| redb, `relaxed` | 1,665 | 2,392 | 2,715 | 2,345 | 2,449 |
| redb, `full` | 44 | 114 | 359 | 953 | 1,197 |
| sled, `relaxed` | 19 | 76 | 388 | 1,222 | 2,667 |
| Postgres in OrbStack, `full` | 132 | 352 | 357 | 352 | 538 |

Turn p99 at 200 sessions: `embedded` about 100 ms, redb `relaxed` 209 ms, redb `full` 264 ms.

The table predates the writer thread. While every store call ran on a blocking thread and at most 128 ran at once (below, At 1,000 sessions), a group commit took at most 128 writes, and redb `full` at 1,000 sessions did 642 turns a second; `relaxed` did 2,220. With the writer thread, on 2026-12-07 with a load average of 6 to 9, redb `full` did 43 turns a second at 1 session, 164 at 10 and 1,921 at 1,000; `relaxed` did 4,066 at 1,000.

- Every store tops out near 2,500 to 2,800 turns a second, about 38,000 store calls. Stores as different as these meeting at one ceiling points at something they share, most likely the laptop's CPU, which the harness and other work were using too; a quiet machine is needed to find each store's own limit.
- `embedded` reaches it with 10 sessions, `full` or `relaxed`: Postgres group-commits its WAL, and on macOS its default flush does not wait for the drive. redb `relaxed` is the fastest for one session (0.4 ms a turn) since it has no round trip to another process.
- redb `full` pays `F_FULLFSYNC` on every group commit and climbs only as batches grow.
- sled stalls: a single turn waited up to 2 minutes behind sled's own flush at low concurrency, so its low-concurrency numbers are those stalls.
- Postgres in OrbStack stays near 350 turns a second: every call crosses into the VM.

## Under load

`scripts/bench.sh`'s workload (fake model, mock app, driver; no provider) with each backend at its default durability, 200 sessions and 3 turns, on an Apple M5 Pro (15 cores, 24 GB) on 2026-12-06: Postgres 18 in OrbStack through `url_env` (`full`), `embedded` Postgres, redb and sled (`relaxed`), each with a fresh store. Other work on the machine left a load average of 4 to 16 during the runs, so read single milliseconds as noise. Every run completed 600 of 600 turns with no failures and 3,891 model calls; the one warning in each is the mock app's 90-second tool timeout.

**Steady** (sessions start over 60 s, a person pauses 20 to 90 s between messages):

| | Postgres, `full` | `embedded`, `relaxed` | redb, `relaxed` | sled, `relaxed` |
|---|---|---|---|---|
| Read receipt p50 / p90 / p99 | 5 / 10 / 24 ms | 1 / 1 / 4 ms | 0 / 1 / 5 ms | 0 / 1 / 11 ms |
| Event to turn start p50 / p90 / p99 | 15 / 23 / 39 ms | 2 / 4 / 10 ms | 1 / 2 / 10 ms | 1 / 2 / 24 ms |
| newt CPU time | 0:22 | 0:15 | 0:19 | 0:29 |
| newt resident memory | 23 MiB | 23 MiB | 24 MiB | 28 MiB |
| Store on disk | 20 MB | 93 MB | 17 MB | 15 MB |

**Burst** (every session posts at once, then 2 s after each turn):

| | Postgres, `full` | `embedded`, `relaxed` | redb, `relaxed` | sled, `relaxed` |
|---|---|---|---|---|
| Read receipt p50 / p90 / p99 | 5 / 311 / 350 ms | 1 / 17 / 18 ms | 1 / 20 / 21 ms | 1 / 12 / 104 ms |
| Event to turn start p50 / p90 / p99 | 15 / 480 / 482 ms | 2 / 87 / 91 ms | 2 / 81 / 86 ms | 2 / 34 / 106 ms |
| newt CPU time | 0:16 | 0:12 | 0:21 | 0:28 |
| newt resident memory | 30 MiB | 29 MiB | 33 MiB | 63 MiB |

With `full` and before group commit, the same burst started turns at p90 2,695 ms on redb and 8,354 ms on sled; with `full` and group commit, at 78 and 88 ms.

newt's CPU and memory include the store for redb and sled, which run inside newt; Postgres's own CPU and memory, `embedded` included, are in their own processes and not counted. The `embedded` data directory is mostly Postgres's own catalog and WAL, which is why it is the largest on disk.

The background flush runs beside writes: sled's `flush()` can take seconds now and then, and while it went through group commit every write waited for it (steady p99 2,112 ms on sled); flushing outside the group brought that to 24 ms.

## At 1,000 sessions

The same workload in a Linux container on the same Mac (OrbStack), 2 GB, store files inside the container, `[runner] max_sessions = 1000`, one run per cell, on 2026-12-06 and 12-07. The 12-06 runs were labelled 2 CPUs, but their CPU set gave the container 1 CPU; 12-07 repeated the saturation set on 2 real CPUs. "Peak memory" is the container's: newt, the page cache of its files, and for `embedded` Postgres too.

**Real speed** (1,000 sessions, three turns each, starts over 60 s, 20 to 90 s between turns; about 7.6 turns a second; 1 CPU). Every cell completed 3,000 of 3,000 turns:

| | `embedded`, `relaxed` | redb, `relaxed` | redb, `full` |
|---|---|---|---|
| newt time per turn p50 / p99 | 230 / 1,046 ms | 246 / 1,076 ms | 248 / 1,040 ms |
| Turn start p99 | 21 ms | 67 ms | 129 ms |
| CPU per turn | 32 ms | 29 ms | 28 ms |
| Peak memory | 546 MiB | 499 MiB | 505 MiB |
| Peak memory, after the memory fixes below | 483 MiB | 436 MiB | 429 MiB |

**Saturation** (model and tools 1,000 times faster than real, no waits, 1,000 sessions of ten turns each, 2 CPUs; not real speed), on 2026-12-22, before and after the changes of 2.9.0 (request bodies written from the prompt, jemalloc, statements shared between sessions, less work on the embedded stores' writer thread). The mean of three rounds; a round's turns a second were within 8% of its mean:

| | Turns a second | CPU per turn | Event to turn start p50 | Event to turn end p50 | Peak memory |
|---|---|---|---|---|---|
| `embedded`, `full` | 106 → 217 | 14.5 → 7.8 ms | 2,183 → 389 ms | 8.1 → 3.6 s | 1,399 → 1,724 MiB |
| `embedded`, `relaxed` | 117 → 218 | 14.1 → 8.4 ms | 1,993 → 28 ms | 7.4 → 3.7 s | 1,429 → 1,772 MiB |
| `embedded`, `glass` | 168 → 245 | 9.8 → 7.5 ms | 3,127 → 25 ms | 5.4 → 3.3 s | 1,296 → 1,529 MiB |
| redb, `full` | 148 → 266 | 10.1 → 6.1 ms | 101 → 370 ms | 5.1 → 2.9 s | 1,238 → 1,453 MiB |
| redb, `relaxed` | 157 → 258 | 10.0 → 6.2 ms | 39 → 186 ms | 5.2 → 3.0 s | 1,280 → 1,546 MiB |
| redb, `glass` | 163 → 287 | 9.3 → 5.7 ms | 20 → 27 ms | 4.8 → 2.8 s | 1,229 → 1,567 MiB |
| memory, `relaxed` | 161 → 292 | 9.5 → 5.5 ms | 18 → 14 ms | 5.1 → 2.6 s | 1,105 → 1,238 MiB |
| memory, `glass` | 167 → 297 | 9.1 → 5.3 ms | 17 → 13 ms | 4.9 → 2.6 s | 1,097 → 1,318 MiB |

- The peak is the container's: of `embedded`'s, 0.55 to 1 GiB was the page cache of its files, which Linux gives back under pressure. newt and Postgres themselves grew by 150 to 330 MiB: about twice the turns run a second, and jemalloc keeps freed pages for a while. `_RJEM_MALLOC_CONF=narenas:1` held `embedded` 300 MiB lower in one run, at a third fewer turns a second.
- redb with a journal starts turns later than before when saturated, though they end sooner. The memory store writes the same journal through the same single writer thread and does not show it, so the time goes into redb's own work for each commit. Reading a turn's work from a snapshot and encoding its journal before the write is queued took a quarter off it.
- `embedded` with `full` ran as many turns as with `relaxed` here, but took 77 ms instead of 7 to confirm an event at the median. A flush inside this virtual machine is cheaper than on most disks.
- A pool of 40 connections instead of 10 ran no more turns and took 400 MiB more.
- A few runs lost sessions because the load driver could not open all 1,000 live feeds at once; it happened with both versions, and none of the turns that ran failed.

The same set before that, on 2026-12-06 and 12-07, in turns a second:

| | 10 sessions, 1 CPU | 100, 1 CPU | 1,000, 1 CPU | 1,000, 1 CPU, after the fixes | 1,000, 2 CPUs, after the fixes |
|---|---|---|---|---|---|
| `embedded`, `relaxed` | 26.5 | 77.7 | 64.7 | 48.3 | 113.3 |
| redb, `relaxed` | 25.0 | 73.1 | 61.3 | 59.9 | 117.5 |
| redb, `full` | 24.4 | 77.8 | 31.2 | 48.9 | 98.9 |

- At real speed the three are level on time per turn; `embedded` starts turns fastest at p99.
- At 1,000 sessions on 1 CPU the container peaked at 1.4 to 1.6 GiB of its 2 GiB. On the Mac without a container, newt's own peak was 1,544 MiB on redb and 952 MiB on `embedded`, and three things held it, found with macOS's allocation stacks:
  - Each watched session kept its newest 256 live frames as parsed JSON, about 230 MiB for 1,000 watched sessions in 2.5 million allocations. Frames are now kept as the JSON text a feed sends.
  - Every redb and sled call ran on its own blocking thread, and a write waiting for its group held its thread: 1,056 threads, each with its stack. Writes now wait for one writer thread without holding one, and at most 128 reads run at once.
  - redb's page cache defaults to 1 GiB, so memory grew with the file. It is now 64 MiB, which cost no throughput.
- After the fixes, newt's own peak on the Mac was 660 MiB on `embedded` and 836 MiB on redb, with 151 threads instead of over 1,000; the container on 1 CPU peaked 300 to 460 MiB lower, and redb `full` went from 31 to 49 turns a second.
- On 2 CPUs newt used 1.5 to 1.7 of them and the rate doubled; the container still peaked at 1.2 to 1.4 GiB, as more turns are in flight at once.
- `kill -9` was not measured in these runs; the counts under Durability stand.

## Choosing one

**Postgres through `url_env`**
- The only one several newt instances can share: leases fence across machines and `pg_notify` reaches every instance.
- `full` by default: every commit on disk. The slowest here, from the round trip to a server and waiting for the disk; under a burst it also waits for its connection pool (20 here, 10 by default).
- A server to run, back up and upgrade.

**`embedded` Postgres**
- One machine, nothing to install; Postgres runs as newt's child process. Within a millisecond or two of redb, with the least newt CPU (Postgres's own is not counted).
- `relaxed` by default and fsync on: a crash of newt alone loses nothing; an OS crash, or one that takes the container down with newt, at most the last commits.
- The largest on disk and a second process; the Postgres binaries are downloaded on the first start.

**redb**
- One file inside newt's process: the fastest in steady use and as fast as `embedded` under a burst.
- With `relaxed`, any crash of newt loses the last half second of commits, accepted events included; with `full` nothing, at about 4 ms per write on a Mac, and at 1,000 busy sessions as many turns a second as `relaxed`.
- Maintained, pure Rust, real write transactions, reads that never wait for a writer.
- One process only.

**`memory`**
- Nothing on disk: every session, history and journal entry is gone when newt stops. Nothing to install or open.
- With `glass`, nothing a turn does waits for a disk: the glass cannon.
- One process only.

**sled**
- As fast as redb at the median; a longer tail (its flushes and a lock reads share with writes) and twice redb's memory under a burst.
- 0.34.7 (2021) is its last stable release, the 1.0 line is still alpha, and it pulls two crates RustSec marks unmaintained (`fxhash`, `instant`), which `cargo deny` would flag in a build with the feature.
- One process only.

For one machine, `embedded`, which `server.example.toml` uses: within a millisecond or two of redb, and a crash of newt alone loses nothing. redb with `relaxed` when you want the last millisecond and the last half second may go on a crash. For more than one instance, or every commit on disk, Postgres.
