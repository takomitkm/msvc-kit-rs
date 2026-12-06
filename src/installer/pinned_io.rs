//! Handle-bound filesystem operations for transaction commit.
//!
//! On Windows, validation and mutation are bound to the same kernel file
//! object: a directory is opened with `FILE_FLAG_OPEN_REPARSE_POINT`, checked
//! with `GetFileInformationByHandleEx(FileAttributeTagInfo)`, and the install
//! rename is performed with `SetFileInformationByHandle(FileRenameInfo)` using
//! that directory handle as `RootDirectory`. A post-validation junction swap
//! therefore cannot redirect the write outside the validated directory.
//!
//! On non-Windows platforms the same helper re-runs the path-based reparse
//! guard immediately before the write. That narrows but does not eliminate
//! the check-to-use race there; the Windows-specific threat model this PR
//! targets is closed by the handle-bound path.

use std::path::{Path, PathBuf};

use crate::error::{MsvcKitError, Result};

use super::path_safety::check_no_reparse_within;

/// Validate a destination directory and return a token that keeps the
/// validated directory object alive until the mutation is done.
#[cfg(windows)]
pub(crate) struct PinnedDir(pub(crate) super::handle_ops::OwnedHandle);
#[cfg(not(windows))]
pub(crate) struct PinnedDir;
#[cfg(windows)]
pub(crate) struct PinnedFile(pub(crate) super::handle_ops::OwnedHandle);
#[cfg(not(windows))]
pub(crate) struct PinnedFile(std::path::PathBuf);

impl PinnedDir {
    pub(crate) fn open(root: &Path, target: &Path) -> Result<Self> {
        check_no_reparse_within(root, target)?;
        let parent = target.parent().ok_or_else(|| {
            MsvcKitError::Other(format!("Target has no parent directory: {:?}", target))
        })?;
        #[cfg(windows)]
        {
            let handle = super::handle_ops::open_verified_directory(parent)?;
            Ok(Self(handle))
        }
        #[cfg(not(windows))]
        {
            let _ = parent;
            Ok(Self)
        }
    }
}

/// Copy `source` to `target` while the validated directory object stays open.
pub(crate) fn copy_pinned(source: &Path, target: &Path, pinned: &PinnedDir) -> Result<()> {
    #[cfg(windows)]
    {
        super::handle_ops::copy_with_root_handle(source, target, &pinned.0)
    }
    #[cfg(not(windows))]
    {
        let _ = pinned;
        std::fs::copy(source, target)?;
        Ok(())
    }
}

/// Capture a handle to the regular file that will be renamed. Called before
/// the last fault hook so a later path swap cannot substitute another file.
pub(crate) fn open_rename_file(root: &Path, target: &Path) -> Result<PinnedFile> {
    check_no_reparse_within(root, target)?;
    #[cfg(windows)]
    {
        Ok(PinnedFile(super::handle_ops::open_regular_for_rename(
            target,
        )?))
    }
    #[cfg(not(windows))]
    {
        Ok(PinnedFile(target.to_path_buf()))
    }
}

/// Rename the captured file object to `destination` while the destination
/// directory stays pinned. On Windows the source is the verified kernel
/// object, not a re-resolved path.
pub(crate) fn rename_pinned(
    source: &PinnedFile,
    destination: &Path,
    destination_root: &PinnedDir,
) -> Result<()> {
    #[cfg(windows)]
    {
        super::handle_ops::rename_open_file_to(&source.0, destination, &destination_root.0)
    }
    #[cfg(not(windows))]
    {
        let _ = destination_root;
        std::fs::rename(&source.0, destination)?;
        Ok(())
    }
}

/// Return the parent path for diagnostics.
pub(crate) fn parent(path: &Path) -> Result<PathBuf> {
    path.parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| MsvcKitError::Other(format!("Path has no parent: {:?}", path)))
}
