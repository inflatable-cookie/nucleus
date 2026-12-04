//! Shared MCP JSON-RPC 2.0 server core, tool catalog, and Streamable HTTP endpoint.
//!
//! Both HTTP (`/mcp`) and stdio (`nucleus mcp`) transports delegate to [`handle_message`]
//! with an authenticated [`McpActor`] so they share one tool surface, one schema catalog,
//! and one authority boundary.

mod catalog;
pub(crate) mod http;
mod protocol;
mod tools;

pub use protocol::{
    JsonRpcError, JsonRpcResponse, MCP_PROTOCOL_VERSION, ToolCallResult, handle_message,
};
