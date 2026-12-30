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

/// Writes the TypeScript form of everything the desktop UI receives or sends into `dir`.
#[cfg(feature = "ts")]
pub fn export_types(dir: &std::path::Path) -> std::result::Result<(), ts_rs::ExportError> {
    use ts_rs::TS;
    let config = ts_rs::Config::new()
        .with_out_dir(dir)
        .with_large_int("number");
    StatusSnapshot::export_all(&config)?;
    Settings::export_all(&config)?;
    Choice::export_all(&config)?;
    AvailableWorkspace::export_all(&config)?;
    PendingFile::export_all(&config)?;
    TargetCheck::export_all(&config)?;
    SearchHit::export_all(&config)
}
