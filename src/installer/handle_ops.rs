//! Windows handle-bound file operations (transaction TOCTOU hardening).
//!
//! Every helper opens the parent directory with `FILE_FLAG_OPEN_REPARSE_POINT`,
//! verifies with `GetFileInformationByHandleEx(FileAttributeTagInfo)` that the
//! handle is a real directory (not a junction/symlink), and keeps the handle
//! alive across the mutation with `FILE_SHARE_DELETE` denied, so the directory
//! cannot be renamed or replaced while the write runs. The source file of a
//! rename is bound to its verified handle; the destination/creation is an
//! atomic `create_new` or `ReplaceIfExists=false` operation under the pinned
//! parent, so a junction planted after validation cannot redirect it.

use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FileAttributeTagInfo, FileRenameInfo, GetFileInformationByHandleEx,
    SetFileInformationByHandle, DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_RENAME_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING, SYNCHRONIZE,
};

use crate::error::{MsvcKitError, Result};

pub(crate) struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            if self.0 != INVALID_HANDLE_VALUE && !self.0.is_null() {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

impl OwnedHandle {
    fn as_raw(&self) -> HANDLE {
        self.0
    }
}

fn wide(path: &Path) -> Vec<u16> {
    let mut value: Vec<u16> = path.as_os_str().encode_wide().collect();
    value.push(0);
    value
}

fn last_error(context: &str) -> MsvcKitError {
    let code = unsafe { GetLastError() };
    MsvcKitError::Other(format!("{context}: Win32 error {code}"))
}

/// Open a directory handle, refusing reparse points on the handle itself.
pub(crate) fn open_verified_directory(path: &Path) -> Result<OwnedHandle> {
    let raw = unsafe {
        CreateFileW(
            wide(path).as_ptr(),
            FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            // Deliberately no FILE_SHARE_DELETE: while held, the verified
            // directory cannot be renamed or deleted, so an ancestor swap
            // cannot redirect a later path-based create/rename.
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE || raw.is_null() {
        return Err(last_error(&format!("cannot open directory {:?}", path)));
    }
    let handle = OwnedHandle(raw);
    let mut info = FILE_ATTRIBUTE_TAG_INFO {
        FileAttributes: 0,
        ReparseTag: 0,
    };
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw(),
            FileAttributeTagInfo,
            &mut info as *mut _ as *mut core::ffi::c_void,
            std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(last_error(&format!(
            "cannot verify directory handle {:?}",
            path
        )));
    }
    if info.FileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)
        != FILE_ATTRIBUTE_DIRECTORY
    {
        return Err(MsvcKitError::Other(format!(
            "Refusing reparse point or non-directory at {:?}",
            path
        )));
    }
    Ok(handle)
}

/// Open the source file to be renamed and bind it to a verified handle.
/// The handle is opened *before* the last fault hook so a later path swap
/// cannot substitute an outside file.
pub(crate) fn open_regular_for_rename(path: &Path) -> Result<OwnedHandle> {
    open_regular_file(path)
}

/// Rename the file represented by `source` to `destination`.
///
/// The source is the kernel object captured by `open_regular_for_rename`;
/// `destination` uses `ReplaceIfExists=false`, so a file/junction that appears
/// there makes the operation fail instead of being replaced.
pub(crate) fn rename_open_file_to(
    source: &OwnedHandle,
    destination: &Path,
    _destination_root: &OwnedHandle,
) -> Result<()> {
    let mut destination_name: Vec<u16> = destination.as_os_str().encode_wide().collect();
    destination_name.push(0);
    let file_name_offset = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
    let struct_size = file_name_offset.saturating_add(destination_name.len().saturating_mul(2));
    let mut buffer = vec![0u8; struct_size];
    let rename = unsafe { &mut *(buffer.as_mut_ptr() as *mut FILE_RENAME_INFO) };
    rename.Anonymous.ReplaceIfExists = false;
    rename.RootDirectory = std::ptr::null_mut();
    rename.FileNameLength = ((destination_name.len() - 1) * 2) as u32;
    unsafe {
        std::ptr::copy_nonoverlapping(
            destination_name.as_ptr(),
            rename.FileName.as_ptr() as *mut u16,
            destination_name.len(),
        )
    };
    let ok = unsafe {
        SetFileInformationByHandle(
            source.as_raw(),
            FileRenameInfo,
            buffer.as_ptr() as *const core::ffi::c_void,
            struct_size as u32,
        )
    };
    if ok == 0 {
        return Err(last_error(&format!(
            "handle-bound rename to {:?} failed",
            destination
        )));
    }
    Ok(())
}

/// Copy into a `create_new` destination: the final component is created
/// atomically (an existing junction/file makes it fail), while the pinned
/// parent handles prevent an ancestor directory from being swapped.
pub(crate) fn copy_with_root_handle(
    source: &Path,
    destination: &Path,
    _destination_root: &OwnedHandle,
) -> Result<()> {
    let mut input = std::fs::File::open(source)?;
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)?;
    std::io::copy(&mut input, &mut output)?;
    output.flush()?;
    Ok(())
}

fn open_regular_file(path: &Path) -> Result<OwnedHandle> {
    let raw = unsafe {
        CreateFileW(
            wide(path).as_ptr(),
            DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE || raw.is_null() {
        return Err(last_error(&format!("cannot open regular file {:?}", path)));
    }
    let handle = OwnedHandle(raw);
    let mut info = FILE_ATTRIBUTE_TAG_INFO {
        FileAttributes: 0,
        ReparseTag: 0,
    };
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw(),
            FileAttributeTagInfo,
            &mut info as *mut _ as *mut core::ffi::c_void,
            std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    if ok == 0
        || info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || info.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0
    {
        return Err(MsvcKitError::Other(format!(
            "Refusing reparse point or non-regular file at {:?}",
            path
        )));
    }
    Ok(handle)
}
