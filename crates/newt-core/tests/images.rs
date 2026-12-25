//! How a turn treats images it cannot show the model.
#![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Mutex;

use newt_core::event::Event;
use newt_core::image::{Image, MAX_IMAGE_BYTES};
use newt_core::journal::NoJournal;
use newt_core::message::ToolCall;
use newt_core::message::{Message, Part, Role};
use newt_core::prompt::{Lane, ModelRequest};
use newt_core::provider::{
    CallTiming, Model, ModelResponse, ProviderError, StopReason, StreamEvent, Usage,
};
use newt_core::sink::EventSink;
use newt_core::steering::NoSteering;
use newt_core::tools::{BuiltinTools, CallContext, ToolHost, ToolOutput};
use newt_core::turn::{TurnDeps, TurnInput, TurnOutcome, TurnSettings, run_turn};
use tokio_util::sync::CancellationToken;

/// Keeps the messages of every request, and refuses those with an image when
/// told to.
#[derive(Default)]
struct Looks {
    refuses_images: bool,
    seen: Mutex<Vec<Vec<Part>>>,
}

impl Model for Looks {
    fn stream(
        &self,
        request: &ModelRequest<'_>,
        _cancel: &CancellationToken,
        _on_event: &mut (dyn FnMut(StreamEvent) + Send),
    ) -> impl Future<Output = Result<ModelResponse, ProviderError>> + Send {
        let parts: Vec<Part> = request
            .prompt
            .scratch
            .iter()
            .flat_map(|message| message.parts.clone())
            .collect();
        let refused =
            self.refuses_images && parts.iter().any(|part| matches!(part, Part::Image(_)));
        self.seen.lock().unwrap().push(parts);
        std::future::ready(if refused {
            Err(ProviderError::Status {
                status: 400,
                body: "Could not process image".into(),
            })
        } else {
            Ok(ModelResponse {
                message: Message {
                    role: Role::Assistant,
                    parts: vec![Part::text("Got it.")],
                },
                usage: Usage::default(),
                stop: StopReason::EndTurn,
                timing: CallTiming::default(),
                response_id: None,
                request_ids: BTreeMap::new(),
            })
        })
    }
}

struct NoTools;

impl ToolHost for NoTools {
    fn call(
        &self,
        _call: &ToolCall,
        _context: &CallContext,
    ) -> impl Future<Output = ToolOutput> + Send {
        std::future::ready(ToolOutput::default())
    }
}

struct Quiet;

impl EventSink for Quiet {
    fn emit(&self, _event: Event) {}
}

async fn run(model: &Looks, images: Vec<Image>) -> TurnOutcome {
    let mut parts: Vec<Part> = images.into_iter().map(Part::Image).collect();
    parts.push(Part::text("Which one?"));
    run_turn(
        &TurnDeps {
            model,
            host: &NoTools,
            steering: &NoSteering,
            journal: &NoJournal,
            history: &newt_core::commit::Retained,
            sink: &Quiet,
            cancel: &CancellationToken::new(),
        },
        TurnInput {
            session: "customer-1",
            cache_key: "customer-1",
            turn: "turn-9",
            system: "You are a helpful agent.",
            external_tools: &[],
            history: &[],
            context: None,
            events: vec![Message {
                role: Role::User,
                parts,
            }],
            capabilities: &[],
            replay: Vec::new(),
            approved: Vec::new(),
        },
        &TurnSettings {
            model: "looks",
            first_call_effort: None,
            effort: None,
            max_output_tokens: 1024,
            max_model_calls: 2,
            max_turn_tokens: None,
            recite: false,
            require_end_turn: false,
            builtin_tools: BuiltinTools::ALL,
            lane: Lane::Interactive,
            reset: false,
            streams_text: false,
            compaction: None,
        },
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn a_request_refused_with_images_is_sent_once_more_without_them() {
    let model = Looks {
        refuses_images: true,
        ..Looks::default()
    };
    let outcome = run(&model, vec![Image::new(b"GIF89a").unwrap()]).await;
    assert_eq!(outcome.reply.as_deref(), Some("Got it."));
    let seen = model.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(
        seen[1],
        [
            Part::text("[an image left out: the model's provider refused the request]"),
            Part::text("Which one?"),
        ]
    );
}

#[tokio::test]
async fn a_turn_shows_only_as_many_images_as_a_request_can_hold() {
    let mut bytes = vec![0; MAX_IMAGE_BYTES];
    bytes[..4].copy_from_slice(b"GIF8");
    let model = Looks::default();
    run(&model, vec![Image::new(&bytes).unwrap(); 5]).await;
    let seen = model.seen.lock().unwrap();
    let shown = seen[0]
        .iter()
        .filter(|part| matches!(part, Part::Image(_)))
        .count();
    assert_eq!(shown, 4);
    assert_eq!(
        seen[0][4],
        Part::text("[an image left out: this turn already holds as many as fit]")
    );
}
