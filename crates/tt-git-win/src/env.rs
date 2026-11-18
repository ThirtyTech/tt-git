//! This process's environment.

use std::ffi::OsStr;

/// Sets this process's `PATH`, for itself and every program it starts
/// from now on.
pub fn set_path(path: &OsStr) {
    // SAFETY: `set_var` is unsafe because of POSIX's `setenv`, which races
    // with other threads reading the environment. This module is built only
    // on Windows, where the standard library documents `set_var` as always
    // safe to call, from any thread: it goes through
    // `SetEnvironmentVariableW`, which holds the process's environment lock.
    unsafe { std::env::set_var("PATH", path) };
}
