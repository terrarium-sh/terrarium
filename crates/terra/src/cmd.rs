//! One file per command: each holds its `run` and the machinery only it uses.

pub mod completions;
pub mod detach;
pub mod exec;
pub mod files;
pub mod logs;
pub mod ls;
pub mod prune;
pub mod reconfigure;
pub mod rm;
pub mod sessions;
pub mod setup;
pub mod show;
pub mod start;
pub mod stop;
pub mod storage;
