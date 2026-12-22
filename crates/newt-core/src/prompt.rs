//! The prompt a turn sends: its layers, tool specs, and the fingerprints that show
//! which layer changed between model calls.

use std::io::Write;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::message::Message;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effort {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lane {
    #[default]
    Interactive,
    Background,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayerFingerprint {
    pub hash: String,
    pub bytes: usize,
    pub items: usize,
    /// The layer piece by piece, in prompt order: the system prompt and each
    /// tool for the prefix, each message for history. Lets a report name the
    /// piece that changed when the cache missed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<PartFingerprint>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartFingerprint {
    /// Empty for a history message, which its position names.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub hash: String,
    pub bytes: usize,
}

impl LayerFingerprint {
    pub fn of<T: Serialize + ?Sized>(value: &T, items: usize) -> Self {
        let mut hashed = Fnv::default();
        Self::from_written(serde_json::to_writer(&mut hashed, value), &hashed, items)
    }

    fn from_written(written: serde_json::Result<()>, hashed: &Fnv, items: usize) -> Self {
        let (hash, bytes) = match written {
            Ok(()) => (hashed.hex(), hashed.bytes),
            Err(error) => {
                tracing::warn!(%error, "could not fingerprint a prompt layer");
                ("unserializable".to_owned(), 0)
            }
        };
        Self {
            hash,
            bytes,
            items,
            parts: Vec::new(),
        }
    }
}

/// A layer's JSON hashed as it is written, whole and piece by piece in one
/// pass.
#[derive(Default)]
struct LayerHasher {
    whole: Fnv,
    parts: Vec<PartFingerprint>,
}

impl LayerHasher {
    /// JSON between the pieces, part of the whole only.
    fn between(&mut self, json: &str) {
        self.whole.update(json.as_bytes());
    }

    fn part<T: Serialize + ?Sized>(&mut self, name: String, value: &T) -> serde_json::Result<()> {
        let mut part = Fnv::default();
        serde_json::to_writer(Both(&mut self.whole, &mut part), value)?;
        self.parts.push(PartFingerprint {
            name,
            hash: part.hex(),
            bytes: part.bytes,
        });
        Ok(())
    }

    /// The pieces as a JSON array.
    fn array<'t, T: Serialize + 't>(
        &mut self,
        pieces: impl IntoIterator<Item = (String, &'t T)>,
    ) -> serde_json::Result<()> {
        self.between("[");
        for (index, (name, piece)) in pieces.into_iter().enumerate() {
            if index > 0 {
                self.between(",");
            }
            self.part(name, piece)?;
        }
        self.between("]");
        Ok(())
    }

    fn finish(self, written: serde_json::Result<()>, items: usize) -> LayerFingerprint {
        LayerFingerprint {
            parts: self.parts,
            ..LayerFingerprint::from_written(written, &self.whole, items)
        }
    }
}

/// FNV-1a over the bytes written to it.
struct Fnv {
    hash: u64,
    bytes: usize,
}

impl Default for Fnv {
    fn default() -> Self {
        Self {
            hash: 0xcbf2_9ce4_8422_2325,
            bytes: 0,
        }
    }
}

impl Fnv {
    fn update(&mut self, bytes: &[u8]) {
        self.hash = bytes.iter().fold(self.hash, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        });
        self.bytes += bytes.len();
    }

    fn hex(&self) -> String {
        format!("{:016x}", self.hash)
    }
}

impl Write for Fnv {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Writes to two hashes at once.
struct Both<'a>(&'a mut Fnv, &'a mut Fnv);

impl Write for Both<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.update(bytes);
        self.1.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The FNV-1a hash of `bytes` in hex.
pub(crate) fn fnv1a_hex(bytes: &[u8]) -> String {
    let mut hashed = Fnv::default();
    hashed.update(bytes);
    hashed.hex()
}

#[derive(Debug, Clone, Copy)]
pub struct Prompt<'a> {
    pub system: &'a str,
    pub tools: &'a [ToolSpec],
    pub history: &'a [Message],
    pub scratch: &'a [Message],
}

impl<'a> Prompt<'a> {
    pub fn messages(self) -> impl Iterator<Item = &'a Message> + use<'a> {
        self.history.iter().chain(self.scratch)
    }
}

impl Prompt<'_> {
    pub fn prefix_fingerprint(&self) -> LayerFingerprint {
        let mut layer = LayerHasher::default();
        layer.between("[");
        let written = layer.part("system".to_owned(), self.system).and_then(|()| {
            layer.between(",");
            layer.array(
                self.tools
                    .iter()
                    .map(|tool| (format!("tool `{}`", tool.name), tool)),
            )
        });
        layer.between("]");
        layer.finish(written, self.tools.len())
    }

    pub fn history_fingerprint(&self) -> LayerFingerprint {
        let mut layer = LayerHasher::default();
        let written = layer.array(self.history.iter().map(|message| (String::new(), message)));
        layer.finish(written, self.history.len())
    }

    pub fn scratch_fingerprint(&self) -> LayerFingerprint {
        LayerFingerprint::of(self.scratch, self.scratch.len())
    }

    pub fn last_history_index(&self) -> Option<usize> {
        self.history.len().checked_sub(1)
    }

    pub fn last_message_index(&self) -> Option<usize> {
        (self.history.len() + self.scratch.len()).checked_sub(1)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ModelRequest<'a> {
    pub model: &'a str,
    pub prompt: Prompt<'a>,
    pub effort: Option<Effort>,
    pub max_output_tokens: u32,
    pub cache_key: &'a str,
    pub lane: Lane,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::Message;

    #[test]
    fn fingerprints_are_stable_and_change_with_content() {
        let first = [Message::user_text("hi")];
        let same = [Message::user_text("hi")];
        let other = [Message::user_text("hi!")];
        assert_eq!(
            LayerFingerprint::of(&first[..], 1),
            LayerFingerprint::of(&same[..], 1)
        );
        assert_ne!(
            LayerFingerprint::of(&first[..], 1).hash,
            LayerFingerprint::of(&other[..], 1).hash
        );
    }

    #[test]
    fn a_layer_hashed_by_piece_has_the_hash_of_its_json() {
        let tool = |name: &str| ToolSpec {
            name: name.to_owned(),
            description: "reads".to_owned(),
            input_schema: serde_json::json!({ "type": "object" }),
        };
        let history = [Message::user_text("hi"), Message::user_text("there")];
        let tools = [tool("read"), tool("write")];
        for count in 0..=2 {
            let prompt = Prompt {
                system: "Be \"brief\".",
                tools: &tools[..count],
                history: &history[..count],
                scratch: &[],
            };

            let prefix = prompt.prefix_fingerprint();
            let past = prompt.history_fingerprint();

            let whole = LayerFingerprint::of(&(prompt.system, prompt.tools), count);
            assert_eq!((prefix.hash, prefix.bytes), (whole.hash, whole.bytes));
            assert_eq!(prefix.parts.len(), count + 1);
            let whole = LayerFingerprint::of(prompt.history, count);
            assert_eq!((past.hash, past.bytes), (whole.hash, whole.bytes));
            for (part, message) in past.parts.iter().zip(prompt.history) {
                assert_eq!(part.hash, LayerFingerprint::of(message, 1).hash);
            }
        }
    }
}
