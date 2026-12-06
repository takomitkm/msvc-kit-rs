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

/// Create a directory reparse point at `link` targeting `target`. Windows
/// uses a junction (`mklink /J`, no elevation needed); Unix uses a symlink.
fn make_directory_link(link: &Path, target: &Path) -> bool {
    #[cfg(windows)]
    {
        // `mklink` treats a forward slash as a switch prefix, so manifest-style
        // paths (`VC/Tools/...`) must be normalized to backslashes first.
        let link = link.display().to_string().replace('/', "\\");
        let target = target.display().to_string().replace('/', "\\");
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
}

fn installed_manifest_path(root: &Path) -> PathBuf {
    let dir = root.join(".msvc-kit").join("installed-manifests");
    let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("json"))
        .collect();
    assert_eq!(
        entries.len(),
        1,
        "expected one installed manifest: {entries:?}"
    );
    entries.pop().unwrap()
}

/// P1: clean must validate every ancestor directory, not only the final file.
/// A junction planted at an intermediate directory must not let hash
/// verification or deletion escape the install root; the manifest (and its
/// ownership records) must also survive an unsafe/partial clean so a later
/// repair still has a record of what remained.
#[tokio::test]
async fn clean_refuses_parent_junction_and_keeps_external_sentinel() {
    let fixture = Fixture::new();
    fixture.install().await;

    // Build an outside tree whose child has exactly the recorded digest.
    let outside = fixture._guard.path().join("outside-clean");
    let outside_file = outside.join("x64").join("cl.exe");
    std::fs::create_dir_all(outside_file.parent().unwrap()).unwrap();
    std::fs::write(&outside_file, b"cl-bytes").unwrap();
    std::fs::write(outside.join("sentinel.txt"), b"keep").unwrap();

    // Replace the intermediate Hostx64 directory with a junction to the
    // outside tree. The manifest still records the path under it.
    let host_dir = fixture.root.join("VC/Tools/MSVC/14.45.1/bin/Hostx64");
    std::fs::remove_dir_all(&host_dir).unwrap();
    if !make_directory_link(&host_dir, &outside) {
        // On Windows `mklink /J` works in a temp dir without elevation; a
        // failure means the regression is not actually being tested, so make
        // it loud rather than silently skipping to a false green.
        if cfg!(windows) {
            panic!("failed to create the junction this Windows regression requires");
        }
        eprintln!("SKIP: cannot create a directory reparse point");
        return;
    }

    let manifest_path = installed_manifest_path(&fixture.root);
    let manifest_before = std::fs::read(&manifest_path).unwrap();

    let report = clean_installation(
        &fixture.root,
        &CleanSelection::Component {
            component: "msvc".to_string(),
            version: Some(VERSION.to_string()),
        },
    )
    .await
    .unwrap();

    assert!(
        std::fs::read(&outside_file).is_ok_and(|bytes| bytes == b"cl-bytes"),
        "clean must not delete a file reached through a parent junction"
    );
    assert_eq!(
        std::fs::read(outside.join("sentinel.txt")).unwrap(),
        b"keep"
    );
    assert!(
        report
            .errors
            .iter()
            .any(|error| error.contains("reparse point")),
        "clean must report the unsafe path instead of treating it as a normal file: {:?}",
        report.errors
    );
    assert!(
        manifest_path.exists(),
        "an unsafe/partial clean must not retire the installed manifest"
    );
    assert_eq!(
        std::fs::read(&manifest_path).unwrap(),
        manifest_before,
        "the manifest bytes must be preserved for a later repair"
    );

    // FILE_B was reachable and unchanged; it may have been removed, but the
    // manifest still documents it so verify/repair can observe the state.
    assert!(!fixture.path(FILE_B).exists());
}
