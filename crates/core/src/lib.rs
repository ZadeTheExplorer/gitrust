//! Git operations and app state shared by the gitrust desktop app and TUI.
//! Nothing in here depends on a UI toolkit.

pub mod branch_ops;
pub mod compare;
pub mod conflicts;
pub mod git_ops;
#[cfg(feature = "github")]
pub mod github;
pub mod ide;
pub mod partial;
pub mod rebase;
pub mod scan;
pub mod state;
pub mod text;
pub mod worker;
