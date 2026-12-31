//! trama: an agent harness on the AWS Strands SDK for Rust.
//!
//! It borrows one idea from each of three harnesses:
//! - from Pi, a small core: four always-on tools, a short system prompt, configurable extras;
//! - from Claude Code, the working surface: skills, MCP, permission rules, hooks, subagents,
//!   slash commands, plan mode;
//! - from OpenClaw, the always-on side: a gateway with messaging channels, a heartbeat, and
//!   memory kept in markdown files.

pub mod commands;
pub mod config;
#[cfg(feature = "gateway")]
pub mod gateway;
pub mod harness;
pub mod headless;
pub mod hooks;
pub mod models;
pub mod permissions;
pub mod repl;
pub mod session;
pub mod tools;
pub mod workspace;

pub(crate) fn private_dir(path: &std::path::Path) -> std::io::Result<()> {
    let mut dir = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
    dir.recursive(true).create(path)
}

pub(crate) fn private_file() -> std::fs::OpenOptions {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.write(true);
    options
}
