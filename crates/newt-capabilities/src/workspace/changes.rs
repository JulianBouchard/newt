//! What tools, results and calls tell each other about pages, kept in their
//! [`Extensions`]: a tool's declared invalidations, a result's page changes
//! and the pages a call's turn has read. The keys a result uses are the ones
//! its journaled form has always had.

use newt_core::tools::{CallContext, Extensions, ToolDef, ToolOutput};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Page, PageKey};

const INVALIDATE: &str = "invalidate";
const PAGES: &str = "pages";
const PREFETCH: &str = "prefetch";
const INVALIDATES: &str = "newt/invalidates";
/// The pages a call's turn has read, as every MCP call is told them.
pub const PAGES_READ: &str = "newt/pages_read";

/// What a tool result says about pages: prefixes whose pages are stale, new
/// pages it wrote, and pages it links to, to read ahead.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageChanges {
    pub invalidate: Vec<PageKey>,
    pub pages: Vec<Page>,
    pub prefetch: Vec<PageKey>,
}

impl PageChanges {
    /// The changes a result carries.
    pub fn of(output: &ToolOutput) -> Self {
        let read = |key: &str| output.extensions.get(key).cloned();
        Self {
            invalidate: parsed(INVALIDATE, read(INVALIDATE)),
            pages: parsed(PAGES, read(PAGES)),
            prefetch: parsed(PREFETCH, read(PREFETCH)),
        }
    }

    /// The changes a result carries, removed from it.
    pub fn take(output: &mut ToolOutput) -> Self {
        let mut take = |key: &str| output.extensions.remove(key);
        Self {
            invalidate: parsed(INVALIDATE, take(INVALIDATE)),
            pages: parsed(PAGES, take(PAGES)),
            prefetch: parsed(PREFETCH, take(PREFETCH)),
        }
    }

    /// Writes each kind of change this holds into the result, replacing what
    /// the result had of that kind.
    pub fn put(self, output: &mut ToolOutput) {
        put(&mut output.extensions, INVALIDATE, &self.invalidate);
        put(&mut output.extensions, PAGES, &self.pages);
        put(&mut output.extensions, PREFETCH, &self.prefetch);
    }
}

/// The page prefixes a successful call of this tool makes stale.
pub fn declared_invalidations(tool: &Extensions) -> Vec<PageKey> {
    parsed(INVALIDATES, tool.get(INVALIDATES).cloned())
}

/// Declares the page prefixes a successful call of this tool makes stale.
pub fn declare_invalidations(tool: &mut ToolDef, prefixes: &[PageKey]) {
    put(&mut tool.extensions, INVALIDATES, prefixes);
}

/// The pages a call's turn has read.
pub fn pages_read(context: &CallContext) -> Vec<PageRead> {
    parsed(PAGES_READ, context.extensions.get(PAGES_READ).cloned())
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageRead {
    pub path: String,
    pub version: String,
}

pub(super) fn tell_pages_read(context: &mut CallContext, read: &[PageRead]) {
    context
        .extensions
        .insert(PAGES_READ.to_owned(), serde_json::json!(read));
}

fn put<T: Serialize>(extensions: &mut Extensions, key: &str, items: &[T]) {
    if items.is_empty() {
        return;
    }
    extensions.insert(key.to_owned(), serde_json::json!(items));
}

fn parsed<T: DeserializeOwned + Default>(key: &str, value: Option<Value>) -> T {
    let Some(value) = value else {
        return T::default();
    };
    serde_json::from_value(value).unwrap_or_else(|error| {
        tracing::warn!(key, %error, "ignoring malformed page data");
        T::default()
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_result_journaled_before_extensions_still_reads_its_page_changes() {
        let journaled = json!({
            "content": "saved",
            "is_error": false,
            "summary": null,
            "invalidate": [["tasks"]],
            "pages": [{ "key": ["tasks", "1"], "path": "tasks/1.md", "version": "v1", "content": "Call Ana" }],
            "prefetch": [["roles", "acme"]],
        });
        let mut output: ToolOutput = serde_json::from_value(journaled.clone()).unwrap_or_default();
        let changes = PageChanges::of(&output);
        assert_eq!(changes.invalidate, [vec!["tasks".to_owned()]]);
        assert_eq!(changes.pages[0].path, "tasks/1.md");
        assert_eq!(
            changes.prefetch,
            [vec!["roles".to_owned(), "acme".to_owned()]]
        );
        assert_eq!(serde_json::to_value(&output).ok(), Some(journaled));
        assert_eq!(PageChanges::take(&mut output), changes);
        assert!(output.extensions.is_empty());
    }

    #[test]
    fn empty_changes_leave_the_result_untouched_and_bad_data_reads_as_none() {
        let mut output = ToolOutput::ok("done");
        PageChanges::default().put(&mut output);
        assert!(output.extensions.is_empty());
        output
            .extensions
            .insert(INVALIDATE.to_owned(), json!("not a key list"));
        assert_eq!(PageChanges::of(&output), PageChanges::default());
    }
}
