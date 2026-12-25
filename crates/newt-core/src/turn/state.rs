use std::collections::{HashMap, HashSet};

use super::setup::initial_scratch;
use super::{CallReport, TurnError, TurnSettings};
use crate::image::{MAX_TURN_IMAGE_BYTES, TURN_FULL};
use crate::journal::{JournalEntry, Replay};
use crate::message::{Message, Part, Role};

/// From this model call on (counting from 0), and every [`RECITE_EVERY`]
/// calls after, the model is reminded what the turn is answering.
const RECITE_FROM: u32 = 4;
const RECITE_EVERY: u32 = 4;
const GOAL_EVENT_CHARS: usize = 500;
const OVER_BUDGET: &str = "This turn has spent its token budget. Finish now: send what you have if the person is waiting, then call end_turn.";
const OVER_BUDGET_REPLY: &str = "This turn has spent its token budget. Finish now: send what you have if the person is waiting, then end with your reply.";

pub(super) struct TurnState {
    pub(super) effects: bool,
    /// What the model call under way has written of its answer.
    pub(super) unfinished: String,
    pub(super) replay: Replay,
    pub(super) steered: Vec<String>,
    pub(super) scratch: Vec<Message>,
    pub(super) summaries: HashMap<String, String>,
    pub(super) harness_notes: HashSet<usize>,
    pub(super) calls: Vec<CallReport>,
    pub(super) traced: usize,
    /// The events this turn answers, restated to the model on long turns.
    pub(super) goal: String,
    pub(super) told_over_budget: bool,
    /// Bytes of base64 left for images.
    image_room: usize,
}

impl TurnState {
    pub(super) fn new(
        context: Option<String>,
        events: Vec<Message>,
        replay: Vec<JournalEntry>,
    ) -> Self {
        let goal = goal_of(&events);
        let (mut scratch, harness_notes) = initial_scratch(context, events);
        let mut image_room = MAX_TURN_IMAGE_BYTES;
        for message in &mut scratch {
            message.fit_images(&mut image_room, TURN_FULL);
        }
        Self {
            effects: false,
            unfinished: String::new(),
            replay: Replay::new(replay),
            steered: Vec::new(),
            scratch,
            summaries: HashMap::new(),
            harness_notes,
            calls: Vec::new(),
            traced: 0,
            goal,
            told_over_budget: false,
            image_room,
        }
    }

    /// Adds a message that may bring images, as many as the turn has room for.
    pub(super) fn add(&mut self, mut message: Message) {
        message.fit_images(&mut self.image_room, TURN_FULL);
        self.scratch.push(message);
    }

    /// Takes every image out of the turn, once the provider refused a
    /// request. False when there was none, so nothing changed.
    pub(super) fn drop_images(&mut self) -> bool {
        self.image_room = 0;
        let mut dropped = false;
        for message in &mut self.scratch {
            dropped |= message.fit_images(&mut 0, "the model's provider refused the request");
        }
        dropped
    }

    /// Keeps the answer of a cancelled turn as far as the person read it.
    pub(super) fn keep_unfinished(&mut self) {
        let unfinished = std::mem::take(&mut self.unfinished);
        if !unfinished.trim().is_empty() {
            self.scratch.push(Message {
                role: Role::Assistant,
                parts: vec![Part::text(unfinished.trim_end())],
            });
        }
        self.effects |= self.scratch.iter().any(|message| {
            message.role == Role::Assistant
                && message
                    .parts
                    .iter()
                    .any(|part| matches!(part, Part::Text { text } if !text.trim().is_empty()))
        });
    }

    pub(super) fn note(&mut self, text: impl Into<String>) {
        self.harness_notes.insert(self.scratch.len());
        self.scratch.push(Message::user_text(text));
    }

    /// What the harness tells the model before a call: that the turn spent
    /// its token budget, or on a long turn, what the turn is answering.
    pub(super) fn before_call(
        &mut self,
        settings: &TurnSettings<'_>,
        call: u32,
    ) -> Result<(), TurnError> {
        if let Some(budget) = settings.max_turn_tokens {
            let spent: u64 = self
                .calls
                .iter()
                .map(|report| report.usage.input_tokens + report.usage.output_tokens)
                .sum();
            if spent >= budget {
                if self.told_over_budget {
                    return Err(TurnError::OverBudget(budget));
                }
                self.told_over_budget = true;
                self.note(if settings.builtin_tools.offers(crate::tools::END_TURN) {
                    OVER_BUDGET
                } else {
                    OVER_BUDGET_REPLY
                });
                return Ok(());
            }
        }
        if settings.recite
            && call >= RECITE_FROM
            && (call - RECITE_FROM).is_multiple_of(RECITE_EVERY)
            && !self.goal.is_empty()
        {
            let goal = format!("<goal>\nThis turn is answering:\n{}\n</goal>", self.goal);
            self.note(goal);
        }
        Ok(())
    }
}

/// The text of the turn's events, each cut to [`GOAL_EVENT_CHARS`].
fn goal_of(events: &[Message]) -> String {
    events
        .iter()
        .flat_map(|event| &event.parts)
        .filter_map(|part| match part {
            Part::Text { text } => Some(text.trim()),
            _ => None,
        })
        .filter(|text| !text.is_empty())
        .map(|text| {
            let mut line: String = text.chars().take(GOAL_EVENT_CHARS).collect();
            if line.len() < text.len() {
                line.push('…');
            }
            format!("- {}", line.replace('\n', " "))
        })
        .collect::<Vec<_>>()
        .join("\n")
}
