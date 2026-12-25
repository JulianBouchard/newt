//! `newt eval`: real conversations run again on an agent, each with checks
//! on what the turn did. The conversations stay in newt, so a case names a
//! session and a turn; each run gets its own copy, deleted afterwards.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail, ensure};
use futures_util::stream::{self, StreamExt};
use newt_providers::sse::SseParser;
use newt_server::client::{Client, SessionRef, Turn};
use serde::Deserialize;

const USAGE: &str = "usage: newt eval [--url URL] [--token-env NAME] [--real] FILE
FILE         the cases, as TOML: https://newt.julianbouchard.com/replay/
--url        the running newt, http://127.0.0.1:7878 by default
--token-env  the variable with the agents' token, NEWT_TOKEN by default
--real       allow an agent that is not on a dry run: every run calls its tools for real";

/// Runs of one case that are under way at once.
const AT_ONCE: usize = 4;

/// The file `newt eval` reads.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Suite {
    /// The agent the cases run on.
    agent: String,
    #[serde(rename = "case")]
    cases: Vec<Case>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    name: String,
    /// The real conversation, `agent/key`. Without it the case starts empty.
    from: Option<String>,
    /// The turn of `from` to run again, counted from 0. Without it `event`
    /// comes after the whole conversation.
    turn: Option<usize>,
    /// What the person says now. Without it the turn's own events are sent.
    event: Option<String>,
    /// Tools the turn must call.
    #[serde(default)]
    calls: Vec<String>,
    /// Tools the turn must not call.
    #[serde(default)]
    never_calls: Vec<String>,
    /// What must appear in its replies or in the calls that history keeps,
    /// in any case.
    #[serde(default)]
    says: Vec<String>,
    #[serde(default)]
    never_says: Vec<String>,
    #[serde(default = "once")]
    runs: usize,
    /// How many runs must pass; all of them by default.
    passes: Option<usize>,
}

const fn once() -> usize {
    1
}

/// What one run did: every tool it called, and all it said and wrote.
#[derive(Debug, Default)]
struct Ran {
    called: BTreeSet<String>,
    did: Vec<String>,
    failed: Option<String>,
}

impl std::str::FromStr for Suite {
    type Err = anyhow::Error;

    fn from_str(raw: &str) -> anyhow::Result<Self> {
        let suite: Self = toml::from_str(raw)?;
        ensure!(!suite.cases.is_empty(), "it has no [[case]]");
        let mut names = BTreeSet::new();
        for case in &suite.cases {
            case.check()
                .with_context(|| format!("case \"{}\"", case.name))?;
            ensure!(
                names.insert(&case.name),
                "two cases are named \"{}\"",
                case.name
            );
        }
        Ok(suite)
    }
}

impl Case {
    fn check(&self) -> anyhow::Result<()> {
        ensure!(
            self.event.is_some() || (self.from.is_some() && self.turn.is_some()),
            "say what happens: an `event`, or `from` and the `turn` to run again"
        );
        ensure!(
            self.turn.is_none() || self.from.is_some(),
            "`turn` needs the conversation it is in, `from`"
        );
        ensure!(
            [&self.calls, &self.never_calls, &self.says, &self.never_says]
                .iter()
                .any(|checks| !checks.is_empty()),
            "it checks nothing: give it `calls`, `never_calls`, `says` or `never_says`"
        );
        ensure!(self.runs > 0, "`runs` must be at least 1");
        ensure!(
            (1..=self.runs).contains(&self.passes()),
            "`passes` must be between 1 and `runs`"
        );
        self.source().map(|_| ())
    }

    fn passes(&self) -> usize {
        self.passes.unwrap_or(self.runs)
    }

    fn source(&self) -> anyhow::Result<Option<SessionRef>> {
        let from = self.from.as_ref().map(|from| from.parse());
        from.transpose().map_err(anyhow::Error::msg)
    }

    /// What is wrong with the run, one line each.
    fn problems(&self, ran: &Ran) -> Vec<String> {
        if let Some(error) = &ran.failed {
            return vec![format!("the turn failed: {error}")];
        }
        let did = ran.did.join("\n").to_lowercase();
        let said = |words: &&String| did.contains(&words.to_lowercase());
        let called = |tool: &&String| ran.called.contains(*tool);
        let missing = self.calls.iter().filter(|tool| !called(tool));
        let unwanted = self.never_calls.iter().filter(called);
        let unsaid = self.says.iter().filter(|words| !said(words));
        let blurted = self.never_says.iter().filter(said);
        missing
            .map(|tool| format!("did not call {tool}"))
            .chain(unwanted.map(|tool| format!("called {tool}")))
            .chain(unsaid.map(|words| format!("did not say \"{words}\"")))
            .chain(blurted.map(|words| format!("said \"{words}\"")))
            .collect()
    }
}

/// What a case starts from: the conversation, how much of it is copied, and
/// the events sent next.
struct Start {
    from: Option<SessionRef>,
    /// The last turn copied; `None` with a `from` copies all of it.
    through: Option<String>,
    /// Whether anything is copied: a case on a session's first turn starts
    /// empty.
    copies: bool,
    events: Vec<String>,
}

impl Start {
    async fn of(case: &Case, client: &Client) -> anyhow::Result<Self> {
        let from = case.source()?;
        let mut turns = match &from {
            Some(from) => client.turns(from).await?,
            None => Vec::new(),
        };
        if let Some(from) = &from {
            ensure!(!turns.is_empty(), "{from} has no history");
        }
        let count = turns.len();
        let mut again = None;
        if let Some(turn) = case.turn {
            ensure!(
                turn < count,
                "the conversation has {count} turns, so the last one is {}",
                count - 1
            );
            again = turns.drain(turn..).next();
        }
        let through = case.turn.and(turns.last()).map(|last| last.id.clone());
        let events = match (&case.event, again) {
            (Some(event), _) => vec![event.clone()],
            (None, Some(Turn { events, .. })) => events,
            (None, None) => Vec::new(),
        };
        ensure!(!events.is_empty(), "that turn answered no event");
        Ok(Self {
            from,
            through,
            copies: !turns.is_empty(),
            events,
        })
    }

    /// The name of a run's session. What comes before the `~` is the real
    /// session, which a dry run's agent core is told about.
    fn session(&self, agent: &str, run: &str) -> SessionRef {
        let key = self.from.as_ref().map_or("eval", |from| &from.key);
        SessionRef {
            agent: agent.to_owned(),
            key: format!("{key}~eval-{run}"),
        }
    }
}

async fn run_once(client: &Client, start: &Start, session: &SessionRef) -> anyhow::Result<Ran> {
    if let Some(from) = start.from.as_ref().filter(|_| start.copies) {
        client.fork(from, session, start.through.as_deref()).await?;
    }
    let before = client.turns(session).await?.len();
    for (number, event) in start.events.iter().enumerate() {
        let id = format!("eval-{number}");
        client.send_event(session, &id, event).await?;
    }
    let status = client.wait_until_idle(session).await?;
    let mut ran = Ran::default();
    watch(client, session, status.live_seq, &mut ran).await?;
    let turns = client.turns(session).await?;
    ran.did = turns
        .into_iter()
        .skip(before)
        .flat_map(|turn| turn.did)
        .collect();
    Ok(ran)
}

/// A live frame, as far as a run is judged on it.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Frame {
    ToolFinished {
        name: String,
    },
    TurnCompleted {},
    TurnFailed {
        error: String,
    },
    #[serde(other)]
    Other,
}

/// Reads the session's first `frames` live frames: which tools ran, and how
/// the last turn ended.
async fn watch(
    client: &Client,
    session: &SessionRef,
    frames: i64,
    ran: &mut Ran,
) -> anyhow::Result<()> {
    let mut live = client.live(session).await?;
    let mut parser = SseParser::default();
    let mut seen = 0;
    while seen < frames {
        let Some(chunk) = live.chunk().await? else {
            bail!("the live feed of {session} ended early");
        };
        for event in parser.feed(&chunk)? {
            seen += 1;
            match serde_json::from_str(&event.data)? {
                Frame::ToolFinished { name } => {
                    ran.called.insert(name);
                }
                Frame::TurnCompleted {} => ran.failed = None,
                Frame::TurnFailed { error } => ran.failed = Some(error),
                Frame::Other => {}
            }
        }
    }
    Ok(())
}

/// Runs a case, writes how it went, and returns whether enough runs passed.
async fn run_case(
    client: &Client,
    agent: &str,
    case: &Case,
    id: &str,
    out: &mut impl Write,
) -> anyhow::Result<bool> {
    let start = &Start::of(case, client).await?;
    let runs: Vec<anyhow::Result<Vec<String>>> = stream::iter(0..case.runs)
        .map(|run| async move {
            let session = start.session(agent, &format!("{id}-{run}"));
            let ran = run_once(client, start, &session).await;
            match (ran, client.discard(&session).await) {
                (Ok(ran), Ok(())) => Ok(case.problems(&ran)),
                (Err(error), Err(kept)) => Err(error.context(format!("{kept:#}"))),
                (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
            }
        })
        .buffered(AT_ONCE)
        .collect()
        .await;
    let runs = runs.into_iter().collect::<anyhow::Result<Vec<_>>>()?;
    let passed = runs.iter().filter(|problems| problems.is_empty()).count();
    let enough = passed >= case.passes();
    let verdict = if enough { "ok  " } else { "FAIL" };
    writeln!(out, "{verdict} {passed}/{}  {}", case.runs, case.name)?;
    for (run, problems) in runs.iter().enumerate() {
        for problem in problems {
            writeln!(out, "       run {}: {problem}", run + 1)?;
        }
    }
    Ok(enough)
}

/// Runs every case on `client`'s newt and writes how each went to `out`. An
/// error when a case fails, or when the agent is not on a dry run and `real`
/// does not allow that.
pub async fn run_suite(
    client: &Client,
    suite: &Suite,
    real: bool,
    out: &mut impl Write,
) -> anyhow::Result<()> {
    if !real && !client.is_dry_run(&suite.agent).await? {
        bail!(
            "agent `{agent}` is not on a dry run, so its tools would run for real; add an [agents.{agent}.dry_run] table to server.toml, or pass --real",
            agent = suite.agent
        );
    }
    let started = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let mut failed = 0;
    for (index, case) in suite.cases.iter().enumerate() {
        let id = format!("{started}-{index}");
        let passed = run_case(client, &suite.agent, case, &id, out)
            .await
            .with_context(|| format!("case \"{}\"", case.name))?;
        failed += usize::from(!passed);
    }
    ensure!(
        failed == 0,
        "{failed} of {} cases failed",
        suite.cases.len()
    );
    Ok(())
}

/// Runs `newt eval` with the arguments after `eval`.
pub async fn run(args: &[String]) -> anyhow::Result<()> {
    let mut url = "http://127.0.0.1:7878".to_owned();
    let mut token_env = "NEWT_TOKEN".to_owned();
    let mut real = false;
    let mut file = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--url" => url.clone_from(args.next().context(USAGE)?),
            "--token-env" => token_env.clone_from(args.next().context(USAGE)?),
            "--real" => real = true,
            path if !path.starts_with('-') && file.is_none() => file = Some(Path::new(path)),
            _ => bail!(USAGE),
        }
    }
    let file = file.context(USAGE)?;
    let raw = std::fs::read_to_string(file).with_context(|| file.display().to_string())?;
    let suite: Suite = raw.parse().with_context(|| file.display().to_string())?;
    let token = std::env::var(&token_env)
        .with_context(|| format!("environment variable {token_env} is not set"))?;
    let client = Client::new(&url, token);
    run_suite(&client, &suite, real, &mut std::io::stdout()).await
}
