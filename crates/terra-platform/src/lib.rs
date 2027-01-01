//! Host filesystem, local-socket, child-process, and code-memory operations.

#![cfg_attr(kani, recursion_limit = "256")]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod code_memory;
pub mod filesystem;
pub mod guest_runs;
pub mod local_socket;
pub mod process;
