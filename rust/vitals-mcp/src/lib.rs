//! MCP server (streamable HTTP, JSON-RPC 2.0) with consolidated tools.

pub mod server;
pub mod spec;
pub mod tools;

pub use server::{mcp_router, McpState, TokenValidator};
