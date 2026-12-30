//! Synchronization engine: database, reconciler, queue and workspaces. No platform code.

mod actor;
mod code;
mod engine;
mod exec;
pub mod local;
pub mod names;
mod provider;
mod reconcile;
mod remote;
mod settings;
mod shared;
mod status;
mod store;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
#[cfg(test)]
mod tests;
mod watch;

pub use actor::Choice;
pub use code::{Error, ErrorCode, Result};
pub use engine::{
    AvailableWorkspace, Engine, PendingFile, PendingSignIn, Providers, SearchHit, SignInError,
    TargetCheck,
};
pub use provider::{
    Availability, ContentFetcher, LocalEvent, LocalNode, LocalProvider, LocalUsage, LocalVersion,
    Mode, WorkspaceConfig, WorkspaceId,
};
pub use remote::{Remote, Upload};
pub use settings::Settings;
pub use status::{
    AccountInfo, ConflictInfo, Connection, Direction, Finished, Notice, StatusSnapshot, Transfer,
    WorkspaceInfo, WorkspaceState,
};
