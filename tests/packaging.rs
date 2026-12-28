//! Packaging contract tests (`SPEC-SYS-001` FR-SYS-003, `SPEC-WM-001`
//! NFR-WM-001).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const MANIFEST_DIR: &str = env!("CARGO_MANIFEST_DIR");

fn repo_path(relative: &str) -> PathBuf {
    Path::new(MANIFEST_DIR).join(relative)
}

/// REQ: NFR-WM-001, FR-SYS-003 — the Makefile installs the compositor binary
/// into the standard bindir and shared crates stay pinned to an exact
/// `foxycat-common` revision.
#[test]
fn packaging_and_dependency_contract() {
    let manifest = fs::read_to_string(repo_path("Cargo.toml")).unwrap();
    let mut pinned = 0;
    for package in ["foxycat-config", "foxycat-ipc", "foxycat-theme"] {
        assert!(
            manifest.contains(&format!("[dependencies.{package}]")),
            "missing shared dependency table for {package}"
        );
    }
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with("git = \"https://github.com/FoxyCat-dev/foxycat-common\"") {
            pinned += 1;
        }
        if line.starts_with("rev = \"") {
            let rev = line.split('"').nth(1).unwrap_or_default().trim().to_owned();
            assert_eq!(rev.len(), 40);
            assert!(rev.chars().all(|c| c.is_ascii_hexdigit()));
        }
        assert!(
            !line.starts_with("branch =") && !line.starts_with("tag ="),
            "shared crate must not float on branch/tag: {line}"
        );
    }
    assert_eq!(pinned, 3);

    let makefile = fs::read_to_string(repo_path("Makefile")).unwrap();
    assert!(
        makefile.contains("target/release/foxycat-wm") && makefile.contains("$(BINDIR)/foxycat-wm")
    );
    let has_make = Command::new("make")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok();
    if has_make {
        let temp = tempfile::tempdir().unwrap();
        let dry = Command::new("make")
            .args(["-n", "install-binary"])
            .arg(format!("DESTDIR={}", temp.path().display()))
            .arg("PREFIX=/usr")
            .current_dir(MANIFEST_DIR)
            .output()
            .unwrap();
        assert!(dry.status.success());
        let out = String::from_utf8_lossy(&dry.stdout);
        assert!(
            out.contains("target/release/foxycat-wm")
                && out.contains(&format!("{}/usr/bin/foxycat-wm", temp.path().display()))
        );
    }
}
