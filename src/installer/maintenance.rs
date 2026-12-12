//! Post-install maintenance: verify, clean (uninstall) and repair.
//!
//! These operations are the portable equivalent of the Windows Installer
//! File table: the installed manifest records every file a selection left on
//! disk with its digest, so verification can report drift, uninstall removes
//! only recorded files whose bytes still match, and repair re-extracts the
//! recorded payloads (the journaled transaction skips files that are already
//! correct).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::error::{MsvcKitError, Result};
use crate::installer::contracts::InstalledManifest;
use crate::installer::lock_v2::{self, InstalledDiff};
use crate::installer::secure_fs::{EntryKind, SecureRoot, VerifiedRemoval};
use crate::installer::transaction;

/// Which installed selections a clean/uninstall applies to.
#[derive(Debug, Clone)]
pub enum CleanSelection {
    /// Every manifest recorded under the root.
    All,
    /// One component (`msvc` / `sdk`), optionally restricted to a version.
    Component {
        component: String,
        version: Option<String>,
    },
}

/// Result of a manifest-driven clean.
#[derive(Debug, Clone, Default)]
pub struct CleanReport {
    /// Files removed because the recorded digest still matched.
    pub removed: usize,
    /// Files kept because their bytes changed since install (never deleted).
    pub kept_modified: Vec<String>,
    /// Files that were already absent.
    pub already_missing: usize,
    /// Manifests retired because their selection was cleaned.
    pub manifests_removed: Vec<String>,
    /// Non-fatal errors, reported instead of swallowed.
    pub errors: Vec<String>,
}

/// Result of a repair run.
#[derive(Debug, Clone, Default)]
pub struct RepairReport {
    pub install_id: String,
    pub diffs: Vec<InstalledDiff>,
    /// Files rewritten/skipped by the repair commit (created + replaced),
    /// when a repair was needed.
    pub repaired_files: Option<usize>,
}

/// Verify an installed selection against its manifest. Read-only: reports
/// missing/modified files and extra files inside the selection's directories.
pub async fn verify_installation(
    root: &Path,
    install_id: Option<&str>,
) -> Result<Vec<InstalledDiff>> {
    let manifest = lock_v2::load_installed_manifest(root, install_id)?;
    lock_v2::verify_installed_tree(root, &manifest).await
}

/// Manifest-driven uninstall: delete only files this selection recorded, and
/// only while their bytes still match the manifest. Modified or unrecorded
/// files are kept and reported. Never removes a whole shared directory.
///
/// Every filesystem access is anchored to an open handle for the installation
/// root: manifests are enumerated and read without following reparse points,
/// each recorded file is hashed through an open handle, and the deletion is
/// identity-checked ([`SecureRoot::remove_verified_hooked`]) so the object
/// that is deleted is the object whose bytes were verified. Empty-directory
/// cleanup is parent-handle-relative and never recursive.
pub async fn clean_installation(root: &Path, selection: &CleanSelection) -> Result<CleanReport> {
    let mut report = CleanReport::default();
    // A root that does not exist has nothing to clean.
    match std::fs::symlink_metadata(root) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(report),
        Err(error) => return Err(error.into()),
    }
    let secure = SecureRoot::open(root)?;
    // Serialize with installers on the same root; the lock file is opened
    // through the anchored root, not re-resolved by path.
    let _lock = crate::toolchain_lock::lock_installation_secure(root, &secure)?;

    let manifests_relative = Path::new(".msvc-kit").join(transaction::INSTALLED_MANIFESTS_DIR);
    let mut manifests: Vec<(PathBuf, InstalledManifest)> = Vec::new();
    match secure.classify_kind(&manifests_relative)? {
        None => return Ok(report),
        Some(EntryKind::Dir) => {
            for (name, kind) in secure.list_dir(&manifests_relative)? {
                let relative = manifests_relative.join(&name);
                if relative
                    .extension()
                    .and_then(|extension| extension.to_str())
                    != Some("json")
                {
                    continue;
                }
                let display = root.join(&relative).display().to_string();
                // A manifest that is a reparse point or not a regular file is
                // reported, never followed.
                if kind != EntryKind::File {
                    report
                        .errors
                        .push(format!("unreadable installed manifest: {display}"));
                    continue;
                }
                match secure.read_file(&relative) {
                    Ok(Some(bytes)) => match serde_json::from_slice::<InstalledManifest>(&bytes) {
                        Ok(manifest) => manifests.push((relative, manifest)),
                        Err(_) => report
                            .errors
                            .push(format!("unreadable installed manifest: {display}")),
                    },
                    Ok(None) => report
                        .errors
                        .push(format!("unreadable installed manifest: {display}")),
                    Err(error) => report.errors.push(format!(
                        "unreadable installed manifest: {display} ({error})"
                    )),
                }
            }
        }
        Some(_) => {
            return Err(MsvcKitError::Other(format!(
                "Installed manifests path is not a directory: {:?}",
                manifests_relative
            )))
        }
    }

    let mut empty_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    for (manifest_relative, manifest) in manifests {
        if !selection_included(&manifest, selection) {
            continue;
        }
        for file in &manifest.files {
            let relative = match safe_relative(&file.path) {
                Some(relative) => relative,
                None => {
                    report
                        .errors
                        .push(format!("refusing unsafe manifest path {:?}", file.path));
                    continue;
                }
            };
            match secure.classify_kind(&relative)? {
                None => {
                    report.already_missing += 1;
                    continue;
                }
                // A directory or reparse point is not ours to delete; keep it.
                Some(EntryKind::Reparse) | Some(EntryKind::Dir) => {
                    report.kept_modified.push(file.path.clone());
                    continue;
                }
                Some(EntryKind::File) => {}
            }
            match remove_recorded_file(&secure, &relative, &file.sha256, None) {
                Ok(VerifiedRemoval::Removed) => {
                    report.removed += 1;
                    if let Some(parent) = relative.parent() {
                        if !parent.as_os_str().is_empty() {
                            empty_dirs.insert(parent.to_path_buf());
                        }
                    }
                }
                Ok(VerifiedRemoval::Missing) => report.already_missing += 1,
                Ok(VerifiedRemoval::Modified) | Ok(VerifiedRemoval::NotRegular) => {
                    report.kept_modified.push(file.path.clone());
                }
                Ok(VerifiedRemoval::Substituted) => {
                    // An active substitution is not a normal "modified file":
                    // stop instead of continuing to delete under a tree whose
                    // entries are being swapped.
                    return Err(MsvcKitError::Other(format!(
                        "Refusing to continue uninstall: {:?} was substituted while it was \
                         being removed; the replacement was not deleted",
                        relative
                    )));
                }
                Err(error) => report
                    .errors
                    .push(format!("failed to remove {}: {error}", file.path)),
            }
        }
        // Retire this manifest and drop the selection's ownership entries.
        if let Some(_) = secure.classify_kind(&manifest_relative)? {
            match secure.remove_file(&manifest_relative) {
                Ok(()) => report.manifests_removed.push(
                    manifest_relative
                        .file_stem()
                        .and_then(|stem| stem.to_str())
                        .unwrap_or_default()
                        .to_string(),
                ),
                Err(error) => report
                    .errors
                    .push(format!("failed to remove manifest: {error}")),
            }
        }
        transaction::drop_owner_entries(root, &manifest.install_id)?;
    }

    // Remove now-empty directories, deepest first, one handle-anchored level
    // at a time; stop at the first non-empty or non-directory entry. The root
    // itself is never a candidate (relative paths always have a parent).
    let mut dirs: Vec<PathBuf> = empty_dirs.into_iter().collect();
    dirs.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
    for dir in dirs {
        let mut current = dir;
        while !current.as_os_str().is_empty() {
            let is_directory = matches!(secure.classify_kind(&current), Ok(Some(EntryKind::Dir)));
            if !is_directory || secure.remove_empty_dir(&current).is_err() {
                break;
            }
            match current.parent() {
                Some(parent) => current = parent.to_path_buf(),
                None => break,
            }
        }
    }
    Ok(report)
}

/// Hash one manifest-recorded file through an opened handle and delete only
/// that object. The digest read from the handle and the identity captured at
/// open time are handed to [`SecureRoot::remove_verified_hooked`], so a file
/// replaced between hashing and deletion is never deleted.
///
/// `hook` is a test-only injection point at the deletion boundary.
fn remove_recorded_file(
    secure: &SecureRoot,
    relative: &Path,
    expected_sha256: &str,
    hook: Option<&dyn Fn() -> Result<()>>,
) -> Result<VerifiedRemoval> {
    let Some(mut opened) = secure.open_read(relative)? else {
        return Ok(VerifiedRemoval::Missing);
    };
    let identity = opened.id;
    let actual = opened.hash()?;
    drop(opened);
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        return Ok(VerifiedRemoval::Modified);
    }
    secure.remove_verified_hooked(relative, identity, &actual, hook)
}

/// Repair a selection from its recorded payloads: verify, then re-run the
/// journaled install with the payloads found in the local download cache. The
/// transaction skips files whose bytes are already correct, so only missing or
/// damaged files are rewritten.
pub async fn repair_installation(root: &Path, install_id: Option<&str>) -> Result<RepairReport> {
    let manifest = lock_v2::load_installed_manifest(root, install_id)?;
    let report = RepairReport {
        install_id: manifest.install_id.clone(),
        diffs: lock_v2::verify_installed_tree(root, &manifest).await?,
        repaired_files: None,
    };
    if report.diffs.is_empty() {
        return Ok(report);
    }
    let selection = manifest.selection.as_ref().ok_or_else(|| {
        MsvcKitError::Other(
            "installed manifest has no selection metadata; repair needs a manifest written by a recent install"
                .to_string(),
        )
    })?;
    if manifest.payloads.is_empty() {
        return Err(MsvcKitError::Other(
            "installed manifest records no source payloads; repair cannot locate them".to_string(),
        ));
    }

    let mut payload_paths = Vec::new();
    let mut digests = std::collections::HashMap::new();
    for payload in &manifest.payloads {
        let found = find_cached_payload(root, &payload.file_name, &payload.sha256).await?;
        match found {
            Some(path) => {
                digests.insert(path.clone(), payload.sha256.clone());
                payload_paths.push(path);
            }
            None => {
                return Err(MsvcKitError::Other(format!(
                    "cannot repair: source payload {:?} ({}) is not in the download cache; run plan/apply to re-download",
                    payload.file_name, payload.sha256
                )))
            }
        }
    }

    let component = selection.component.clone();
    let arch: crate::version::Architecture =
        selection.target_arch.parse().map_err(MsvcKitError::Other)?;
    let version = selection.version.clone();

    let mut tx = transaction::Transaction::begin(root, "repair", transaction::FaultHook::none())?;
    tx.authorize_repair(manifest.files.iter().map(|file| file.path.clone()));
    let mut staged = tx
        .stage_package(&component, &payload_paths, &digests, |payload| {
            if component == "sdk" {
                matches!(
                    crate::installer::classify_sdk_payload_for_extraction(payload),
                    crate::installer::SdkExtractionAction::Extract
                )
            } else {
                true
            }
        })
        .await?;
    tx.set_selection(
        &component,
        &version,
        arch.msvc_host_dir(),
        &arch.to_string(),
    );
    let context = crate::installer::pruning::PruningContext {
        msvc_version: if component == "msvc" {
            Some(version.clone())
        } else {
            None
        },
        sdk_version: if component == "sdk" {
            Some(version.clone())
        } else {
            None
        },
        host: Some(arch.msvc_host_dir().to_string()),
        target: Some(arch.to_string()),
        selected_arches: [arch.to_string()].iter().cloned().collect(),
    };
    let _ = tx
        .prune_staged(
            &mut staged,
            crate::installer::pruning::PruningProfile::Full,
            &context,
        )
        .await?;
    let merged = tx.merge(std::slice::from_ref(&staged))?;
    let repaired = match tx.commit(&merged).await {
        Ok(outcome) => outcome.created + outcome.replaced,
        Err(error) => {
            if transaction::journal_has_committed(tx.journal_path()) {
                tracing::warn!("Repair committed; post-commit step failed: {}", error);
            } else if let Err(rollback) = tx.rollback(&error.to_string()).await {
                tracing::error!("Repair rollback failed: {}", rollback);
            }
            return Err(error);
        }
    };
    Ok(RepairReport {
        repaired_files: Some(repaired),
        ..report
    })
}

fn selection_included(manifest: &InstalledManifest, selection: &CleanSelection) -> bool {
    match (selection, &manifest.selection) {
        (CleanSelection::All, _) => true,
        (CleanSelection::Component { component, version }, Some(current)) => {
            &current.component == component
                && version
                    .as_ref()
                    .is_none_or(|wanted| &current.version == wanted)
        }
        // Legacy manifests without selection metadata are not targeted by a
        // component clean; `--all` still covers them.
        (CleanSelection::Component { .. }, None) => false,
    }
}

fn safe_relative(path: &str) -> Option<PathBuf> {
    let normalized = path.replace('/', std::path::MAIN_SEPARATOR_STR);
    let relative = PathBuf::from(&normalized);
    if relative.is_absolute()
        || relative
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
    {
        return None;
    }
    Some(relative)
}

/// Find a payload by file name under the root's download cache, accepting it
/// only when its bytes hash to the recorded digest.
async fn find_cached_payload(
    root: &Path,
    file_name: &str,
    sha256: &str,
) -> Result<Option<PathBuf>> {
    let downloads = root.join("downloads");
    let mut stack = vec![downloads];
    let mut matches = Vec::new();
    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if path.file_name().and_then(|n| n.to_str()) == Some(file_name) {
                matches.push(path);
            }
        }
    }
    for candidate in matches {
        let actual = crate::downloader::hash::compute_file_hash(&candidate).await?;
        if actual.eq_ignore_ascii_case(sha256) {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::installer::secure_fs::ObjectId;
    use sha2::{Digest as _, Sha256};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn sha(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        hex::encode(hasher.finalize())
    }

    fn file_link(link: &std::path::Path, target: &std::path::Path) -> bool {
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(target, link).is_ok()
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

    fn dir_link(link: &std::path::Path, target: &std::path::Path) -> bool {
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

    fn open_identity(root: &std::path::Path, relative: &str) -> (ObjectId, String) {
        let secure = SecureRoot::open(root).unwrap();
        let mut opened = secure
            .open_read(std::path::Path::new(relative))
            .unwrap()
            .unwrap();
        let id = opened.id;
        let hash = opened.hash().unwrap();
        (id, hash)
    }

    #[test]
    fn normal_removal_deletes_exactly_the_verified_object() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path();
        std::fs::write(root.join("file.txt"), b"payload").unwrap();
        let (id, hash) = open_identity(root, "file.txt");
        let secure = SecureRoot::open(root).unwrap();

        let outcome = secure
            .remove_verified_hooked(std::path::Path::new("file.txt"), id, &hash, None)
            .unwrap();
        assert_eq!(outcome, VerifiedRemoval::Removed);
        assert!(
            !root.join("file.txt").exists(),
            "the verified object must be gone"
        );
        let remaining: Vec<String> = std::fs::read_dir(root)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name != ".msvc-kit")
            .collect();
        assert!(remaining.is_empty(), "unexpected files: {remaining:?}");
    }

    #[test]
    fn removal_keeps_a_file_modified_after_hashing() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path();
        std::fs::write(root.join("file.txt"), b"original").unwrap();
        let (id, hash) = open_identity(root, "file.txt");
        let secure = SecureRoot::open(root).unwrap();
        let root_for_hook = root.to_path_buf();

        let outcome = secure
            .remove_verified_hooked(
                std::path::Path::new("file.txt"),
                id,
                &hash,
                Some(&|| {
                    std::fs::write(root_for_hook.join("file.txt"), b"tampered")?;
                    Ok(())
                }),
            )
            .unwrap();

        assert_eq!(outcome, VerifiedRemoval::Modified);
        assert_eq!(
            std::fs::read(root.join("file.txt")).unwrap(),
            b"tampered",
            "the modified file must be preserved at its original path"
        );
    }

    #[test]
    fn removal_keeps_a_file_replaced_by_a_symlink_after_hashing() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let outside = guard.path().join("outside.txt");
        std::fs::write(&outside, b"outside").unwrap();
        std::fs::write(root.join("file.txt"), b"original").unwrap();
        let (id, hash) = open_identity(&root, "file.txt");
        let secure = SecureRoot::open(&root).unwrap();
        let root_for_hook = root.clone();
        let outside_for_hook = outside.clone();
        let swapped = Arc::new(AtomicBool::new(false));
        let swapped_for_hook = Arc::clone(&swapped);

        let outcome = secure.remove_verified_hooked(
            std::path::Path::new("file.txt"),
            id,
            &hash,
            Some(&move || {
                std::fs::remove_file(root_for_hook.join("file.txt"))?;
                swapped_for_hook.store(
                    file_link(&root_for_hook.join("file.txt"), &outside_for_hook),
                    Ordering::SeqCst,
                );
                Ok(())
            }),
        );
        if !swapped.load(Ordering::SeqCst) {
            eprintln!("SKIP: cannot create a file symlink on this host");
            return;
        }
        assert_eq!(outcome.unwrap(), VerifiedRemoval::NotRegular);
        assert_eq!(
            std::fs::read(&outside).unwrap(),
            b"outside",
            "the symlink target must never be touched"
        );
        assert_eq!(
            std::fs::read(root.join("file.txt")).unwrap(),
            b"outside",
            "the substitution is restored and left in place, not deleted"
        );
    }

    #[test]
    fn removal_is_anchored_when_a_parent_is_swapped_after_pin() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path().join("root");
        std::fs::create_dir_all(root.join("a").join("b")).unwrap();
        std::fs::write(root.join("a").join("b").join("file.txt"), b"payload").unwrap();
        let (id, hash) = open_identity(&root, "a/b/file.txt");
        let secure = SecureRoot::open(&root).unwrap();
        let outside = guard.path().join("outside");
        std::fs::create_dir_all(outside.join("b")).unwrap();
        std::fs::write(outside.join("sentinel.txt"), b"keep").unwrap();
        let root_for_hook = root.clone();
        let outside_for_hook = outside.clone();
        let swapped = Arc::new(AtomicBool::new(false));
        let swapped_for_hook = Arc::clone(&swapped);

        let outcome = secure.remove_verified_hooked(
            std::path::Path::new("a/b/file.txt"),
            id,
            &hash,
            Some(&move || {
                let moved = root_for_hook.join("a-real");
                if std::fs::rename(root_for_hook.join("a"), &moved).is_err() {
                    return Ok(());
                }
                swapped_for_hook.store(
                    dir_link(&root_for_hook.join("a"), &outside_for_hook),
                    Ordering::SeqCst,
                );
                Ok(())
            }),
        );
        if !swapped.load(Ordering::SeqCst) {
            eprintln!("SKIP: cannot create a directory reparse point");
            return;
        }
        assert_eq!(outcome.unwrap(), VerifiedRemoval::Removed);
        assert!(
            !root.join("a-real").join("b").join("file.txt").exists(),
            "the pinned real directory must lose the verified file"
        );
        assert!(
            !outside.join("b").join("file.txt").exists(),
            "the delete must never follow the swapped parent"
        );
        assert_eq!(
            std::fs::read(outside.join("sentinel.txt")).unwrap(),
            b"keep",
            "the reparse target must be untouched"
        );
    }

    #[test]
    fn removal_detects_identity_substitution_with_identical_bytes() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path();
        std::fs::write(root.join("file.txt"), b"identical").unwrap();
        let (id, hash) = open_identity(root, "file.txt");
        let secure = SecureRoot::open(root).unwrap();
        let root_for_hook = root.to_path_buf();

        let outcome = secure
            .remove_verified_hooked(
                std::path::Path::new("file.txt"),
                id,
                &hash,
                Some(&|| {
                    std::fs::rename(
                        root_for_hook.join("file.txt"),
                        root_for_hook.join("stashed.txt"),
                    )?;
                    std::fs::write(root_for_hook.join("file.txt"), b"identical")?;
                    Ok(())
                }),
            )
            .unwrap();

        assert_eq!(outcome, VerifiedRemoval::Substituted);
        assert_eq!(
            std::fs::read(root.join("file.txt")).unwrap(),
            b"identical",
            "the replacement is not deleted"
        );
        assert_eq!(
            std::fs::read(root.join("stashed.txt")).unwrap(),
            b"identical",
            "the original object is untouched"
        );
    }

    #[test]
    fn removal_reports_missing_and_non_regular_entries() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path();
        std::fs::create_dir(root.join("directory")).unwrap();
        std::fs::write(root.join("probe"), b"x").unwrap();
        let (id, hash) = open_identity(root, "probe");
        let secure = SecureRoot::open(root).unwrap();

        assert_eq!(
            secure
                .remove_verified_hooked(std::path::Path::new("absent"), id, &hash, None)
                .unwrap(),
            VerifiedRemoval::Missing
        );
        assert_eq!(
            secure
                .remove_verified_hooked(std::path::Path::new("directory"), id, &hash, None)
                .unwrap(),
            VerifiedRemoval::NotRegular
        );
        assert!(
            root.join("directory").is_dir(),
            "the directory must survive"
        );
    }

    #[test]
    fn remove_recorded_file_deletes_matching_bytes_and_keeps_drift() {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path();
        std::fs::write(root.join("file.txt"), b"payload").unwrap();
        let secure = SecureRoot::open(root).unwrap();
        let hash = sha(b"payload");

        assert_eq!(
            remove_recorded_file(&secure, std::path::Path::new("file.txt"), &hash, None).unwrap(),
            VerifiedRemoval::Removed
        );
        assert!(!root.join("file.txt").exists());

        std::fs::write(root.join("file.txt"), b"changed").unwrap();
        assert_eq!(
            remove_recorded_file(&secure, std::path::Path::new("file.txt"), &hash, None).unwrap(),
            VerifiedRemoval::Modified
        );
        assert_eq!(
            std::fs::read(root.join("file.txt")).unwrap(),
            b"changed",
            "drifted bytes are preserved"
        );
    }
}
