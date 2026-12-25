//! `newt chat`: talk to an agent from the terminal. Either one that a
//! running newt serves, or just an agent core: then newt runs in this process,
//! with everything in memory, until the chat ends.

use std::io::{BufRead, IsTerminal, Write};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use newt_server::client::{Client, SessionRef, Status};
use serde::Deserialize;
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

use crate::app::Newt;
use crate::connect::{LiveFeed, connect};

const USAGE: &str = "usage: newt chat [--url URL] [--token-env NAME] AGENT/SESSION
       newt chat --mcp SERVER [--model MODEL] [--token-env NAME]
AGENT/SESSION  who to talk to, such as assistant/ana, on a running newt
--url          that newt, http://127.0.0.1:7878 by default
--token-env    the variable with the agent's token, NEWT_TOKEN by default; with --mcp,
               the token an agent core behind a URL asks for
--mcp          an agent core, as a URL or the command that starts it: no newt has to run
--model        anthropic, openai or local, with a model's name after a colon if you
               like: openai:gpt-6.1-terra. By default the one whose API key is set";

/// Names the token of a newt started for a chat, unless `--token-env` does.
const OWN_TOKEN: &str = "NEWT_CHAT_TOKEN";
/// What newt logs beside the chat, which shows a turn's failure itself.
const LOGS: &str = "error,newt_server::runner::turn::ending=off";
/// How long a turn still running when the person leaves gets to end.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// What a person types to let the calls that wait for them run.
const APPROVE: &str = "/approve";
const POLL: Duration = Duration::from_millis(100);

/// The live frames a chat shows.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Frame {
    TurnStarted {},
    TextDelta {
        text: String,
    },
    ToolInput {
        name: String,
        input: Value,
    },
    ToolOutput {
        call_id: String,
        name: String,
        output: String,
        is_error: bool,
    },
    ApprovalNeeded {
        call_id: String,
        name: String,
        input: Value,
        approval: String,
    },
    TurnCompleted {
        turn: String,
    },
    TurnFailed {
        error: String,
    },
    Retrying {
        error: String,
    },
    GaveUp {
        reason: String,
    },
    #[serde(other)]
    Other,
}

/// What the person sees: the agent's text as it arrives, a line for each
/// tool call, and a prompt when it is their turn.
struct Screen<W> {
    out: W,
    prompts: bool,
    /// The last line has no newline yet.
    mid_line: bool,
    /// The turn's text or calls came as they were written, which only an
    /// agent with `live_stream` does.
    streamed: bool,
    /// Turns that ended with nothing streamed, to show from history.
    unshown: Vec<String>,
    /// The calls that wait for the person's approval since they last wrote:
    /// each one's id and the approval's.
    waiting: Vec<(String, String)>,
    /// Why the last turn to end failed, if it did.
    failure: Option<String>,
}

impl<W: Write> Screen<W> {
    fn line(&mut self, text: &str) -> std::io::Result<()> {
        self.end_line()?;
        writeln!(self.out, "{text}")
    }

    fn end_line(&mut self) -> std::io::Result<()> {
        if std::mem::take(&mut self.mid_line) {
            writeln!(self.out)?;
        }
        Ok(())
    }

    fn text(&mut self, text: &str) -> std::io::Result<()> {
        self.mid_line = !text.ends_with('\n');
        write!(self.out, "{text}")?;
        self.out.flush()
    }

    fn prompt(&mut self) -> std::io::Result<()> {
        if self.prompts {
            write!(self.out, "\n> ")?;
        }
        self.out.flush()
    }

    fn show(&mut self, frame: Frame) -> std::io::Result<()> {
        match frame {
            Frame::TurnStarted {} => self.streamed = false,
            Frame::TextDelta { text } => {
                self.streamed = true;
                self.text(&text)?;
            }
            Frame::ToolInput { name, input } => {
                self.streamed = true;
                self.line(&format!("· {name} {input}"))?;
            }
            Frame::ToolOutput {
                call_id,
                name,
                output,
                is_error: true,
            } if !self.waiting.iter().any(|(call, _)| *call == call_id) => {
                self.line(&format!("· {name} failed: {output}"))?;
            }
            Frame::ApprovalNeeded {
                call_id,
                name,
                input,
                approval,
            } => {
                self.line(&format!("· {name} {input} needs your {APPROVE}"))?;
                self.waiting.push((call_id, approval));
            }
            Frame::TurnFailed { error } => {
                self.line(&format!("The turn failed: {error}"))?;
                self.failure = Some(error);
            }
            Frame::Retrying { error } if self.failure.as_ref() == Some(&error) => {
                self.line("Trying again.")?;
            }
            Frame::Retrying { error } => {
                self.line(&format!("No answer yet: {error}. Trying again."))?;
            }
            Frame::GaveUp { reason } => {
                self.line("newt gave up on it.")?;
                self.failure = Some(reason);
            }
            Frame::TurnCompleted { turn } => {
                self.failure = None;
                self.end_line()?;
                if !self.streamed {
                    self.unshown.push(turn);
                }
            }
            Frame::ToolOutput { .. } | Frame::Other => {}
        }
        Ok(())
    }

    async fn show_from_history(
        &mut self,
        client: &Client,
        session: &SessionRef,
    ) -> anyhow::Result<()> {
        let unshown = std::mem::take(&mut self.unshown);
        if unshown.is_empty() {
            return Ok(());
        }
        for turn in client.turns(session).await? {
            if unshown.contains(&turn.id) {
                self.line(&turn.did.join("\n"))?;
            }
        }
        Ok(())
    }
}

/// Sends each line to the session and writes what the agent does, until the
/// lines end and newt has nothing left to do for the session. With `prompts`
/// a person is typing: they get a prompt, and may write while a turn runs.
pub async fn talk(
    client: &Client,
    session: &SessionRef,
    mut lines: mpsc::Receiver<String>,
    prompts: bool,
    out: impl Write,
) -> anyhow::Result<()> {
    let before = client.status(session).await?;
    let mut busy = before.as_ref().is_some_and(|status| !status.is_idle());
    let after = before.map_or(0, |status| status.live_seq);
    let mut feed = LiveFeed::open(client, session, after).await?;
    let mut screen = Screen {
        out,
        prompts,
        mid_line: false,
        streamed: false,
        unshown: Vec::new(),
        waiting: Vec::new(),
        failure: None,
    };
    let started = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let mut sent = 0;
    let mut typing = true;
    let mut poll = tokio::time::interval(POLL);
    poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // The feed's last frame, once the session is idle.
    let mut last = None;
    if !busy {
        screen.prompt()?;
    }
    while typing || busy {
        tokio::select! {
            line = lines.recv(), if typing && (prompts || !busy) => match line {
                None => typing = false,
                Some(text) if text.trim().is_empty() => screen.prompt()?,
                Some(text) if text.trim() == APPROVE && screen.waiting.is_empty() => {
                    screen.line("Nothing waits for your approval.")?;
                    screen.prompt()?;
                }
                Some(text) => {
                    sent += 1;
                    let id = format!("chat-{started}-{sent}");
                    let sending = if text.trim() == APPROVE {
                        let waiting: Vec<String> =
                            screen.waiting.iter().map(|(_, id)| id.clone()).collect();
                        client.approve(session, &id, &waiting).await
                    } else {
                        client.send_event(session, &id, &text).await
                    };
                    match sending {
                        Ok(()) => {
                            screen.waiting.clear();
                            (busy, last) = (true, None);
                        }
                        Err(error) if prompts => {
                            screen.line(&format!("{error:#}"))?;
                            screen.prompt()?;
                        }
                        Err(error) => return Err(error),
                    }
                }
            },
            frames = feed.next() => {
                for frame in frames? {
                    if matches!(frame, Frame::TurnStarted {}) {
                        (busy, last) = (true, None);
                    }
                    screen.show(frame)?;
                }
            }
            _ = poll.tick(), if busy && last.is_none() && !feed.is_lost() => {
                // The feed notices when newt is gone, and gives up in time.
                if let Ok(status) = client.status(session).await {
                    last = status
                        .filter(Status::is_idle)
                        .map(|status| status.live_seq);
                }
            }
        }
        if busy && last.is_some_and(|last| feed.seen >= last) {
            busy = false;
            screen.show_from_history(client, session).await?;
            screen.prompt()?;
        }
    }
    match screen.failure {
        Some(error) if !prompts => bail!("the last turn failed: {error}"),
        _ => Ok(()),
    }
}

/// The lines typed or piped in. A thread reads them, as a blocked read would
/// keep the runtime from stopping.
fn stdin_lines() -> mpsc::Receiver<String> {
    let (sender, lines) = mpsc::channel(1);
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if sender.blocking_send(line).is_err() {
                return;
            }
        }
    });
    lines
}

/// The provider whose API key is set.
fn default_model() -> anyhow::Result<&'static str> {
    let is_set = |variable: &str| std::env::var_os(variable).is_some_and(|value| !value.is_empty());
    if is_set("ANTHROPIC_API_KEY") {
        Ok("anthropic")
    } else if is_set("OPENAI_API_KEY") {
        Ok("openai")
    } else {
        bail!(
            "set ANTHROPIC_API_KEY or OPENAI_API_KEY, or use a model on this machine with --model local"
        )
    }
}

/// Chats with the agent core at `mcp`, on a newt that runs in this process
/// until the chat ends.
async fn talk_to_core(
    mcp: &str,
    model: Option<&str>,
    token_env: Option<&str>,
    prompts: bool,
) -> anyhow::Result<()> {
    let model = match model {
        Some(model) => model,
        None => default_model()?,
    };
    let mcp = if mcp.starts_with("http://") || mcp.starts_with("https://") {
        mcp.to_owned()
    } else {
        format!("stdio:{mcp}")
    };
    let token_env = token_env.unwrap_or(OWN_TOKEN);
    let mut config = crate::loadout::for_chat(model, &mcp, token_env)?;
    config.fallback_secrets = [
        (OWN_TOKEN.to_owned(), uuid::Uuid::new_v4().to_string()),
        ("LOCAL_MODEL_KEY".to_owned(), "none".to_owned()),
    ]
    .into();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let client = Client::new(
        &format!("http://{}", listener.local_addr()?),
        config.secret(token_env)?,
    );
    let stop = CancellationToken::new();
    let newt = Newt::for_chat(config);
    let mut serving = tokio::spawn(newt.serve_until(listener, stop.clone().cancelled_owned()));
    let session = SessionRef {
        agent: "assistant".to_owned(),
        key: "me".to_owned(),
    };
    let talked = tokio::select! {
        talked = talk(&client, &session, stdin_lines(), prompts, std::io::stdout()) => talked,
        () = crate::app::shutdown_signal() => Ok(()),
        served = &mut serving => {
            served.context("newt panicked")??;
            bail!("newt stopped");
        }
    };
    stop.cancel();
    if let Ok(served) = tokio::time::timeout(STOP_TIMEOUT, serving).await {
        served.context("newt panicked")??;
    }
    talked
}

/// Runs `newt chat` with the arguments after `chat`.
pub async fn run(args: &[String]) -> anyhow::Result<()> {
    let _already_set = tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(LOGS)))
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(std::io::stderr)
        .try_init();
    let mut options = Options::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let slot = match arg.as_str() {
            "--url" => &mut options.url,
            "--token-env" => &mut options.token_env,
            "--mcp" => &mut options.mcp,
            "--model" => &mut options.model,
            name if !name.starts_with('-') && options.session.is_none() => {
                options.session = Some(name.parse().map_err(anyhow::Error::msg)?);
                continue;
            }
            _ => bail!(USAGE),
        };
        *slot = Some(args.next().context(USAGE)?.clone());
    }
    let prompts = std::io::stdin().is_terminal();
    let token_env = options.token_env.as_deref();
    match options {
        Options {
            mcp: Some(mcp),
            ref model,
            session: None,
            url: None,
            ..
        } => talk_to_core(&mcp, model.as_deref(), token_env, prompts).await,
        Options {
            session: Some(session),
            ref url,
            mcp: None,
            model: None,
            ..
        } => {
            let client = connect(url.as_deref(), token_env)?;
            talk(&client, &session, stdin_lines(), prompts, std::io::stdout()).await
        }
        _ => bail!(USAGE),
    }
}

#[derive(Default)]
struct Options {
    session: Option<SessionRef>,
    url: Option<String>,
    token_env: Option<String>,
    mcp: Option<String>,
    model: Option<String>,
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use serde_json::json;

    use super::*;

    #[test]
    fn text_streams_and_calls_get_a_line_each() {
        let mut screen = Screen {
            out: Vec::new(),
            prompts: true,
            mid_line: false,
            streamed: false,
            unshown: Vec::new(),
            waiting: Vec::new(),
            failure: None,
        };
        for frame in [
            json!({ "type": "turn_started", "turn": "t1" }),
            json!({ "type": "text_delta", "text": "Let me " }),
            json!({ "type": "text_delta", "text": "look." }),
            json!({ "type": "tool_input", "name": "find", "input": { "id": 7 } }),
            json!({ "type": "tool_output", "call_id": "c1", "name": "find", "output": "no 7", "is_error": true }),
            json!({ "type": "approval_needed", "call_id": "c2", "name": "pay", "input": { "to": 7 }, "approval": "a1" }),
            json!({ "type": "tool_output", "call_id": "c2", "name": "pay", "output": "not yet", "is_error": true }),
            json!({ "type": "turn_failed", "error": "out of calls" }),
        ] {
            screen.show(serde_json::from_value(frame).unwrap()).unwrap();
        }
        assert_eq!(screen.failure.as_deref(), Some("out of calls"));
        screen.prompt().unwrap();
        assert_eq!(
            String::from_utf8(screen.out).unwrap(),
            "Let me look.\n· find {\"id\":7}\n· find failed: no 7\n· pay {\"to\":7} needs your /approve\nThe turn failed: out of calls\n\n> "
        );
    }
}
