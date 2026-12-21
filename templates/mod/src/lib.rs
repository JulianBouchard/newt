//! A newt mod: adds a note to the end of every agent's system prompt. Swap
//! the capability for the slot your mod needs; `newt::mods` lists them all.

use newt::mods::{
    BoxFuture, Capability, CapabilitySource, Mod, Slots, ToolCall, ToolDef, ToolOutput, TurnScope,
};
use serde::Deserialize;

/// The mod, as `newt build` builds it in.
pub fn newt_mod() -> Note {
    Note
}

#[derive(Debug)]
pub struct Note;

/// Read from `[mods.{{project-name | remove_first: "newt-mod-"}}]` in server.toml.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    note: String,
}

impl Mod for Note {
    const NAME: &'static str = "{{project-name | remove_first: "newt-mod-"}}";
    type Config = Settings;

    fn install(self, settings: Settings, slots: &mut Slots) -> anyhow::Result<()> {
        slots.capability(Noted(settings.note));
        Ok(())
    }
}

#[derive(Debug)]
struct Noted(String);

impl CapabilitySource for Noted {
    fn for_turn(&self, _turn: TurnScope<'_>) -> Option<Box<dyn Capability>> {
        Some(Box::new(Noted(self.0.clone())))
    }
}

impl Capability for Noted {
    fn tools(&self) -> Vec<ToolDef> {
        Vec::new()
    }

    fn system(&self) -> Option<String> {
        Some(self.0.clone())
    }

    fn call<'a>(&'a self, _call: &'a ToolCall) -> BoxFuture<'a, ToolOutput> {
        Box::pin(std::future::ready(ToolOutput::error("this mod has no tools")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_turn_gets_the_note() {
        let source = Noted("Answer in the language the person writes in.".to_owned());
        let turn = TurnScope {
            agent: "assistant",
            key: "ana",
            turn_id: "t1",
        };

        let capability = source.for_turn(turn).expect("a capability for every turn");

        assert_eq!(
            capability.system().as_deref(),
            Some("Answer in the language the person writes in.")
        );
    }
}
