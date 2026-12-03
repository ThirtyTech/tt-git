//! Git backend, data models and output parsers shared by every tt-git crate.
//!
//! All git access goes through the git CLI ([`git::GitCli`]) rather than a
//! library binding: it streams `--topo-order --all` logs fastest (using the
//! commit-graph), and fetch/push get the user's real credential helpers,
//! SSH config and hooks on every platform.

pub mod blame;
pub mod branches;
#[cfg(windows)]
mod folder;
pub mod git;
pub mod ignored;
pub mod model;
mod oid;
pub mod ops;
pub mod parse;
pub mod patch;
pub mod paths;
pub mod repo;
pub mod time;
pub mod undo;
pub mod update;

pub use blame::{Blame, BlameCommit, BlameLine, Recency, follow_line};
pub use branches::{AheadBehind, BaseBranches, BranchEntry, BranchState, CheckoutPlan};
pub use git::{GitCli, GitError};
pub use ignored::IgnoreRules;
pub use model::*;
pub use ops::{
    BranchDeletes, DiscardKind, DiscardScope, FAST_FORWARD_UP_TO_DATE, GoneBranches, IGNORE_TRACKED, IgnoreTarget,
    PatchOp, ResetMode, ResetPlan, STAGED_ASIDE, StageSide, StashScope, UNDO_CHANGES_KEPT, ignore_pattern,
};
pub use repo::{
    LogFilter, LogOrder, LogScope, RemoteConfig, Repo, SearchIn, ignores_case, message_prefixes, message_regex,
};
pub use undo::{NoStep, UndoStep, UndoTarget};
