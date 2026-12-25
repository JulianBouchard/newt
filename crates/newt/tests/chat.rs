//! `newt chat` against a running server, with a model that repeats what it
//! hears.
#![expect(
    clippy::unwrap_used,
    clippy::unused_async_trait_impl,
    reason = "tests fail loudly on setup errors; the echo model answers at once"
)]

mod support;

use newt::chat::talk;
use support::start;

#[tokio::test]
async fn piped_lines_are_answered_one_after_the_other() {
    let (client, _store) = start().await;
    let (lines, typed) = tokio::sync::mpsc::channel(8);
    for line in ["and bread", "", "that is all"] {
        lines.send(line.to_owned()).await.unwrap();
    }
    drop(lines);
    let mut out = Vec::new();
    let ana = "assistant/ana".parse().unwrap();
    talk(&client, &ana, typed, false, &mut out).await.unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "add milk + and eggs + and bread\nadd milk + and eggs + and bread + that is all\n"
    );
}

#[tokio::test]
async fn lines_written_while_a_turn_runs_are_answered_before_the_chat_ends() {
    let (client, _store) = start().await;
    let (lines, typed) = tokio::sync::mpsc::channel(8);
    for line in ["one", "two", "three"] {
        lines.send(line.to_owned()).await.unwrap();
    }
    drop(lines);
    let mut out = Vec::new();
    let ana = "assistant/ana".parse().unwrap();
    talk(&client, &ana, typed, true, &mut out).await.unwrap();
    let status = client.status(&ana).await.unwrap().unwrap();
    assert!(status.is_idle());
    let shown = String::from_utf8(out).unwrap();
    assert!(shown.contains("one + two + three"), "{shown}");
}
