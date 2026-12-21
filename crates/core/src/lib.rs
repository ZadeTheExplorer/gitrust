//! Git operations and app state shared by the gitrust desktop app and TUI.
//! Nothing in here depends on a UI toolkit.

pub mod accounts;
pub mod branch_list;
pub mod branch_ops;
pub mod compare;
pub mod conflicts;
pub mod filter;
pub mod git_ops;
pub mod ide;
pub mod logging;
pub mod partial;
pub mod rebase;
pub mod scan;
pub mod state;
pub mod sync;
pub mod text;
pub mod web;
pub mod worker;
