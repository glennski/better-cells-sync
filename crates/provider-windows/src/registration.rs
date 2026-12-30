//! Registration of the sync root, architecture section 9. It persists across restarts.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use cloud_filter::root::{
    HydrationPolicy, HydrationType, PopulationType, SecurityId, SupportedAttribute, SyncRootId,
    SyncRootIdBuilder, SyncRootInfo, active_roots, is_supported,
};
use sync_core::local::plain;
use sync_core::{Error, ErrorCode, Result};
use windows::Win32::Storage::FileSystem::{GetVolumeInformationW, GetVolumePathNameW};
use windows::core::HSTRING;

use crate::entry::cf_error;

const PROVIDER: &str = "BetterCells";
const DISPLAY_NAME: &str = "Better Cells";

fn unavailable(detail: impl std::fmt::Display) -> Error {
    Error::new(ErrorCode::ProviderUnavailable, detail)
}

/// Cloud Files needs a supporting system and an NTFS volume.
pub fn check_supported(folder: &Path) -> Result<()> {
    if !is_supported().map_err(unavailable)? {
        return Err(unavailable("Windows has no Cloud Files support"));
    }
    let path = HSTRING::from(plain(folder).as_os_str());
    let mut volume = [0u16; 261];
    let mut file_system = [0u16; 32];
    // SAFETY: both calls get valid NUL terminated strings and buffers with their real length.
    unsafe {
        GetVolumePathNameW(&path, &mut volume).map_err(unavailable)?;
        GetVolumeInformationW(
            windows::core::PCWSTR(volume.as_ptr()),
            None,
            None,
            None,
            None,
            Some(&mut file_system),
        )
        .map_err(unavailable)?;
    }
    let end = file_system.iter().position(|c| *c == 0).unwrap_or(0);
    if String::from_utf16_lossy(&file_system[..end]) == "NTFS" {
        Ok(())
    } else {
        Err(unavailable("the folder is not on an NTFS volume"))
    }
}

fn id_for(account_id: &str) -> Result<SyncRootId> {
    let user = SecurityId::current_user().map_err(cf_error)?;
    // `!` separates the parts of the id.
    let account = account_id.replace('!', "_");
    Ok(SyncRootIdBuilder::new(PROVIDER)
        .user_security_id(user)
        .account_name(account)
        .build())
}

fn same_folder(a: &Path, b: &Path) -> bool {
    plain(a).to_string_lossy().to_lowercase() == plain(b).to_string_lossy().to_lowercase()
}

fn register(id: &SyncRootId, folder: &Path, epoch: u64) -> Result<()> {
    let exe = std::env::current_exe()?;
    let mut info = SyncRootInfo::default();
    info.set_display_name(DISPLAY_NAME);
    info.set_icon(format!("{},0", exe.display()));
    info.set_version(env!("CARGO_PKG_VERSION"));
    info.set_path(plain(folder)).map_err(cf_error)?;
    info.set_hydration_type(HydrationType::Progressive);
    info.set_hydration_policy(HydrationPolicy::AutoDehydrationAllowed);
    info.set_population_type(PopulationType::AlwaysFull);
    info.set_supported_attribute(
        SupportedAttribute::FileLastWriteTime | SupportedAttribute::PreserveInSyncForSyncEngine,
    );
    info.set_allow_pinning(true);
    info.set_blob(&epoch.to_le_bytes());
    id.register(info).map_err(cf_error)
}

/// Makes sure `folder` is the registered sync root of the account and answers the number of
/// this registration.
///
/// `initialized`: a workspace was synchronized below this folder before. Then a missing or
/// different registration is an error: Windows may have removed placeholders with it, which
/// must not look like deletions by the user (rules 1 and 2).
pub fn ensure(folder: &Path, account_id: &str, initialized: bool) -> Result<u64> {
    let id = id_for(account_id)?;
    if id.is_registered().map_err(cf_error)? {
        let info = id.info().map_err(cf_error)?;
        let epoch = info.blob().try_into().map(u64::from_le_bytes).ok();
        match epoch {
            Some(epoch) if same_folder(&info.path(), folder) => {
                // An update may have moved the program or changed the version.
                let exe = std::env::current_exe()?;
                let icon = format!("{},0", exe.display());
                if info.icon().to_string_lossy() != icon
                    || info.version().to_string_lossy() != env!("CARGO_PKG_VERSION")
                {
                    register(&id, folder, epoch)?;
                }
                return Ok(epoch);
            }
            _ if initialized => {
                return Err(Error::new(
                    ErrorCode::LocalRootMissing,
                    "the folder is not the registered one",
                ));
            }
            _ => id.unregister().map_err(cf_error)?,
        }
    } else if initialized {
        return Err(Error::new(
            ErrorCode::LocalRootMissing,
            "the folder is not registered any more",
        ));
    }
    let epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1, |d| d.as_nanos() as u64);
    register(&id, folder, epoch)?;
    Ok(epoch)
}

pub fn unregister(account_id: &str) -> Result<()> {
    let id = id_for(account_id)?;
    if id.is_registered().map_err(cf_error)? {
        id.unregister().map_err(cf_error)?;
    }
    Ok(())
}

/// Every sync root of this application with its folder.
pub fn roots() -> Result<Vec<(SyncRootId, PathBuf)>> {
    let mut found = Vec::new();
    for info in active_roots().map_err(cf_error)? {
        let id = info.id();
        let (provider, _, _) = id.to_components();
        if provider.to_string_lossy() == PROVIDER {
            let folder = id.info().map_err(cf_error)?.path();
            found.push((id, folder));
        }
    }
    Ok(found)
}
