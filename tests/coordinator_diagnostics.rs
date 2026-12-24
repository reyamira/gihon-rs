//! CLI contract for what a coordinator learns from a failed or diagnosed build,
//! and which private values it must never be told.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};

const GIHON: &str = env!("CARGO_BIN_EXE_gihon");
/// Every private value in these tests contains this marker.
const SECRET: &str = "s3cr3t-sentinel";

fn gihon(root: &Path) -> Command {
    let mut command = Command::new(GIHON);
    command.current_dir(root).env_remove("GIHON_COMMIT");
    command
}

fn assert_no_secret(output: &Output) {
    for bytes in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(bytes);
        assert!(!text.contains(SECRET), "{text}");
    }
}

fn failed_stderr(output: Output) -> String {
    assert!(!output.status.success(), "build succeeded");
    assert_no_secret(&output);
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn a_cargo_metadata_failure_names_its_stage_without_repeating_cargo() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("Cargo.toml"), "[package\n").unwrap();
    fs::write(
        root.join("Gihon.toml"),
        r#"
project = "demo"
[products.app]
cargo = "Cargo.toml"
toolchain = "rustc"
target = "host"
command = ["sh", "-c", "exit 0"]
"#,
    )
    .unwrap();
    let cargo = root.join("cargo");
    fs::write(
        &cargo,
        format!("#!/bin/sh\necho {SECRET}\necho {SECRET} >&2\nexit 101\n"),
    )
    .unwrap();
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let path =
        std::env::join_paths(std::iter::once(root.to_owned()).chain(std::env::split_paths(&path)))
            .unwrap();

    let output = gihon(root).arg("build").env("PATH", path).output().unwrap();
    let stderr = failed_stderr(output);
    assert!(stderr.contains("offline Cargo metadata"), "{stderr}");
    assert!(!stderr.contains("producer failed"), "{stderr}");
}

#[test]
fn a_producer_failure_is_not_reported_as_planning() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("source"), "source").unwrap();
    fs::write(
        root.join("Gihon.toml"),
        r#"
project = "demo"
[products.app]
generated = ["source"]
toolchain = "sh"
target = "host"
command = ["sh", "-c", "exit 7"]
"#,
    )
    .unwrap();

    let stderr = failed_stderr(gihon(root).arg("build").output().unwrap());
    assert!(stderr.contains("producer failed"), "{stderr}");
    assert!(!stderr.contains("offline Cargo metadata"), "{stderr}");
}

/// `package` ships one commit after `check`, which only exits successfully.
fn declare(root: &Path, policy: &str, baseline: &str) {
    let config = format!(
        r#"
project = "demo"
[products.check]
generated = ["source"]
verify = {{ policy = "{SECRET}-{policy}", baseline = "{SECRET}-{baseline}" }}
environment = ["DIAGNOSTICS_TOKEN"]
toolchain = "sh"
target = "host"
command = ["sh", "-c", "exit 0"]
[products.package]
dependencies = ["check"]
commit_bound = true
environment = ["DIAGNOSTICS_TOKEN"]
toolchain = "sh"
target = "host"
command = ["sh", "-c", 'printf %s "$GIHON_COMMIT" > "$GIHON_OUTPUT"']
"#
    );
    fs::write(root.join("Gihon.toml"), config).unwrap();
}

fn diagnose(root: &Path, commit: &str, base: Option<&str>) -> Value {
    let mut command = gihon(root);
    command
        .args(["--commit", commit, "build", "--diagnostics"])
        .env("DIAGNOSTICS_TOKEN", format!("{SECRET}-environment"));
    if let Some(base) = base {
        command.args(["--base", base]);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_no_secret(&output);
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();

    let diagnostics = &result["diagnostics"];
    let planning_ns = diagnostics["planning_ns"].as_u64().expect("planning_ns");
    assert!(planning_ns <= diagnostics["total_ns"].as_u64().unwrap());
    for name in ["check", "package"] {
        let guidance = diagnostics["products"][name]["guidance"]
            .as_array()
            .expect("guidance");
        assert!(!guidance.is_empty(), "{name}");
        assert!(guidance.iter().all(Value::is_string), "{name}");
    }
    result
}

#[test]
fn diagnostics_explain_evidence_and_commit_changes_without_private_values() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("source"), "source").unwrap();
    let commit = "a1".repeat(20);
    declare(root, "policy-1", "baseline-1");
    let first = diagnose(root, &commit, None);
    let base = first["digest"].as_str().unwrap();
    let reasons =
        |result: &Value, name: &str| result["diagnostics"]["products"][name]["reasons"].clone();

    declare(root, "policy-2", "baseline-1");
    let changed = diagnose(root, &commit, Some(base));
    assert_eq!(reasons(&changed, "check"), json!(["policy_changed"]));

    declare(root, "policy-1", "baseline-2");
    let changed = diagnose(root, &commit, Some(base));
    assert_eq!(reasons(&changed, "check"), json!(["baseline_changed"]));

    declare(root, "policy-1", "baseline-1");
    let changed = diagnose(root, &"0f".repeat(20), Some(base));
    assert_eq!(reasons(&changed, "check"), json!(["unchanged"]));
    assert_eq!(reasons(&changed, "package"), json!(["commit_changed"]));
}
