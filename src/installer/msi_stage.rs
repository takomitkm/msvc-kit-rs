//! Short-path staging for MSI administrative extraction.
//!
//! `msiexec /a` builds every output path itself and writes through the Win32
//! `MAX_PATH` limit (260 characters). Windows SDK 28000 ships Reference/WinMD
//! paths of ~200 characters; adding the transaction workspace prefix
//! (`.msvc-kit/transactions/<id>/packages/<package>`) pushes those files past
//! the limit and the MSI aborts with the generic 1603 (the verbose log names
//! `Error 1304: Error writing to file ...`).
//!
//! MSI payloads are therefore extracted into a short per-extraction workspace
//! under the user temp directory, then imported into the transaction staging
//! directory through [`SecureRoot`]. The import is handle-anchored and copies
//! bytes without going through a path that can be redirected by a junction in
//! the install root, so the transaction guarantees are unchanged; only the
//! external `msiexec` write target is shorter.
//!
//! The workspace name is deliberately tiny (`m` + 8 hex digits) so that even a
//! long `%TEMP%` leaves enough room for the SDK's deepest paths.

use std::io::Read as _;
use std::path::Path;
#[cfg(windows)]
use std::path::PathBuf;
#[cfg(windows)]
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(windows)]
use std::time::{SystemTime, UNIX_EPOCH};

use crate::error::{MsvcKitError, Result};

#[cfg(any(windows, test))]
use super::secure_fs::SecureRoot;

/// Per-extraction workspace under the user temp directory.
///
/// The directory is removed on drop (best effort): even a failed MSI leaves
/// only an empty or partial temp tree behind, never anything inside the
/// install root.
#[cfg(windows)]
struct Workspace(PathBuf);

#[cfg(windows)]
impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(windows)]
fn create_workspace() -> Result<Workspace> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    for _ in 0..16 {
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or_default();
        let mut seed = nanos
            ^ (u64::from(std::process::id()) << 32)
            ^ sequence.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        seed ^= seed >> 33;
        let path = std::env::temp_dir().join(format!("m{:08x}", seed as u32));
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(Workspace(path)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(MsvcKitError::Other(
        "could not create a short MSI extraction workspace under the temp directory".to_string(),
    ))
}

/// Extract one MSI payload into a short temp workspace, then import the tree
/// into `destination` (relative to `secure`'s root) through the secure layer.
///
/// Windows only: on other platforms `msiexec` is not used and `PATH_MAX` does
/// not impose the same 260-character ceiling.
#[cfg(windows)]
pub(crate) async fn extract_msi_into_secure(
    secure: &SecureRoot,
    destination: &Path,
    msi: &Path,
) -> Result<()> {
    let workspace = create_workspace()?;
    super::extractor::extract_msi_with_progress(
        msi,
        &workspace.0,
        super::extractor::inner_progress_enabled(),
    )
    .await?;
    import_extracted_tree(secure, destination, &workspace.0)
}

/// Import an extracted file tree into `destination` through the secure root.
///
/// The source tree lives outside the install root (a temp workspace) and is
/// walked with plain `std::fs`: it was created by us and contains no paths
/// long enough to matter. Every write into the install root is done through
/// [`SecureRoot`], which pins directory handles and refuses reparse points.
///
/// Existing destination files are truncated and replaced, matching the
/// previous behavior of extracting every payload of a package into the same
/// staging directory.
#[cfg(any(windows, test))]
pub(crate) fn import_extracted_tree(
    secure: &SecureRoot,
    destination: &Path,
    source: &Path,
) -> Result<()> {
    import_dir(secure, destination, source, Path::new(""))
}

#[cfg(any(windows, test))]
fn import_dir(secure: &SecureRoot, destination: &Path, source: &Path, prefix: &Path) -> Result<()> {
    let mut entries = std::fs::read_dir(source)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());

    for entry in entries {
        let relative = prefix.join(entry.file_name());
        let entry_path = entry.path();
        let metadata = std::fs::symlink_metadata(&entry_path)?;
        if is_reparse_point(&metadata) {
            return Err(MsvcKitError::Other(format!(
                "Refusing MSI extraction output that contains a reparse point: {:?}",
                entry_path
            )));
        }
        if metadata.is_dir() {
            secure.ensure_dir(&destination.join(&relative))?;
            import_dir(secure, destination, &entry_path, &relative)?;
        } else if metadata.is_file() {
            copy_file(secure, &destination.join(&relative), &entry_path)?;
        } else {
            return Err(MsvcKitError::Other(format!(
                "Refusing MSI extraction output that is not a file or directory: {:?}",
                entry_path
            )));
        }
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn copy_file(secure: &SecureRoot, destination: &Path, source: &Path) -> Result<()> {
    let mut input = std::fs::File::open(source)?;
    let mut output = secure.create_file_replacing(destination)?;
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = input.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        output.write_all(&buffer[..read])?;
    }
    // The staged file is hashed immediately after extraction (G-3); make the
    // bytes visible before the hash so a crash cannot record a partial file
    // as the committed digest.
    output.sync_all()?;
    Ok(())
}

#[cfg(windows)]
fn is_reparse_point(metadata: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt as _;

    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(metadata: &std::fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_file(path: &Path, bytes: &[u8]) {
        std::fs::create_dir_all(path.parent().expect("parent")).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn imports_nested_tree_into_the_secure_root() {
        let root = tempfile::tempdir().unwrap();
        let secure = SecureRoot::open(root.path()).unwrap();
        let source = tempfile::tempdir().unwrap();
        let nested = source
            .path()
            .join("Windows Kits/10/References/10.0.28000.0/Contract/1.0.0.0");
        write_file(&nested.join("Contract.winmd"), b"winmd-bytes");
        write_file(&nested.join("en/Contract.xml"), b"<xml/>");

        import_extracted_tree(
            &secure,
            Path::new(".msvc-kit/transactions/tx/packages/sdk"),
            source.path(),
        )
        .unwrap();

        let staged = Path::new(".msvc-kit/transactions/tx/packages/sdk");
        assert_eq!(
            secure
                .read_file(&staged.join(
                    "Windows Kits/10/References/10.0.28000.0/Contract/1.0.0.0/Contract.winmd"
                ))
                .unwrap()
                .unwrap(),
            b"winmd-bytes".to_vec()
        );
        assert_eq!(
            secure
                .read_file(&staged.join(
                    "Windows Kits/10/References/10.0.28000.0/Contract/1.0.0.0/en/Contract.xml"
                ))
                .unwrap()
                .unwrap(),
            b"<xml/>".to_vec()
        );
    }

    #[test]
    fn refuses_reparse_points_in_the_extracted_tree() {
        let root = tempfile::tempdir().unwrap();
        let secure = SecureRoot::open(root.path()).unwrap();
        let source = tempfile::tempdir().unwrap();
        let target = source.path().join("target");
        std::fs::create_dir_all(&target).unwrap();

        #[cfg(windows)]
        {
            let link = source.path().join("link");
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(&target)
                .status()
                .unwrap();
            if !status.success() {
                eprintln!("SKIP: could not create a junction on this host");
                return;
            }
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target, source.path().join("link")).unwrap();
        }

        let error = import_extracted_tree(
            &secure,
            Path::new(".msvc-kit/transactions/tx/packages/sdk"),
            source.path(),
        )
        .unwrap_err();
        assert!(
            format!("{error}").contains("reparse point"),
            "unexpected error: {error}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn workspace_is_short_and_removed_on_drop() {
        let workspace = create_workspace().unwrap();
        let name = workspace
            .0
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap()
            .to_string();
        assert!(
            name.len() <= 12,
            "workspace name must stay short for MAX_PATH: {name}"
        );
        let path = workspace.0.clone();
        assert!(path.is_dir());
        drop(workspace);
        assert!(!path.exists(), "workspace was not removed");
    }
}
