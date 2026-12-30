//! Brings the two sides of one workspace together, architecture section 5.

mod decide;

pub use decide::{Decision, LocalState, decide, remote_changed};
