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
use crate::installer::path_safety::check_no_reparse_within;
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
pub async fn clean_installation(root: &Path, selection: &CleanSelection) -> Result<CleanReport> {
    // Serialize with installers on the same root.
    let _lock = crate::toolchain_lock::lock_installation(root)?;
    let mut report = CleanReport::default();
    let manifests_dir = root.join(".msvc-kit").join("installed-manifests");
    let mut manifests: Vec<(PathBuf, InstalledManifest)> = Vec::new();
    match std::fs::read_dir(&manifests_dir) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                match std::fs::read(&path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<InstalledManifest>(&bytes).ok())
                {
                    Some(manifest) => manifests.push((path, manifest)),
                    None => report
                        .errors
                        .push(format!("unreadable installed manifest: {}", path.display())),
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(report),
        Err(error) => return Err(error.into()),
    }

    if let Err(error) = check_no_reparse_within(root, &manifests_dir) {
        report.errors.push(format!(
            "refusing to read installed manifests through a reparse point: {error}"
        ));
        return Ok(report);
    }

    let mut empty_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    for (manifest_path, manifest) in manifests {
        if !selection_included(&manifest, selection) {
            continue;
        }
        // A manifest is retired only when every recorded path was handled
        // safely. An unsafe path, a hash-read error or a failed deletion must
        // leave the manifest (and ownership entries) in place so verify/repair
        // can still see what remained.
        let mut keep_manifest = false;
        for file in &manifest.files {
            let relative = match safe_relative(&file.path) {
                Some(relative) => relative,
                None => {
                    report
                        .errors
                        .push(format!("refusing unsafe manifest path {:?}", file.path));
                    keep_manifest = true;
                    continue;
                }
            };
            let absolute = root.join(&relative);
            // Validate every ancestor, not just the final file: a junction in
            // an intermediate directory would otherwise make the hash read
            // and the deletion operate on an outside file.
            if let Err(error) = check_no_reparse_within(root, &absolute) {
                report.errors.push(format!(
                    "refusing unsafe manifest path {:?}: {error}",
                    file.path
                ));
                keep_manifest = true;
                continue;
            }
            let meta = match std::fs::symlink_metadata(&absolute) {
                Ok(meta) => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    report.already_missing += 1;
                    continue;
                }
                Err(error) => {
                    report
                        .errors
                        .push(format!("failed to inspect {}: {error}", file.path));
                    keep_manifest = true;
                    continue;
                }
            };
            if meta.file_type().is_symlink() {
                report.errors.push(format!(
                    "refusing to delete symlink or junction at {:?}; keeping it and the manifest",
                    file.path
                ));
                keep_manifest = true;
                continue;
            }
            if !meta.is_file() {
                report.errors.push(format!(
                    "refusing to delete non-file at {:?}; keeping it and the manifest",
                    file.path
                ));
                keep_manifest = true;
                continue;
            }
            let actual = match crate::downloader::hash::compute_file_hash(&absolute).await {
                Ok(hash) => hash,
                Err(error) => {
                    report
                        .errors
                        .push(format!("failed to hash {}: {error}", file.path));
                    keep_manifest = true;
                    continue;
                }
            };
            if !actual.eq_ignore_ascii_case(&file.sha256) {
                // The user (or anything else) changed the bytes: this file is
                // no longer ours to delete.
                report.kept_modified.push(file.path.clone());
                continue;
            }
            // Re-check immediately before the deletion as well, so a path
            // swap between the hash read and the removal is refused.
            if let Err(error) = check_no_reparse_within(root, &absolute) {
                report.errors.push(format!(
                    "refusing unsafe manifest path {:?}: {error}",
                    file.path
                ));
                keep_manifest = true;
                continue;
            }
            match std::fs::remove_file(&absolute) {
                Ok(()) => {
                    report.removed += 1;
                    if let Some(parent) = absolute.parent() {
                        empty_dirs.insert(parent.to_path_buf());
                    }
                }
                Err(error) => {
                    report
                        .errors
                        .push(format!("failed to remove {}: {error}", file.path));
                    keep_manifest = true;
                }
            }
        }
        if keep_manifest {
            report.errors.push(format!(
                "kept manifest {} because not every recorded path could be handled safely",
                manifest_path.display()
            ));
            continue;
        }
        if let Err(error) = check_no_reparse_within(root, &manifest_path) {
            report.errors.push(format!(
                "refusing to retire manifest through a reparse point: {error}"
            ));
            continue;
        }
        // Retire this manifest and drop the selection's ownership entries.
        match std::fs::remove_file(&manifest_path) {
            Ok(()) => report.manifests_removed.push(
                manifest_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string(),
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                report
                    .errors
                    .push(format!("failed to remove manifest: {error}"));
                continue;
            }
        }
        if let Err(error) = transaction::drop_owner_entries(root, &manifest.install_id) {
            report.errors.push(format!(
                "failed to drop ownership entries for {}: {error}",
                manifest.install_id
            ));
        }
    }

    // Remove now-empty directories, deepest first; stop at the root itself.
    let mut dirs: Vec<PathBuf> = empty_dirs.into_iter().collect();
    dirs.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
    for dir in dirs {
        let mut current = dir;
        while current.starts_with(root) && current != root {
            if let Err(error) = check_no_reparse_within(root, &current) {
                report.errors.push(format!(
                    "refusing to remove directory through a reparse point: {error}"
                ));
                break;
            }
            match std::fs::remove_dir(&current) {
                Ok(()) => {}
                Err(_) => break,
            }
            match current.parent() {
                Some(parent) => current = parent.to_path_buf(),
                None => break,
            }
        }
    }
    Ok(report)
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
