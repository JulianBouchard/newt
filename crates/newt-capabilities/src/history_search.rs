//! `search_history`: finds what was said earlier in this conversation, also
//! the part that checkpoints have replaced in the prompt.

use futures_util::future::BoxFuture;
use newt_core::capability::Capability;
use newt_core::message::{Message, Part, Role, ToolCall};
use newt_core::tools::{ToolDef, ToolOutput};
use serde::Deserialize;
use serde_json::json;

pub const SEARCH_HISTORY: &str = "search_history";

const MOST_FOUND: usize = 8;
/// Characters shown around the first match in a message.
const EXCERPT: usize = 400;

/// Where one session's whole conversation is read.
pub trait HistorySource: Send + Sync {
    /// Every message since the session last started over, oldest first.
    ///
    /// # Errors
    ///
    /// Why it could not be read, as the agent will read it.
    fn messages(&self) -> BoxFuture<'_, Result<Vec<Message>, String>>;
}

/// The `search_history` tool over one session's history.
pub struct HistorySearch<S> {
    source: S,
}

impl<S> std::fmt::Debug for HistorySearch<S> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("HistorySearch")
    }
}

impl<S: HistorySource> HistorySearch<S> {
    pub const fn new(source: S) -> Self {
        Self { source }
    }

    async fn search(&self, call: &ToolCall) -> ToolOutput {
        let query = match crate::parse::<Query>(call) {
            Ok(Query { query }) => query,
            Err(message) => return ToolOutput::error(message),
        };
        let words = words(&query);
        if words.is_empty() {
            return ToolOutput::error("search_history needs at least one word to look for.");
        }
        match self.source.messages().await {
            Ok(messages) => ToolOutput::ok(found(&messages, &words)),
            Err(message) => ToolOutput::error(message),
        }
    }
}

impl<S: HistorySource> Capability for HistorySearch<S> {
    fn tools(&self) -> Vec<ToolDef> {
        vec![crate::ephemeral(
            SEARCH_HISTORY,
            "Search everything said in this conversation, also what was compacted away. Give the few words the message most likely contains; messages with more of them come first, then newer ones. What it finds is gone after this turn, so save what matters.",
            json!({
                "type": "object",
                "properties": { "query": { "type": "string" } },
                "required": ["query"],
            }),
        )]
    }

    fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, ToolOutput> {
        Box::pin(self.search(call))
    }
}

#[derive(Deserialize)]
struct Query {
    query: String,
}

fn words(query: &str) -> Vec<String> {
    let mut words: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect();
    words.sort_unstable();
    words.dedup();
    words
}

/// The messages that hold the most of `words`, as the agent reads them.
fn found(messages: &[Message], words: &[String]) -> String {
    let mut matches: Vec<(usize, usize, String)> = messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| {
            let text = text_of(message);
            let lowercase = text.to_lowercase();
            let held: Vec<usize> = words
                .iter()
                .filter_map(|word| lowercase.find(word))
                .collect();
            let first = *held.iter().min()?;
            let start = lowercase[..first].chars().count();
            let who = match message.role {
                Role::User => "",
                Role::Assistant => "you: ",
            };
            Some((held.len(), index, format!("{who}{}", excerpt(&text, start))))
        })
        .collect();
    if matches.is_empty() {
        return "Nothing in this conversation matches. Try other words.".to_owned();
    }
    matches.sort_unstable_by_key(|(held, index, _)| std::cmp::Reverse((*held, *index)));
    let total = messages.len();
    let shown: Vec<String> = matches
        .into_iter()
        .take(MOST_FOUND)
        .map(|(_, index, excerpt)| format!("[message {} of {total}] {excerpt}", index + 1))
        .collect();
    shown.join("\n\n")
}

/// What a message says: its text, what it asked of tools (an agent's own
/// messages to a person are often tool calls) and what they answered.
fn text_of(message: &Message) -> String {
    let texts: Vec<String> = message
        .parts
        .iter()
        .filter_map(|part| match part {
            Part::Text { text } => Some(text.clone()),
            Part::ToolCall(call) => Some(format!("{} {}", call.name, call.arguments)),
            Part::ToolResult(result) => Some(format!("tool result: {}", result.content)),
            Part::Image(_) | Part::Reasoning(_) => None,
        })
        .collect();
    texts.join("\n")
}

/// `text` around its `at`th character, cut where it is long.
fn excerpt(text: &str, at: usize) -> String {
    let start = at.saturating_sub(EXCERPT / 4);
    let shown: String = text.chars().skip(start).take(EXCERPT).collect();
    let before = if start > 0 { "…" } else { "" };
    let after = if text.chars().count() > start + EXCERPT {
        "…"
    } else {
        ""
    };
    format!("{before}{shown}{after}")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Said(Vec<Message>);

    impl HistorySource for Said {
        fn messages(&self) -> BoxFuture<'_, Result<Vec<Message>, String>> {
            Box::pin(std::future::ready(Ok(self.0.clone())))
        }
    }

    async fn search(said: &[&str], query: &str) -> ToolOutput {
        let messages = said.iter().map(|text| Message::user_text(*text)).collect();
        HistorySearch::new(Said(messages))
            .call(&ToolCall {
                id: "1".to_owned(),
                name: SEARCH_HISTORY.to_owned(),
                arguments: json!({ "query": query }),
            })
            .await
    }

    #[tokio::test]
    async fn messages_with_more_of_the_words_come_first_then_newer_ones() {
        let said = [
            "My sister lives in Lisbon",
            "I like Porto",
            "Lisbon in May?",
            "My sister visits Lisbon in May",
        ];

        let output = search(&said, "sister, LISBON!").await;

        assert_eq!(
            output.content,
            "[message 4 of 4] My sister visits Lisbon in May\n\n\
             [message 1 of 4] My sister lives in Lisbon\n\n\
             [message 3 of 4] Lisbon in May?"
        );
    }

    #[test]
    fn what_the_agent_sent_through_a_tool_is_found_as_its_own() {
        let sent = Message {
            role: Role::Assistant,
            parts: vec![Part::ToolCall(ToolCall {
                id: "1".to_owned(),
                name: "send".to_owned(),
                arguments: json!({ "text": "See you on Friday" }),
            })],
        };

        let text = found(&[sent], &["friday".to_owned()]);

        assert_eq!(
            text,
            r#"[message 1 of 1] you: send {"text":"See you on Friday"}"#
        );
    }

    #[tokio::test]
    async fn a_long_message_is_cut_around_the_match_whatever_its_letters() {
        let long = format!("{}İstanbul{}", "é".repeat(1000), "ü".repeat(1000));

        let output = search(&[&long], "stanbul").await;

        assert!(output.content.contains("İstanbul"), "{}", output.content);
        assert!(output.content.chars().count() < EXCERPT + 50);
    }

    #[tokio::test]
    async fn a_search_without_words_is_refused_and_one_without_matches_says_so() {
        assert!(search(&["hello"], " ?! ").await.is_error);
        let output = search(&["hello"], "goodbye").await;
        assert!(!output.is_error);
        assert!(output.content.starts_with("Nothing"));
    }
}
