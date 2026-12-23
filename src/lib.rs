//! Muistio: one memory for all your coding agents, with notes anchored to their sources.
//!
//! A memory is written only on purpose (an explicit `remember`, or a lesson the
//! user approved), is anchored to the source it was learned from, and is
//! injected into context only within a fixed token budget.

pub mod agents;
pub mod anchor;
pub mod banner;
pub mod budget;
pub mod cjk;
pub mod claude_mem;
pub mod cli;
pub mod commands;
pub mod deadline;
pub mod doctor;
pub mod eval;
pub mod gate;
pub mod hook;
pub mod import;
pub mod inject;
pub mod install;
pub mod lexicon;
pub mod mcp;
pub mod migrate;
pub mod model;
pub mod paths;
pub mod redact;
pub mod search;
pub mod serve;
pub mod statusline;
pub mod store;
pub mod sync;
pub mod transfer;
pub mod verify;
pub mod view;
pub mod worklog;
