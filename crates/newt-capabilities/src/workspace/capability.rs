use std::time::Duration;

use futures_util::future::BoxFuture;
use newt_core::capability::{Capability, StepResult};
use newt_core::message::ToolCall;
use newt_core::tools::{CallContext, ToolDef, ToolOutput};

use super::Workspace;
use super::changes::{PageChanges, declared_invalidations, tell_pages_read};
use super::tools::{run_workspace_tool, workspace_tools};

/// The workspace as a turn uses it: `read_file`, `glob` and `grep`, the
/// page index that opens the turn, and the page changes tool results report.
#[derive(Debug, Clone)]
pub struct Pages {
    workspace: Workspace,
    index_wait: Duration,
}

impl Pages {
    /// `index_wait` bounds how long the turn waits for the listing to open
    /// with its page index. Past it the turn starts without the index; zero
    /// leaves the index out.
    pub const fn new(workspace: Workspace, index_wait: Duration) -> Self {
        Self {
            workspace,
            index_wait,
        }
    }
}

impl Capability for Pages {
    fn tools(&self) -> Vec<ToolDef> {
        workspace_tools()
    }

    fn opening(&self) -> BoxFuture<'_, Option<String>> {
        Box::pin(async move {
            if self.index_wait.is_zero() {
                return None;
            }
            match tokio::time::timeout(self.index_wait, self.workspace.index()).await {
                Ok(Ok(index)) => index.render(),
                Ok(Err(error)) => {
                    tracing::warn!(%error, "the workspace could not be listed; the turn starts without its page index");
                    None
                }
                Err(_) => {
                    tracing::info!(
                        wait_ms = self.index_wait.as_millis(),
                        "the workspace listing was not ready; the turn starts without its page index"
                    );
                    None
                }
            }
        })
    }

    fn journals(&self) -> bool {
        false
    }

    fn call<'a>(&'a self, call: &'a ToolCall) -> BoxFuture<'a, ToolOutput> {
        Box::pin(run_workspace_tool(call, &self.workspace))
    }

    fn call_context(&self, context: &mut CallContext) {
        tell_pages_read(context, &self.workspace.pages_read());
    }

    /// Applies what successful results say about pages: links to read
    /// ahead, invalidations (the tool's declared ones too) and new pages,
    /// noting the changed pages in the result the model sees. A replayed
    /// result only invalidates.
    fn after_step(&self, step: &mut [StepResult<'_>]) {
        let workspace = &self.workspace;
        let mut changed = false;
        for result in step.iter_mut() {
            let output = &mut *result.output;
            if output.is_error {
                continue;
            }
            let PageChanges {
                mut invalidate,
                pages,
                prefetch,
            } = PageChanges::take(output);
            if !result.replayed {
                workspace.prefetch(prefetch);
            }
            invalidate.extend(result.tool.map(declared_invalidations).unwrap_or_default());
            let mut touched = workspace.invalidate(&invalidate);
            if !result.replayed {
                touched.extend(workspace.put(pages));
            }
            if touched.is_empty() {
                continue;
            }
            changed = true;
            touched.sort();
            touched.dedup();
            output.content.push_str("\n(workspace pages changed: ");
            output.content.push_str(&touched.join(", "));
            output.content.push(')');
        }
        if changed {
            workspace.refresh_read_pages_in_background();
        }
    }
}
