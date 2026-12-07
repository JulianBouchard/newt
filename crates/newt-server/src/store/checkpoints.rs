/// A history message not yet covered by a checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveRow {
    pub seq: i64,
    pub turn_id: String,
    pub tokens: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompactionState {
    pub rows: Vec<LiveRow>,
    pub checkpoint_tokens: i64,
    pub open_commitments: Vec<String>,
    pub due: bool,
}

impl CompactionState {
    pub fn tokens(&self) -> i64 {
        self.checkpoint_tokens + self.rows.iter().map(|row| row.tokens).sum::<i64>()
    }
}
