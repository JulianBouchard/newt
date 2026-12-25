//! How rows are keyed in the one ordered keyspace. A key is a one-byte table
//! tag, then the session (agent and key, each length-prefixed), then the
//! row's own id. Numbers are big-endian with the sign bit flipped, so keys
//! sort like the numbers they hold and a session's rows sit together.

pub(super) const SESSION: u8 = b's';
pub(super) const INBOX: u8 = b'i';
/// The ids of a session's unconsumed inbox rows.
pub(super) const PENDING: u8 = b'p';
pub(super) const EVENT_ID: u8 = b'e';
pub(super) const HISTORY: u8 = b'h';
pub(super) const CHECKPOINT: u8 = b'c';
pub(super) const JOURNAL: u8 = b'j';
pub(super) const LIVE: u8 = b'l';
pub(super) const TURN_END: u8 = b't';
pub(super) const NOTES: u8 = b'm';
pub(super) const TIMER: u8 = b'r';
/// Timers in the order they are due.
pub(super) const TIMER_DUE: u8 = b'd';
/// Counters, under their own tag `n`.
pub(super) const INBOX_IDS: &[u8] = b"n/inbox";
pub(super) const TURN_END_IDS: &[u8] = b"n/turn_end";

fn push_text(out: &mut Vec<u8>, text: &str) {
    let len = u32::try_from(text.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(text.as_bytes());
}

pub(super) fn push_i64(out: &mut Vec<u8>, value: i64) {
    out.extend_from_slice(&(value.cast_unsigned() ^ (1 << 63)).to_be_bytes());
}

pub(super) fn push_i32(out: &mut Vec<u8>, value: i32) {
    out.extend_from_slice(&(value.cast_unsigned() ^ (1 << 31)).to_be_bytes());
}

/// The prefix of every row of `table` that belongs to the session.
pub(super) fn session(table: u8, agent: &str, key: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(9 + agent.len() + key.len());
    out.push(table);
    push_text(&mut out, agent);
    push_text(&mut out, key);
    out
}

pub(super) fn numbered(table: u8, agent: &str, key: &str, number: i64) -> Vec<u8> {
    let mut out = session(table, agent, key);
    push_i64(&mut out, number);
    out
}

pub(super) fn event_id(agent: &str, key: &str, event_id: &str) -> Vec<u8> {
    let mut out = session(EVENT_ID, agent, key);
    out.extend_from_slice(event_id.as_bytes());
    out
}

/// The prefix of every journal row of one turn.
pub(super) fn journal_turn(agent: &str, key: &str, turn_id: &str) -> Vec<u8> {
    let mut out = session(JOURNAL, agent, key);
    push_text(&mut out, turn_id);
    out
}

pub(super) fn journal(agent: &str, key: &str, turn_id: &str, seq: i32) -> Vec<u8> {
    let mut out = journal_turn(agent, key, turn_id);
    push_i32(&mut out, seq);
    out
}

pub(super) fn timer(agent: &str, key: &str, id: &str) -> Vec<u8> {
    let mut out = session(TIMER, agent, key);
    out.extend_from_slice(id.as_bytes());
    out
}

pub(super) fn timer_due(due_ms: i64, agent: &str, key: &str, id: &str) -> Vec<u8> {
    let mut out = vec![TIMER_DUE];
    push_i64(&mut out, due_ms);
    push_text(&mut out, agent);
    push_text(&mut out, key);
    out.extend_from_slice(id.as_bytes());
    out
}

pub(super) fn turn_end(id: i64) -> Vec<u8> {
    let mut out = vec![TURN_END];
    push_i64(&mut out, id);
    out
}

/// The first key after `key` and every key it prefixes.
pub(super) fn past(key: &[u8]) -> Vec<u8> {
    let mut next = key.to_vec();
    next.push(0);
    next
}

/// The agent and key of a key made by [`session`] or one of the functions
/// that extend it.
pub(super) fn session_of(key: &[u8]) -> Option<(String, String)> {
    let (agent, rest) = read_text(key.get(1..)?)?;
    let (key, _) = read_text(rest)?;
    Some((agent, key))
}

fn read_text(bytes: &[u8]) -> Option<(String, &[u8])> {
    let len = usize::try_from(u32::from_be_bytes(bytes.get(..4)?.try_into().ok()?)).ok()?;
    let text = std::str::from_utf8(bytes.get(4..4 + len)?).ok()?;
    Some((text.to_owned(), &bytes[4 + len..]))
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use super::*;

    #[test]
    fn numbers_sort_like_the_numbers_they_hold() {
        let keys: Vec<Vec<u8>> = [-1, 0, 1, 255, 256, i64::MAX]
            .into_iter()
            .map(|seq| numbered(HISTORY, "a", "k", seq))
            .collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
    }

    #[test]
    fn a_session_prefix_does_not_cover_a_session_whose_key_extends_it() {
        let short = session(INBOX, "a", "k");
        let long = numbered(INBOX, "a", "k2", 1);
        assert!(!long.starts_with(&short));
        assert!(numbered(INBOX, "a", "k", 1).starts_with(&short));
    }

    #[test]
    fn a_turn_prefix_covers_only_that_turn() {
        let turn = journal_turn("a", "k", "t1");
        assert!(journal("a", "k", "t1", 0).starts_with(&turn));
        assert!(!journal("a", "k", "t10", 0).starts_with(&turn));
        assert!(!journal("a", "k2", "t1", 0).starts_with(&turn));
    }

    #[test]
    fn the_session_comes_back_out_of_any_of_its_keys() {
        let key = journal("agent", "key", "turn", 3);
        assert_eq!(
            session_of(&key).unwrap(),
            ("agent".to_owned(), "key".to_owned())
        );
    }
}
