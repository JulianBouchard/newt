use newt_core::journal::JournalEntry;

use super::StoreError;

/// A turn that started and never committed, as its journal left it.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenTurn {
    pub turn_id: String,
    pub inbox_ids: Vec<i64>,
    pub entries: Vec<JournalEntry>,
    pub next_seq: i32,
}

/// The kind a journal row stores for the entry.
pub(crate) fn entry_kind(entry: &JournalEntry) -> &'static str {
    match entry {
        JournalEntry::Steered { .. } => "steered",
        JournalEntry::ModelResponse { .. } => "model_response",
        JournalEntry::OutwardIntent { .. } => "outward_intent",
        JournalEntry::TaskStarted { .. } => "task_started",
        JournalEntry::ToolOutput { .. } => "tool_output",
        JournalEntry::Host(_) => "choice",
    }
}

pub(crate) type JournalRow = (String, i32, String, serde_json::Value);

/// The open turn in a session's journal rows (ordered by turn and seq), if
/// there is one.
pub(crate) fn open_turn_from(rows: Vec<JournalRow>) -> Result<Option<OpenTurn>, StoreError> {
    let Some(turn_id) = rows.first().map(|row| row.0.clone()) else {
        return Ok(None);
    };
    let mut open = OpenTurn {
        turn_id: turn_id.clone(),
        inbox_ids: Vec::new(),
        entries: Vec::new(),
        next_seq: 0,
    };
    for (row_turn, seq, kind, payload) in rows {
        if row_turn != turn_id {
            tracing::error!(%row_turn, %turn_id, "two open turns in one session; resuming the oldest");
            continue;
        }
        open.next_seq = open.next_seq.max(seq + 1);
        if kind == "start" {
            open.inbox_ids =
                serde_json::from_value(payload["inbox_ids"].clone()).map_err(StoreError::new)?;
        } else {
            open.entries
                .push(serde_json::from_value(payload).map_err(StoreError::new)?);
        }
    }
    Ok(Some(open))
}
