//! Test helpers for tt-git.
//!
//! - [`Sandbox`]: hermetic throwaway repos (fake `$HOME`, fixed author and
//!   dates, optional bare remotes), from `tt-git-sandbox`.
//! - [`TestDriver`]: runs the real `App` in-process on a `TestBackend` and
//!   waits for idle after every key.
//! - [`mock::Mock`]: the mock project the docs screenshots show.

mod driver;
pub mod mock;
mod plugin;

pub use driver::TestDriver;
pub use plugin::{PluginFixture, SandboxPlugins, read_records};
pub use tt_git_sandbox::{BASE_TIME, NOW, Sandbox};
