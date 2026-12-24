#![cfg(unix)]

use std::{fs, process::Command};

use gihon::Project;
use serde_json::{Value, json};

#[test]
fn file_explanations_require_matching_evidence_and_do_not_change_the_plan() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let config = root.join("Gihon.toml");
    let original = r#"
project = "example"
[products.core]
generated = ["changed", "removed"]
toolchain = "local"
target = "host"
command = ["sh", "-c", 'cat changed > "$GIHON_OUTPUT"']
[products.wrapper]
dependencies = ["core"]
toolchain = "local"
target = "host"
command = ["sh", "-c", 'cat "$GIHON_DEP_core" > "$GIHON_OUTPUT"']
"#;
    fs::write(&config, original).unwrap();
    fs::write(root.join("changed"), "first").unwrap();
    fs::write(root.join("removed"), "private contents").unwrap();
    let project = Project::open(&config).unwrap();
    let snapshot = project.inventory().unwrap();
    let base = project.build(None).unwrap();
    fs::write(
        root.join("prior.json"),
        serde_json::to_vec(&snapshot).unwrap(),
    )
    .unwrap();
    fs::write(root.join("added"), "another").unwrap();
    fs::write(root.join("changed"), "second").unwrap();
    fs::write(&config, original.replace("removed", "added")).unwrap();
    let current = Project::open(&config).unwrap();
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_gihon"))
            .current_dir(root)
            .args([
                "plan",
                "--base",
                &base.digest,
                "--explain",
                "--prior-inventory",
                "prior.json",
            ])
            .output()
            .unwrap()
    };
    let output = run();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut response: Value = serde_json::from_slice(&output.stdout).unwrap();
    let explanations = response
        .as_object_mut()
        .unwrap()
        .remove("explanations")
        .unwrap();
    assert_eq!(
        explanations["core"]["files"],
        json!({"added":["added"],"removed":["removed"],"modified":["changed"]})
    );
    assert_eq!(
        explanations["wrapper"]["changed_dependencies"],
        json!(["core"])
    );
    assert_eq!(
        explanations["wrapper"]["rebuilding_dependencies"],
        json!(["core"])
    );
    assert_eq!(
        response,
        serde_json::to_value(current.plan(Some(&base.digest)).unwrap()).unwrap()
    );
    let without_files = current.explain(Some(&base.digest), None).unwrap();
    assert!(without_files.explanations["core"].files.is_none());
    assert!(without_files.explanations["core"].guidance[0].contains("--prior-inventory"));
    fs::write(
        root.join("prior.json"),
        serde_json::to_vec(&current.inventory().unwrap()).unwrap(),
    )
    .unwrap();
    let invalid = run();
    assert!(!invalid.status.success());
    assert!(invalid.stdout.is_empty());
}
