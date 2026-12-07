//! Handle-anchored filesystem operations for the installation root.
//!
//! Transaction validation used to be path-based: a path was checked with
//! `symlink_metadata` and then mutated with a second path-based call
//! (`std::fs::copy`, `std::fs::rename`, ...). An attacker who can modify
//! directory entries concurrently could replace an already-validated
//! directory with a symlink, junction, or another reparse point between the
//! check and the mutation, and the mutation would follow it outside the
//! install root.
//!
//! This module removes that window by binding every mutation to an **open
//! directory handle**:
//!
//! 1. [`SecureRoot::open`] opens the install root once and refuses a root that
//!    is itself a reparse point.
//! 2. Every operation resolves a *root-relative* path by opening one path
//!    component at a time, each time relative to the directory handle opened
//!    for its parent (`openat` on Unix, `NtCreateFile` with `RootDirectory` on
//!    Windows), with no-follow semantics. A component that is a symlink,
//!    junction, or mount point is refused when it is opened.
//! 3. The leaf mutation (create, rename, unlink, ...) is performed relative to
//!    the **already-opened parent directory handle**, never by re-resolving the
//!    path. A directory entry swapped after the parent handle was opened cannot
//!    redirect the mutation: the handle pins the directory object, not the
//!    name.
//!
//! # Security contract
//!
//! In scope (guaranteed by this module):
//!
//! - No transaction write may escape the install root through a symlink,
//!   junction, or other reparse point, including os-level replacements that
//!   happen concurrently with the operation.
//! - Intermediate directory components are protected, not only the final
//!   component.
//! - No backup operation moves a file from outside the install root.
//! - No rollback or recovery operation mutates files outside the install root.
//! - Validation and mutation are tied to the same directory/file handles.
//! - Unsupported platforms fail closed: there is no fallback to path-based
//!   [`std::fs`] mutations.
//!
//! Explicitly out of scope:
//!
//! - An attacker who can modify file **contents** inside the root (they can
//!   already write there; content drift is detected by hashes and reported,
//!   not prevented).
//! - Privileged attackers (Administrator/root, `CAP_SYS_ADMIN`, mount
//!   privileges, kernel/filesystem compromise).
//! - The ancestors of the configured install root itself: the root path is the
//!   trust anchor chosen by the caller.
//! - External processes the installer delegates to (the Windows Installer
//!   `msiexec` administrative extraction writes by path and cannot be
//!   handle-anchored; see `docs/SECURE-FILESYSTEM-AUDIT.md`).
//!
//! # Platform implementations
//!
//! - Unix: `openat`/`mkdirat`/`renameat`/`unlinkat`/`statat` relative to
//!   directory file descriptors, `O_NOFOLLOW` on every component. Implemented
//!   with the `rustix` crate, which is already part of the dependency graph.
//! - Windows: `NtCreateFile` with `OBJECT_ATTRIBUTES::RootDirectory` (the only
//!   handle-relative create/open primitive on Windows), `FILE_OPEN_REPARSE_POINT`
//!   on every component, reparse tags checked through the opened handle with
//!   `GetFileInformationByHandleEx(FileAttributeTagInfo)`, and
//!   `NtSetInformationFile(FileRenameInformation)` for handle-relative renames.
//!
//! The module is crate-private on purpose: it is a security boundary for the
//! transaction code, not a public API.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use crate::error::{MsvcKitError, Result};

/// Identity of one filesystem object (device + inode on Unix, volume serial +
/// file id on Windows). Used to prove that a path still resolves to the object
/// a transaction mutated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ObjectId {
    /// Device / volume serial number.
    pub volume: u64,
    /// Inode or NTFS file id (two 64-bit halves; the high half is zero on Unix).
    pub id: [u64; 2],
}

/// What a path currently is, without following reparse points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntryKind {
    File,
    Dir,
    /// A symlink, junction, mount point, or any other reparse point.
    Reparse,
}

/// A file opened through the secure layer.
pub(crate) struct SecureFile {
    file: std::fs::File,
    /// Identity of the opened object, captured at open time.
    pub(crate) id: ObjectId,
}

impl std::fmt::Debug for SecureFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecureFile").field("id", &self.id).finish()
    }
}

impl SecureFile {
    pub(crate) fn write_all(&mut self, bytes: &[u8]) -> Result<()> {
        use std::io::Write as _;
        self.file.write_all(bytes)?;
        Ok(())
    }

    pub(crate) fn sync_all(&self) -> Result<()> {
        self.file.sync_all()?;
        Ok(())
    }

    /// Read the whole file from the start.
    pub(crate) fn read_all(&mut self) -> Result<Vec<u8>> {
        use std::io::{Read as _, Seek as _, SeekFrom};
        self.file.seek(SeekFrom::Start(0))?;
        let mut out = Vec::new();
        self.file.read_to_end(&mut out)?;
        Ok(out)
    }

    /// SHA-256 of the file contents, read from this handle.
    pub(crate) fn hash(&mut self) -> Result<String> {
        use sha2::{Digest as _, Sha256};
        use std::io::{Read as _, Seek as _, SeekFrom};
        self.file.seek(SeekFrom::Start(0))?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; 256 * 1024];
        loop {
            let read = self.file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        Ok(hex::encode(hasher.finalize()))
    }

    pub(crate) fn len(&mut self) -> Result<u64> {
        Ok(self.file.metadata()?.len())
    }
}

/// A handle-anchored view of the installation root.
pub(crate) struct SecureRoot {
    dir: imp::DirHandle,
    path: PathBuf,
}

impl std::fmt::Debug for SecureRoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecureRoot")
            .field("path", &self.path)
            .finish()
    }
}

impl SecureRoot {
    /// Open `root` as the trust anchor. Refuses a root that is a reparse point.
    pub(crate) fn open(root: &Path) -> Result<Self> {
        let path = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
        // Early, path-based diagnostic on the trust anchor itself; the
        // authoritative check is the handle opened below, which refuses a
        // root that is (or became) a reparse point.
        super::path_safety::check_no_reparse_within(&path, &path)?;
        let dir = imp::open_root(&path)?;
        Ok(Self { dir, path })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Open an existing subdirectory as its own anchor.
    pub(crate) fn subdir(&self, relative: &Path) -> Result<Self> {
        let parent = self
            .walk_parent(relative, false)?
            .ok_or_else(|| missing(relative))?;
        let child = imp::open_dir_required(parent.handle(self), &parent.leaf, relative)?;
        Ok(Self {
            dir: child,
            path: self.path.join(relative),
        })
    }

    /// Create every missing component of `relative` as a real directory.
    pub(crate) fn ensure_dir(&self, relative: &Path) -> Result<()> {
        let parent = self
            .walk_parent(relative, true)?
            .ok_or_else(|| missing(relative))?;
        imp::create_or_open_dir(parent.handle(self), &parent.leaf, relative)?;
        Ok(())
    }

    /// Create one new directory; fails if the entry already exists.
    pub(crate) fn create_dir(&self, relative: &Path) -> Result<()> {
        let parent = self
            .walk_parent(relative, true)?
            .ok_or_else(|| missing(relative))?;
        imp::create_dir(parent.handle(self), &parent.leaf, relative)
    }

    /// Classify a path without following reparse points. A reparse point is an
    /// error (callers never accept one as a file or directory).
    pub(crate) fn classify(&self, relative: &Path) -> Result<Option<EntryKind>> {
        let Some(parent) = self.walk_parent(relative, false)? else {
            return Ok(None);
        };
        match imp::classify(parent.handle(self), &parent.leaf, relative)? {
            Some(EntryKind::Reparse) => Err(reparse(relative)),
            other => Ok(other),
        }
    }

    /// List a directory's entries (names and kinds, never following links).
    pub(crate) fn list_dir(&self, relative: &Path) -> Result<Vec<(OsString, EntryKind)>> {
        if relative.as_os_str().is_empty() {
            return imp::list_children(&self.dir, relative);
        }
        let dir = self.subdir(relative)?;
        imp::list_children(&dir.dir, relative)
    }

    /// Open an existing regular file for reading.
    pub(crate) fn open_read(&self, relative: &Path) -> Result<Option<SecureFile>> {
        let Some(parent) = self.walk_parent(relative, false)? else {
            return Ok(None);
        };
        imp::open_file_read(parent.handle(self), &parent.leaf, relative)
    }

    /// Read a whole file, or `None` when it does not exist.
    pub(crate) fn read_file(&self, relative: &Path) -> Result<Option<Vec<u8>>> {
        match self.open_read(relative)? {
            Some(mut file) => Ok(Some(file.read_all()?)),
            None => Ok(None),
        }
    }

    /// SHA-256 of a file, or `None` when it does not exist. A reparse point or
    /// a non-regular file is an error.
    pub(crate) fn hash_file(&self, relative: &Path) -> Result<Option<String>> {
        match self.open_read(relative)? {
            Some(mut file) => Ok(Some(file.hash()?)),
            None => Ok(None),
        }
    }

    /// Create or truncate a regular file and return its handle. A reparse
    /// point at the final component is refused, never followed or truncated
    /// through. Extraction needs this replace semantics because several
    /// packages can contribute the same archive path (for example
    /// `_rels/.rels`) to one staging root.
    pub(crate) fn create_file_replacing(&self, relative: &Path) -> Result<SecureFile> {
        let parent = self
            .walk_parent(relative, true)?
            .ok_or_else(|| missing(relative))?;
        imp::create_file_replace(parent.handle(self), &parent.leaf, relative)
    }

    /// Copy `from` (root-relative, must be a regular file) to a newly created
    /// `to`. Returns the hash read back through the destination handle and the
    /// destination object identity.
    ///
    /// `hook` runs after the destination parent directory handle is pinned and
    /// before the destination file is created. It only exists so tests can
    /// deterministically substitute a directory entry *after* validation; the
    /// mutation itself is unaffected by the substitution because it uses the
    /// pinned handle.
    pub(crate) fn copy_file_hooked(
        &self,
        from: &Path,
        to: &Path,
        hook: Option<&dyn Fn() -> Result<()>>,
    ) -> Result<(String, ObjectId)> {
        let mut source = self.open_read(from)?.ok_or_else(|| missing(from))?;
        let source_mode = imp::file_mode(&source);
        let destination = self.walk_parent(to, true)?.ok_or_else(|| missing(to))?;
        if let Some(hook) = hook {
            hook()?;
        }
        let mut target = imp::create_file(destination.handle(self), &destination.leaf, to)?;
        imp::copy_contents(&mut source, &mut target)?;
        imp::copy_mode(source_mode, &target)?;
        target.sync_all()?;
        let hash = target.hash()?;
        Ok((hash, target.id))
    }

    /// Rename `from` to `to`, both root-relative, refusing a source that is not
    /// a regular file and (when `expected` is given) refusing a source whose
    /// bytes changed.
    ///
    /// The source parent and destination parent directory handles are pinned
    /// before `hook` runs; the rename is performed relative to those handles.
    pub(crate) fn rename_verified_hooked(
        &self,
        from: &Path,
        to: &Path,
        expected: Option<&str>,
        hook: Option<&dyn Fn() -> Result<()>>,
    ) -> Result<ObjectId> {
        let source = self
            .walk_parent(from, false)?
            .ok_or_else(|| missing(from))?;
        let source_id = {
            let mut opened = imp::open_file_read(source.handle(self), &source.leaf, from)?
                .ok_or_else(|| missing(from))?;
            if let Some(expected) = expected {
                let actual = opened.hash()?;
                if !actual.eq_ignore_ascii_case(expected) {
                    return Err(MsvcKitError::Other(format!(
                        "Refusing to move {:?}: its bytes changed (expected {expected}, found {actual})",
                        from
                    )));
                }
            }
            opened.id
        };
        let destination = self.walk_parent(to, true)?.ok_or_else(|| missing(to))?;
        if let Some(hook) = hook {
            hook()?;
        }
        imp::rename_child(
            source.handle(self),
            &source.leaf,
            destination.handle(self),
            &destination.leaf,
            false,
            from,
        )?;
        // Prove the entry that was moved is the object this operation opened;
        // a name swapped under us fails closed instead of being recorded as a
        // successful backup.
        let moved = imp::child_object_id(destination.handle(self), &destination.leaf, to)?;
        if moved != Some(source_id) {
            return Err(MsvcKitError::Other(format!(
                "Refusing to continue: {:?} was substituted while the transaction was moving it",
                to
            )));
        }
        Ok(source_id)
    }

    pub(crate) fn rename_verified(&self, from: &Path, to: &Path) -> Result<ObjectId> {
        self.rename_verified_hooked(from, to, None, None)
    }

    /// Delete one entry (file or reparse point). Missing is not an error.
    pub(crate) fn remove_file(&self, relative: &Path) -> Result<()> {
        let Some(parent) = self.walk_parent(relative, false)? else {
            return Ok(());
        };
        imp::remove_entry(parent.handle(self), &parent.leaf, relative)
    }

    /// Remove one directory that must already be empty.
    pub(crate) fn remove_empty_dir(&self, relative: &Path) -> Result<()> {
        let Some(parent) = self.walk_parent(relative, false)? else {
            return Ok(());
        };
        imp::remove_dir(parent.handle(self), &parent.leaf, relative)
    }

    /// Recursively remove a directory tree. Every level is opened through a
    /// handle; reparse points inside the tree are unlinked, never followed.
    pub(crate) fn remove_dir_all(&self, relative: &Path) -> Result<()> {
        let Some(parent) = self.walk_parent(relative, false)? else {
            return Ok(());
        };
        imp::remove_tree(parent.handle(self), &parent.leaf, relative)
    }

    /// Atomically replace `relative` with `bytes`: write a temporary file in
    /// the same pinned parent directory, flush it, then rename it over the
    /// target.
    pub(crate) fn write_file_atomic(&self, relative: &Path, bytes: &[u8]) -> Result<()> {
        let parent = self
            .walk_parent(relative, true)?
            .ok_or_else(|| missing(relative))?;
        let temp = temp_name(relative);
        let mut file = imp::create_file(parent.handle(self), &temp, relative)?;
        if let Err(error) = file.write_all(bytes).and_then(|_| file.sync_all()) {
            let _ = imp::remove_entry(parent.handle(self), &temp, relative);
            return Err(error);
        }
        drop(file);
        if let Err(error) = imp::rename_child(
            parent.handle(self),
            &temp,
            parent.handle(self),
            &parent.leaf,
            true,
            relative,
        ) {
            let _ = imp::remove_entry(parent.handle(self), &temp, relative);
            return Err(error);
        }
        Ok(())
    }

    /// Append `bytes` to a file, creating it when missing. A reparse point at
    /// the file name is refused.
    pub(crate) fn append_file(&self, relative: &Path, bytes: &[u8]) -> Result<()> {
        let parent = self
            .walk_parent(relative, true)?
            .ok_or_else(|| missing(relative))?;
        let mut file = imp::open_file_append(parent.handle(self), &parent.leaf, relative)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    }

    /// Open (creating if needed) the installation lock file.
    pub(crate) fn open_lock_file(&self, relative: &Path) -> Result<std::fs::File> {
        let parent = self
            .walk_parent(relative, true)?
            .ok_or_else(|| missing(relative))?;
        imp::open_lock_file(parent.handle(self), &parent.leaf, relative)
    }

    /// Collect every regular file below `relative` with its size and hash.
    /// Reparse points and non-regular entries are refused.
    pub(crate) fn collect_files(&self, relative: &Path) -> Result<Vec<(PathBuf, u64, String)>> {
        let dir = self.subdir(relative)?;
        let mut out = Vec::new();
        collect_recursive(&dir, Path::new(""), &mut out)?;
        Ok(out)
    }

    /// Verify that `relative` still resolves, through a fresh no-follow walk,
    /// to the object identified by `expected`.
    pub(crate) fn verify_visible(&self, relative: &Path, expected: ObjectId) -> Result<()> {
        let Some(parent) = self.walk_parent(relative, false)? else {
            return Err(MsvcKitError::Other(format!(
                "Refusing to record a committed state: {:?} does not exist after the write",
                relative
            )));
        };
        let actual = imp::child_object_id(parent.handle(self), &parent.leaf, relative)?;
        match actual {
            Some(actual) if actual == expected => Ok(()),
            Some(_) => Err(MsvcKitError::Other(format!(
                "Refusing to record a committed state: {:?} no longer resolves to the object this transaction wrote",
                relative
            ))),
            None => Err(MsvcKitError::Other(format!(
                "Refusing to record a committed state: {:?} vanished after the write",
                relative
            ))),
        }
    }

    /// Walk all components but the last, opening each as a real directory
    /// (creating missing ones when `create` is set). Returns `Ok(None)` when a
    /// component is missing and `create` is not set.
    fn walk_parent(&self, relative: &Path, create: bool) -> Result<Option<ParentAndLeaf>> {
        let components = normal_components(relative)?;
        let Some((leaf, directories)) = components.split_last() else {
            return Err(MsvcKitError::Other(format!(
                "Refusing empty relative path {:?}",
                relative
            )));
        };
        let mut current: Option<imp::DirHandle> = None;
        for name in directories {
            let parent = current.as_ref().unwrap_or(&self.dir);
            match imp::open_dir(parent, name, relative)? {
                Some(next) => current = Some(next),
                None if create => current = Some(imp::create_or_open_dir(parent, name, relative)?),
                None => return Ok(None),
            }
        }
        Ok(Some(ParentAndLeaf {
            parent: current,
            leaf: leaf.clone(),
        }))
    }
}

/// Parent directory handle for a walked path (`None` = the install root) plus
/// the leaf name to operate on.
struct ParentAndLeaf {
    parent: Option<imp::DirHandle>,
    leaf: OsString,
}

impl ParentAndLeaf {
    fn handle<'a>(&'a self, root: &'a SecureRoot) -> &'a imp::DirHandle {
        self.parent.as_ref().unwrap_or(&root.dir)
    }
}

fn collect_recursive(
    dir: &SecureRoot,
    prefix: &Path,
    out: &mut Vec<(PathBuf, u64, String)>,
) -> Result<()> {
    for (name, kind) in dir.list_dir(prefix)? {
        let relative = prefix.join(&name);
        match kind {
            EntryKind::Dir => collect_recursive(dir, &relative, out)?,
            EntryKind::File => {
                let mut file = dir
                    .open_read(&relative)?
                    .ok_or_else(|| missing(&relative))?;
                let size = file.len()?;
                let hash = file.hash()?;
                out.push((relative, size, hash));
            }
            EntryKind::Reparse => return Err(reparse(&relative)),
        }
    }
    Ok(())
}

fn normal_components(relative: &Path) -> Result<Vec<OsString>> {
    let mut out = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(name) => out.push(name.to_os_string()),
            _ => {
                return Err(MsvcKitError::Other(format!(
                    "Refusing non-normal path component in {:?}",
                    relative
                )))
            }
        }
    }
    Ok(out)
}

static TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn temp_name(relative: &Path) -> OsString {
    let sequence = TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    // The temporary name deliberately does not embed the target leaf name:
    // a maximum-length leaf plus a suffix could exceed NAME_MAX. It only
    // needs to be unique inside the pinned parent directory.
    let _ = relative;
    OsString::from(format!(
        ".msvc-kit-tmp-{}-{nonce:016x}-{sequence}",
        std::process::id()
    ))
}

pub(crate) fn missing(path: &Path) -> MsvcKitError {
    MsvcKitError::Other(format!("Refusing to operate on missing path {:?}", path))
}

pub(crate) fn reparse(path: &Path) -> MsvcKitError {
    MsvcKitError::Other(format!("Refusing to traverse reparse point at {:?}", path))
}

#[cfg(unix)]
#[path = "unix.rs"]
mod imp;

#[cfg(windows)]
#[path = "windows.rs"]
mod imp;

#[cfg(all(not(unix), not(windows)))]
#[path = "unsupported.rs"]
mod imp;

#[cfg(test)]
mod tests {
    use super::*;

    /// Create a directory reparse point. Windows uses a junction (`mklink /J`,
    /// no elevation required); Unix uses a symlink.
    fn make_dir_link(link: &Path, target: &Path) -> bool {
        #[cfg(windows)]
        {
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = (link, target);
            false
        }
    }

    /// The core race-resistance proof: the destination parent handle is pinned
    /// before the hook runs; replacing a component of the path with a junction
    /// afterwards cannot redirect the write. The file must land in the real
    /// (renamed) directory, never in the junction target.
    #[test]
    fn copy_is_anchored_when_a_parent_component_is_swapped_after_pin() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path().join("root");
        std::fs::create_dir_all(root.join("a").join("b")).unwrap();
        let secure = SecureRoot::open(&root).unwrap();
        secure.ensure_dir(Path::new("staging")).unwrap();
        secure
            .write_file_atomic(Path::new("staging/source.txt"), b"payload")
            .unwrap();

        let outside = guard.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("sentinel.txt"), b"keep").unwrap();

        let root_for_hook = root.clone();
        let outside_for_hook = outside.clone();
        let result = secure.copy_file_hooked(
            Path::new("staging/source.txt"),
            Path::new("a/b/target.txt"),
            Some(&|| {
                let moved = root_for_hook.join("a-real");
                if std::fs::rename(root_for_hook.join("a"), &moved).is_err() {
                    return Ok(());
                }
                let _ = make_dir_link(&root_for_hook.join("a"), &outside_for_hook);
                Ok(())
            }),
        );

        let swapped = root.join("a").is_symlink();
        if !swapped {
            eprintln!("SKIP: cannot swap the directory for a reparse point");
            return;
        }
        let (hash, _id) = result.expect("the copy must succeed through the pinned handle");
        assert_eq!(
            hash, "239f59ed55e737c77147cf55ad0c1b030b6d7ee748a7426952f9b852d5a935e5",
            "unexpected payload hash"
        );
        assert_eq!(
            std::fs::read(root.join("a-real").join("b").join("target.txt")).unwrap(),
            b"payload",
            "the write must land in the real directory pinned before the swap"
        );
        assert!(
            !outside.join("target.txt").exists(),
            "the write must never follow the swapped junction"
        );
        assert_eq!(
            std::fs::read(outside.join("sentinel.txt")).unwrap(),
            b"keep"
        );
    }

    /// A reparse point at the final component is refused, not followed.
    #[test]
    fn classify_and_open_refuse_a_final_reparse_point() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let outside = guard.path().join("outside.txt");
        std::fs::write(&outside, b"outside").unwrap();
        let link = root.join("link.txt");
        #[cfg(windows)]
        let created = std::os::windows::fs::symlink_file(&outside, &link).is_ok();
        #[cfg(unix)]
        let created = std::os::unix::fs::symlink(&outside, &link).is_ok();
        #[cfg(not(any(windows, unix)))]
        let created = false;
        if !created {
            eprintln!("SKIP: cannot create a file symlink");
            return;
        }

        let secure = SecureRoot::open(&root).unwrap();
        let error = secure.classify(Path::new("link.txt")).unwrap_err();
        assert!(error.to_string().contains("reparse point"), "{error}");
        let error = secure.open_read(Path::new("link.txt")).unwrap_err();
        assert!(error.to_string().contains("reparse point"), "{error}");
        assert_eq!(std::fs::read(&outside).unwrap(), b"outside");
    }

    /// Removing a directory tree must unlink a reparse-point child, never
    /// recurse through it.
    #[test]
    fn remove_dir_all_does_not_follow_reparse_children() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path().join("root");
        std::fs::create_dir_all(root.join("tree").join("child")).unwrap();
        std::fs::write(root.join("tree").join("child").join("f.txt"), b"x").unwrap();
        let outside = guard.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("sentinel.txt"), b"keep").unwrap();
        if !make_dir_link(&root.join("tree").join("link"), &outside) {
            eprintln!("SKIP: cannot create a directory reparse point");
            return;
        }

        let secure = SecureRoot::open(&root).unwrap();
        secure.remove_dir_all(Path::new("tree")).unwrap();
        assert!(!root.join("tree").exists(), "the tree must be removed");
        assert_eq!(
            std::fs::read(outside.join("sentinel.txt")).unwrap(),
            b"keep",
            "the reparse target must not be touched"
        );
    }
}
