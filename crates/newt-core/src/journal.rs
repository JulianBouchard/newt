//! The turn's journal: model responses and tool results written as the turn runs, so a
//! turn resumed after a crash replays them instead of running them again.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;

use serde::{Deserialize, Serialize};

use crate::message::Message;
use crate::provider::{StopReason, Usage};
use crate::steering::Steered;
use crate::tools::ToolOutput;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "entry", rename_all = "snake_case")]
pub enum JournalEntry {
    Steered {
        id: String,
        message: Message,
    },
    ModelResponse {
        call: u32,
        message: Message,
        usage: Usage,
        stop: StopReason,
    },
    OutwardIntent {
        call_id: String,
    },
    /// The tool's server runs the call as a task.
    TaskStarted {
        call_id: String,
        task: String,
    },
    ToolOutput {
        call_id: String,
        output: ToolOutput,
    },
    /// An entry the host journals for itself, which the loop replays
    /// untouched. Its tag stays `choice`, the one entry a host writes today,
    /// so journals keep reading across versions.
    #[serde(rename = "choice")]
    Host(serde_json::Map<String, serde_json::Value>),
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("could not write the turn journal: {0}")]
pub struct JournalError(pub String);

pub trait Journal: Send + Sync {
    fn append(&self, entry: JournalEntry);
    fn append_and_wait(
        &self,
        entry: JournalEntry,
    ) -> impl Future<Output = Result<(), JournalError>> + Send;
    /// Waits until every entry appended so far survives newt's process
    /// ending. A store that can go down with newt has them on disk; a database
    /// of its own may confirm first, so they survive newt, not the database.
    fn flush_relaxed(&self) -> impl Future<Output = Result<(), JournalError>> + Send {
        std::future::ready(Ok(()))
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NoJournal;

impl Journal for NoJournal {
    fn append(&self, _entry: JournalEntry) {}

    fn append_and_wait(
        &self,
        _entry: JournalEntry,
    ) -> impl Future<Output = Result<(), JournalError>> + Send {
        std::future::ready(Ok(()))
    }
}

#[derive(Debug, Default)]
pub(crate) struct Replay {
    sequence: VecDeque<JournalEntry>,
    outputs: HashMap<String, ToolOutput>,
    tasks: HashMap<String, String>,
    started: HashSet<String>,
}

impl Replay {
    pub(crate) fn new(entries: Vec<JournalEntry>) -> Self {
        let mut replay = Self::default();
        for entry in entries {
            match entry {
                JournalEntry::ToolOutput { call_id, output } => {
                    replay.outputs.insert(call_id, output);
                }
                JournalEntry::TaskStarted { call_id, task } => {
                    replay.tasks.insert(call_id, task);
                }
                JournalEntry::OutwardIntent { .. } | JournalEntry::Host(_) => {}
                ordered @ (JournalEntry::Steered { .. } | JournalEntry::ModelResponse { .. }) => {
                    if let JournalEntry::ModelResponse { message, .. } = &ordered {
                        replay
                            .started
                            .extend(message.tool_calls().map(|call| call.id.clone()));
                    }
                    replay.sequence.push_back(ordered);
                }
            }
        }
        replay
    }

    pub(crate) fn exhausted(&self) -> bool {
        self.sequence.is_empty()
    }

    pub(crate) fn take_steered(&mut self) -> Vec<Steered> {
        let mut steered = Vec::new();
        while let Some(JournalEntry::Steered { .. }) = self.sequence.front() {
            if let Some(JournalEntry::Steered { id, message }) = self.sequence.pop_front() {
                steered.push(Steered { id, message });
            }
        }
        steered
    }

    pub(crate) fn take_response(&mut self) -> Option<(Message, Usage, StopReason)> {
        if !matches!(
            self.sequence.front(),
            Some(JournalEntry::ModelResponse { .. })
        ) {
            return None;
        }
        match self.sequence.pop_front() {
            Some(JournalEntry::ModelResponse {
                message,
                usage,
                stop,
                ..
            }) => Some((message, usage, stop)),
            _ => None,
        }
    }

    pub(crate) fn output(&self, call_id: &str) -> Option<&ToolOutput> {
        self.outputs.get(call_id)
    }

    /// The task the call started before a crash.
    pub(crate) fn task(&self, call_id: &str) -> Option<&str> {
        self.tasks.get(call_id).map(String::as_str)
    }

    /// Whether the call comes from a journaled model response, so it may have
    /// run before a crash.
    pub(crate) fn started(&self, call_id: &str) -> bool {
        self.started.contains(call_id)
    }
}
