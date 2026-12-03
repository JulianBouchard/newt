//! newt's MCP backend: an agent is its home MCP server. Its instructions are
//! the system prompt, its resources the workspace pages, its tools what the
//! agent can do; the servers it adds bring more of each.
//!
//! [`home::HomeBackend`] prepares each turn from the home server for
//! newt-server's runner, and [`mcp`] is the client underneath: connections,
//! tools and calls, pages, templates and skills.

pub mod home;
pub mod mcp;
