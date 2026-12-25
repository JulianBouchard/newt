//! Replaying a session: its events sent again, turn by turn, to another
//! session (usually of another agent, with a new prompt or model), and what
//! each turn did then and now side by side.

use anyhow::{Context, bail};

use crate::client::Client;
pub use crate::client::{SessionRef, Turn};

const SHOWN_CHARS: usize = 300;

fn shorten(text: &str) -> String {
    let text = text.trim().replace('\n', " ");
    if text.chars().count() <= SHOWN_CHARS {
        return text;
    }
    let mut short: String = text.chars().take(SHOWN_CHARS).collect();
    short.push('…');
    short
}

#[derive(Debug)]
pub struct Replay {
    pub base_url: String,
    pub token: String,
    pub from: SessionRef,
    pub into: SessionRef,
    /// Replay from this turn (0-based); the turns before it are forked in.
    pub from_turn: usize,
    pub turns: Option<usize>,
}

impl Replay {
    /// Runs the replay and writes the comparison to `out`.
    pub async fn run(&self, out: &mut impl std::io::Write) -> anyhow::Result<()> {
        let client = Client::new(&self.base_url, &self.token);
        let original = client.turns(&self.from).await?;
        if original.is_empty() {
            bail!("{} has no history to replay", self.from);
        }
        if client.status(&self.into).await?.is_some() {
            bail!("{} already exists; replay into a new session", self.into);
        }
        if self.from_turn > 0 {
            let through = original
                .get(self.from_turn - 1)
                .with_context(|| format!("the session has only {} turns", original.len()))?;
            client
                .fork(&self.from, &self.into, Some(&through.id))
                .await?;
        }
        let end = self.turns.map_or(original.len(), |turns| {
            (self.from_turn + turns).min(original.len())
        });
        for (index, turn) in original.iter().enumerate().take(end).skip(self.from_turn) {
            let known = client.turns(&self.into).await?.len();
            let before = client
                .status(&self.into)
                .await?
                .map_or(0, |status| status.history_entries);
            for (number, text) in turn.events.iter().enumerate() {
                let id = format!("replay-{index}-{number}");
                client.send_event(&self.into, &id, text).await?;
            }
            let status = client.wait_until_idle(&self.into).await?;
            let now: Vec<String> = client
                .turns(&self.into)
                .await?
                .into_iter()
                .skip(known)
                .flat_map(|replayed| replayed.did)
                .collect();
            write_turn(out, index, turn, &now, status.history_entries > before)?;
        }
        Ok(())
    }
}

fn write_turn(
    out: &mut impl std::io::Write,
    index: usize,
    turn: &Turn,
    now: &[String],
    committed: bool,
) -> std::io::Result<()> {
    writeln!(out, "\nturn {index}")?;
    for event in &turn.events {
        writeln!(out, "  > {}", shorten(event))?;
    }
    writeln!(out, "  then:")?;
    for did in &turn.did {
        writeln!(out, "    {}", shorten(did))?;
    }
    writeln!(out, "  now:")?;
    if !committed {
        writeln!(
            out,
            "    (the turn committed nothing: it failed, see the server log)"
        )?;
    }
    for did in now {
        writeln!(out, "    {}", shorten(did))?;
    }
    Ok(())
}
