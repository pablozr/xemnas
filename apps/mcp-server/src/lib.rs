//! Read-only MCP server over stdio: agents open decisions and search the
//! project context of the running xemnas app through its local API.
#![warn(missing_docs)]

pub mod backend;
pub mod hook;
pub mod install_hooks;
pub mod protocol;
