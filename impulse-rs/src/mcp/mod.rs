//! MCP server integration — exposes Impulse tools via Model Context Protocol.
//!
//! Wraps the dynamic [`ToolRegistry`](crate::tooling::ToolRegistry) in an
//! MCP server that external coding agents can connect to over stdio or TCP.
//! [`protocol`] holds the JSON-RPC framing and protocol-version handling;
//! [`server`] translates `tools/*` and `resources/*` requests into registry
//! lookups, capability checks, and tool execution.

pub mod protocol;
pub mod server;

pub use server::McpServer;
