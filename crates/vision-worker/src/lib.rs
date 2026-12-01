//! The isolated local vision helper. [`serve`] is the helper's side of its
//! private socket; [`host`] spawns and supervises it. A native crash in the
//! model runtime ends only that process, and ending the process is how its
//! memory is released and a stuck job is cancelled.

#[cfg(target_os = "linux")]
pub mod host;
pub mod prompt;
#[cfg(target_os = "linux")]
pub mod serve;

use std::time::Duration;

/// Model threads. A vision job never runs beside another operation.
pub const THREADS: u32 = 4;
/// A helper with nothing to do for this long exits, releasing the model.
pub const IDLE_UNLOAD: Duration = Duration::from_secs(120);
