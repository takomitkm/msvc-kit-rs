//! Installed-manifest maintenance tests: the portable equivalent of the MSI
//! File table (spec 06 §3.5). One selection's manifest records every installed
//! file with its digest; verify/clean/repair are scoped by that manifest.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use msvc_kit::installer::lock_v2::{self, InstalledDiff};
use msvc_kit::installer::maintenance::{
    clean_installation, repair_installation, verify_installation, CleanSelection,
};
use msvc_kit::installer::transaction::{self, FaultHook};

const VERSION: &str = "14.45.1";
const FILE_A: &str = "VC/Tools/MSVC/14.45.1/bin/Hostx64/x64/cl.exe";
const FILE_B: &str = "VC/Tools/MSVC/14.45.1/lib/x64/libcpmt.lib";
const PAYLOAD_NAME: &str = "payload.vsix";

fn make_zip(path: &Path, entries: &[(&str, &[u8])]) {
    let file = std::fs::File::create(path).unwrap();
    let mut zip = zip::ZipWriter::new(file);
    for (name, contents) in entries {
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        zip.start_file(name, options).unwrap();
        use std::io::Write as _;
        zip.write_all(contents).unwrap();
    }
    zip.finish().unwrap();
}

struct Fixture {
    _guard: tempfile::TempDir,
    root: PathBuf,
    payload: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let guard = tempfile::tempdir().unwrap();
        let root = guard.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        let payload = guard.path().join(PAYLOAD_NAME);
        make_zip(&payload, &[(FILE_A, b"cl-bytes"), (FILE_B, b"lib-bytes")]);
        Self {
            _guard: guard,
            root,
            payload,
        }
    }

    /// Install the payload through a real transaction, exactly as the
    /// production finalize paths do (selection set, manifests written).
    async fn install(&self) {
        let mut tx = transaction::Transaction::begin(&self.root, "test-plan", FaultHook::none())
            .expect("begin");
        let staged = tx
            .stage_package(
                "msvc",
                std::slice::from_ref(&self.payload),
                &HashMap::new(),
                |_| true,
            )
            .await
            .expect("stage");
        tx.set_selection("msvc", VERSION, "x64", "x64");
        let merged = tx.merge(std::slice::from_ref(&staged)).expect("merge");
        tx.commit(&merged).await.expect("commit");
    }

    /// Copy the payload into the root's download cache so repair can find it.
    fn cache_payload(&self) {
        let dir = self.root.join("downloads").join("msvc");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(&self.payload, dir.join(PAYLOAD_NAME)).unwrap();
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }
}

async fn diffs(fixture: &Fixture) -> Vec<InstalledDiff> {
    verify_installation(&fixture.root, None).await.unwrap()
}

#[tokio::test]
async fn manifest_records_every_installed_file_selection_and_payload() {
    let fixture = Fixture::new();
    fixture.install().await;

    let manifest = lock_v2::load_installed_manifest(&fixture.root, None).unwrap();
    assert_eq!(manifest.files.len(), 2, "{:?}", manifest.files);
    let selection = manifest.selection.expect("selection recorded");
    assert_eq!(selection.component, "msvc");
    assert_eq!(selection.version, VERSION);
    assert_eq!(selection.host_arch, "x64");
    assert_eq!(selection.target_arch, "x64");
    assert_eq!(manifest.payloads.len(), 1);
    assert_eq!(manifest.payloads[0].file_name, PAYLOAD_NAME);
    assert_eq!(
        manifest.payloads[0].size,
        std::fs::metadata(&fixture.payload).unwrap().len()
    );
}

#[tokio::test]
async fn reinstall_keeps_the_manifest_complete_when_files_are_skipped() {
    let fixture = Fixture::new();
    fixture.install().await;
    // Identical bytes: the second commit skips every write.
    fixture.install().await;

    let manifest = lock_v2::load_installed_manifest(&fixture.root, None).unwrap();
    assert_eq!(
        manifest.files.len(),
        2,
        "skipped files must still be recorded: {:?}",
        manifest.files
    );
    assert!(diffs(&fixture).await.is_empty());
}

#[tokio::test]
async fn verify_reports_missing_modified_and_in_scope_extra_only() {
    let fixture = Fixture::new();
    fixture.install().await;
    assert!(diffs(&fixture).await.is_empty());

    std::fs::write(fixture.path(FILE_A), b"tampered").unwrap();
    std::fs::remove_file(fixture.path(FILE_B)).unwrap();
    // Unrecorded file in a directory the selection owns: in scope.
    std::fs::write(
        fixture.path("VC/Tools/MSVC/14.45.1/bin/Hostx64/x64/extra.dll"),
        b"x",
    )
    .unwrap();
    // Sibling version tree: another selection, out of scope.
    let sibling = fixture.path("VC/Tools/MSVC/14.50.0");
    std::fs::create_dir_all(&sibling).unwrap();
    std::fs::write(sibling.join("user.txt"), b"mine").unwrap();

    let diffs = diffs(&fixture).await;
    assert!(diffs.contains(&InstalledDiff::Modified {
        path: FILE_A.to_string()
    }));
    assert!(diffs.contains(&InstalledDiff::Missing {
        path: FILE_B.to_string()
    }));
    assert!(diffs.iter().any(|diff| matches!(
        diff,
        InstalledDiff::Extra { path } if path.ends_with("extra.dll")
    )));
    assert!(
        !diffs
            .iter()
            .any(|diff| matches!(diff, InstalledDiff::Extra { path } if path.contains("14.50.0"))),
        "sibling selection must stay out of scope: {diffs:?}"
    );
}

#[tokio::test]
async fn clean_removes_only_recorded_unchanged_files() {
    let fixture = Fixture::new();
    fixture.install().await;

    // User changed FILE_A and added an unrecorded file next to it.
    std::fs::write(fixture.path(FILE_A), b"user-edited").unwrap();
    std::fs::write(
        fixture.path("VC/Tools/MSVC/14.45.1/bin/Hostx64/x64/notes.txt"),
        b"mine",
    )
    .unwrap();

    let report = clean_installation(
        &fixture.root,
        &CleanSelection::Component {
            component: "msvc".to_string(),
            version: Some(VERSION.to_string()),
        },
    )
    .await
    .unwrap();

    assert_eq!(report.removed, 1, "only FILE_B still matches its digest");
    assert_eq!(report.kept_modified, vec![FILE_A.to_string()]);
    assert_eq!(report.already_missing, 0);
    assert_eq!(report.manifests_removed.len(), 1);
    assert!(report.errors.is_empty(), "{:?}", report.errors);

    assert!(fixture.path(FILE_A).exists(), "modified file must be kept");
    assert!(!fixture.path(FILE_B).exists(), "unchanged file removed");
    assert!(
        fixture
            .path("VC/Tools/MSVC/14.45.1/bin/Hostx64/x64/notes.txt")
            .exists(),
        "unrecorded file must be kept"
    );
    let manifests = fixture.root.join(".msvc-kit").join("installed-manifests");
    assert_eq!(std::fs::read_dir(&manifests).unwrap().count(), 0);
}

#[tokio::test]
async fn repair_restores_drifted_files_from_the_cached_payload() {
    let fixture = Fixture::new();
    fixture.install().await;
    fixture.cache_payload();

    std::fs::write(fixture.path(FILE_A), b"tampered").unwrap();
    std::fs::remove_file(fixture.path(FILE_B)).unwrap();
    assert_eq!(diffs(&fixture).await.len(), 2);

    let report = repair_installation(&fixture.root, None).await.unwrap();
    assert_eq!(report.diffs.len(), 2);
    assert_eq!(report.repaired_files, Some(2));
    assert_eq!(std::fs::read(fixture.path(FILE_A)).unwrap(), b"cl-bytes");
    assert_eq!(std::fs::read(fixture.path(FILE_B)).unwrap(), b"lib-bytes");
    assert!(
        diffs(&fixture).await.is_empty(),
        "repair leaves a clean tree"
    );

    // A second repair has nothing to do and does not open a transaction.
    let again = repair_installation(&fixture.root, None).await.unwrap();
    assert!(again.diffs.is_empty());
    assert_eq!(again.repaired_files, None);
}

#[tokio::test]
async fn repair_fails_closed_without_the_cached_payload() {
    let fixture = Fixture::new();
    fixture.install().await;

    std::fs::write(fixture.path(FILE_A), b"tampered").unwrap();
    let error = repair_installation(&fixture.root, None).await.unwrap_err();
    assert!(
        format!("{error}").contains("download cache"),
        "unexpected error: {error}"
    );
    // Nothing was mutated: the tampered bytes are still there.
    assert_eq!(std::fs::read(fixture.path(FILE_A)).unwrap(), b"tampered");
}

fn write_manifest(root: &Path, name: &str, files: serde_json::Value) {
    let dir = root.join(".msvc-kit").join("installed-manifests");
    std::fs::create_dir_all(&dir).unwrap();
    let document = serde_json::json!({
        "schema": "msvc-kit.installed-manifest.v1",
        "install_id": name.trim_end_matches(".json"),
        "files": files,
        "selection": {
            "component": "msvc",
            "version": VERSION,
            "host_arch": "x64",
            "target_arch": "x64"
        },
        "payloads": []
    });
    std::fs::write(
        dir.join(name),
        serde_json::to_vec_pretty(&document).unwrap(),
    )
    .unwrap();
}

fn manifest_entry(path: &str, bytes: &[u8]) -> serde_json::Value {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    serde_json::json!({
        "path": path,
        "size": bytes.len(),
        "sha256": hex::encode(hasher.finalize()),
        "owners": ["evil"],
        "kind": "file"
    })
}

/// Traversal entries in a manifest are reported and never resolved.
#[tokio::test]
async fn clean_reports_manifest_path_traversal_without_touching_outside() {
    let fixture = Fixture::new();
    fixture.install().await;
    let outside = fixture._guard.path().join("outside.txt");
    std::fs::write(&outside, b"outside-bytes").unwrap();
    write_manifest(
        &fixture.root,
        "evil.json",
        serde_json::json!([manifest_entry("../outside.txt", b"outside-bytes")]),
    );

    let report = clean_installation(&fixture.root, &CleanSelection::All)
        .await
        .unwrap();

    assert!(
        report
            .errors
            .iter()
            .any(|error| error.contains("refusing unsafe manifest path")),
        "traversal must be reported: {:?}",
        report.errors
    );
    assert_eq!(std::fs::read(&outside).unwrap(), b"outside-bytes");
}

/// A manifest that is a symlink/reparse point is reported, not followed.
#[tokio::test]
async fn clean_reports_a_symlinked_manifest_without_following_it() {
    let fixture = Fixture::new();
    fixture.install().await;
    let keep = fixture.path("other/keep.txt");
    std::fs::create_dir_all(keep.parent().unwrap()).unwrap();
    std::fs::write(&keep, b"keep-me").unwrap();
    let outside_manifest = fixture._guard.path().join("outside-manifest.json");
    std::fs::write(
        &outside_manifest,
        serde_json::to_vec_pretty(&serde_json::json!({
            "schema": "msvc-kit.installed-manifest.v1",
            "install_id": "outside",
            "files": [manifest_entry("other/keep.txt", b"keep-me")],
            "selection": {
                "component": "msvc",
                "version": VERSION,
                "host_arch": "x64",
                "target_arch": "x64"
            },
            "payloads": []
        }))
        .unwrap(),
    )
    .unwrap();
    let link = fixture
        .root
        .join(".msvc-kit")
        .join("installed-manifests")
        .join("linked.json");
    #[cfg(unix)]
    let created = std::os::unix::fs::symlink(&outside_manifest, &link).is_ok();
    #[cfg(windows)]
    let created = std::os::windows::fs::symlink_file(&outside_manifest, &link).is_ok();
    #[cfg(not(any(unix, windows)))]
    let created = false;
    if !created {
        eprintln!("SKIP: cannot create a file symlink on this host");
        return;
    }

    let report = clean_installation(&fixture.root, &CleanSelection::All)
        .await
        .unwrap();

    assert!(
        report
            .errors
            .iter()
            .any(|error| error.contains("unreadable installed manifest")),
        "the symlinked manifest must be reported: {:?}",
        report.errors
    );
    assert!(
        keep.exists(),
        "a manifest behind a symlink must never drive a deletion"
    );
}

/// A recorded path that is a symlink is kept and reported, never followed.
#[tokio::test]
async fn clean_keeps_a_recorded_path_that_is_a_symlink() {
    let fixture = Fixture::new();
    fixture.install().await;
    let outside = fixture._guard.path().join("outside-target.txt");
    std::fs::write(&outside, b"outside-target").unwrap();
    std::fs::remove_file(fixture.path(FILE_A)).unwrap();
    #[cfg(unix)]
    let created = std::os::unix::fs::symlink(&outside, fixture.path(FILE_A)).is_ok();
    #[cfg(windows)]
    let created = std::os::windows::fs::symlink_file(&outside, fixture.path(FILE_A)).is_ok();
    #[cfg(not(any(unix, windows)))]
    let created = false;
    if !created {
        eprintln!("SKIP: cannot create a file symlink on this host");
        return;
    }

    let report = clean_installation(
        &fixture.root,
        &CleanSelection::Component {
            component: "msvc".to_string(),
            version: Some(VERSION.to_string()),
        },
    )
    .await
    .unwrap();

    assert_eq!(report.kept_modified, vec![FILE_A.to_string()]);
    assert_eq!(std::fs::read(&outside).unwrap(), b"outside-target");
    assert!(std::fs::symlink_metadata(fixture.path(FILE_A))
        .unwrap()
        .file_type()
        .is_symlink());
}

/// Empty directories are removed deepest-first, but a directory that still
/// contains an unrecorded file (or is a shared parent) is left alone.
#[tokio::test]
async fn clean_removes_only_safe_empty_directories() {
    let fixture = Fixture::new();
    fixture.install().await;
    let notes = fixture.path("VC/Tools/MSVC/14.45.1/bin/Hostx64/x64/notes.txt");
    std::fs::write(&notes, b"mine").unwrap();

    let report = clean_installation(&fixture.root, &CleanSelection::All)
        .await
        .unwrap();
    assert_eq!(report.removed, 2, "{report:?}");
    assert!(notes.exists(), "unrecorded file must be kept");
    assert!(
        notes.parent().unwrap().exists(),
        "a non-empty directory must be kept"
    );
    assert!(
        !fixture.path("VC/Tools/MSVC/14.45.1/lib").exists(),
        "the emptied lib directory chain must be removed"
    );
    assert!(
        fixture.path("VC/Tools/MSVC/14.45.1").exists(),
        "a shared parent that still holds bin/ must be kept"
    );
}

#[tokio::test]
async fn clean_reports_missing_recorded_files() {
    let fixture = Fixture::new();
    fixture.install().await;
    std::fs::remove_file(fixture.path(FILE_B)).unwrap();

    let report = clean_installation(&fixture.root, &CleanSelection::All)
        .await
        .unwrap();

    assert_eq!(report.removed, 1);
    assert_eq!(report.already_missing, 1);
    assert!(report.kept_modified.is_empty(), "{report:?}");
    assert_eq!(report.errors, Vec::<String>::new());
    assert!(!fixture.path(FILE_A).exists());
}

#[tokio::test]
async fn clean_is_idempotent_after_the_manifest_is_retired() {
    let fixture = Fixture::new();
    fixture.install().await;
    clean_installation(&fixture.root, &CleanSelection::All)
        .await
        .unwrap();

    let again = clean_installation(&fixture.root, &CleanSelection::All)
        .await
        .unwrap();
    assert_eq!(again.removed, 0);
    assert_eq!(again.already_missing, 0);
    assert!(again.errors.is_empty(), "{:?}", again.errors);
    assert!(again.manifests_removed.is_empty());
}
