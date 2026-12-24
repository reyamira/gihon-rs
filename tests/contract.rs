#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::Command;

use gihon::{Action, Project, Reason, Store};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const CONFIG: &str = r#"
project = "demo"
[products.compile]
generated = ["source"]
command = ["sh", "-c", 'echo compile >> calls; cat source > "$GIHON_OUTPUT"']
toolchain = "compiler-1"
target = "host"
settings = { mode = "debug" }

[products.package]
dependencies = ["compile"]
generated = ["BUILD.json"]
command = ["sh", "-c", 'echo package >> calls; cat "$GIHON_DEP_compile" BUILD.json > "$GIHON_OUTPUT"']
toolchain = "cat-1"
target = "portable"
"#;

fn fixture() -> (TempDir, Project) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("source"), "payload").unwrap();
    fs::write(root.join("BUILD.json"), r#"{"commit":"first"}"#).unwrap();
    let project = configure(root, CONFIG);
    (dir, project)
}

fn configure(root: &Path, config: &str) -> Project {
    let file = root.join("Gihon.toml");
    fs::write(&file, config).unwrap();
    Project::open(file).unwrap()
}

#[test]
fn package_metadata_is_not_a_compiler_input() {
    let (dir, project) = fixture();
    let root = dir.path();
    let initial = project.build(None).unwrap();
    let base = Some(initial.digest.as_str());
    let calls = root.join("calls");
    fs::remove_file(&calls).unwrap();
    fs::write(root.join("BUILD.json"), r#"{"commit":"next"}"#).unwrap();
    let plan = project.plan(base).unwrap();
    assert_eq!(
        serde_json::to_vec(&plan).unwrap(),
        serde_json::to_vec(&project.plan(base).unwrap()).unwrap()
    );
    assert!(!calls.exists());
    assert_eq!(plan.products["compile"].reasons, [Reason::Unchanged]);
    assert_eq!(plan.products["package"].reasons, [Reason::InputsChanged]);
    let next = project.build(base).unwrap();
    assert_eq!(fs::read_to_string(calls).unwrap(), "package\n");
    let first = &initial.manifest.artifacts;
    let second = &next.manifest.artifacts;
    assert_eq!(first["compile"].id, second["compile"].id);
    assert_ne!(first["package"].digest, second["package"].digest);
    assert_eq!(
        second["package"].dependencies["compile"],
        first["compile"].id
    );
}

#[test]
fn changes_propagate_by_key_even_if_output_bytes_would_match() {
    let (dir, project) = fixture();
    let initial = project.build(None).unwrap();
    for (field, reason) in [
        ("compiler-1", Reason::ToolchainChanged),
        ("host", Reason::TargetChanged),
        ("debug", Reason::SettingsChanged),
        ("echo compile", Reason::CommandChanged),
    ] {
        let changed = configure(dir.path(), &CONFIG.replace(field, "other"));
        let plan = changed.plan(Some(&initial.digest)).unwrap();
        let compile = &plan.products["compile"];
        let package = &plan.products["package"];
        assert_eq!(compile.reasons, [reason]);
        assert_eq!(package.reasons, [Reason::DependenciesChanged]);
        for (name, item) in [("compile", compile), ("package", package)] {
            assert!(item.affected);
            assert_eq!(item.action, Action::Build);
            assert_ne!(item.key, initial.manifest.artifacts[name].key);
        }
    }
}

#[test]
fn absent_bytes_are_not_a_source_change_or_a_reuse_grant() {
    let (dir, project) = fixture();
    let build = project.build(None).unwrap();
    let object = &build.manifest.artifacts["compile"].digest;
    fs::remove_file(dir.path().join(".gihon/objects").join(object)).unwrap();
    let plan = project.plan(Some(&build.digest)).unwrap();
    assert_eq!(plan.products["compile"].reasons, [Reason::ArtifactMissing]);
    assert_eq!(
        plan.products["package"].reasons,
        [Reason::DependencyRebuilt]
    );
    assert!(plan.products.values().all(|p| !p.affected));
    let restored = project.build(Some(&build.digest)).unwrap();
    assert_eq!(restored.digest, build.digest);
}

#[test]
fn recovery_requires_an_external_pin_and_matching_project_product_and_bytes() {
    let (dir, project) = fixture();
    let root = dir.path();
    let build = project.build(None).unwrap();
    let pin = &build.digest;
    let store = Store::new(root.join(".gihon"));
    let out = root.join("recovered");
    let missing_pin = Command::new(env!("CARGO_BIN_EXE_gihon"))
        .current_dir(root)
        .args(["recover", "--product", "package", "--output", "recovered"])
        .output()
        .unwrap();
    assert!(!missing_pin.status.success());
    assert!(store.recover("other", pin, "package", &out).is_err());
    assert!(store.recover("demo", pin, "other", &out).is_err());
    assert!(project.recover("../latest", "package", &out).is_err());
    assert!(!out.exists());

    let manifests = root.join(".gihon/manifests");
    let original = manifests.join(format!("{pin}.json"));
    let bytes = fs::read(&original).unwrap();
    let mut bad = serde_json::to_value(&build.manifest).unwrap();
    bad["artifacts"]["package"]["dependencies"]["compile"] = "foreign".into();
    let tampered = serde_json::to_vec(&bad).unwrap();
    let other_pin = hex::encode(Sha256::digest(&tampered));
    fs::write(manifests.join(format!("{other_pin}.json")), &tampered).unwrap();
    // Even a matching file digest cannot repair inconsistent dependency IDs.
    assert!(project.recover(&other_pin, "package", &out).is_err());
    fs::write(&original, tampered).unwrap();
    assert!(project.recover(pin, "package", &out).is_err());
    fs::write(original, bytes).unwrap();
    assert!(!out.exists());

    fs::write(&out, b"existing").unwrap();
    assert!(project.recover(pin, "package", &out).is_err());
    assert_eq!(fs::read(&out).unwrap(), b"existing");
    fs::remove_file(&out).unwrap();
    let digest = &build.manifest.artifacts["package"].digest;
    fs::write(root.join(".gihon/objects").join(digest), b"corrupt").unwrap();
    assert!(project.recover(pin, "package", &out).is_err());
    assert!(project.build(Some(pin)).is_err());
    assert!(!out.exists());
}

#[test]
fn failed_producer_cannot_publish_a_manifest_or_replace_prior_success() {
    let (dir, project) = fixture();
    let first = project.build(None).unwrap();
    let broken = configure(
        dir.path(),
        &CONFIG.replace("echo package", "exit 7; echo package"),
    );
    assert!(broken.build(Some(&first.digest)).is_err());
    let manifests = dir.path().join(".gihon/manifests");
    assert_eq!(fs::read_dir(manifests).unwrap().count(), 1);
    let out = dir.path().join("prior");
    broken.recover(&first.digest, "package", &out).unwrap();
    assert_eq!(
        fs::read_to_string(out).unwrap(),
        r#"payload{"commit":"first"}"#
    );
}
