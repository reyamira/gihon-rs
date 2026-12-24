#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::Command;

use gihon::{Action, Project, Reason};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

/// Gihon creates the empty GIHON_OUTPUT directory for a grouped product.
const COMPILE: &str = r#"
project = "demo"
[products.compile]
generated = ["source"]
outputs = ["meta.json", "lib"]
command = ["sh", "-c", 'cat source > "$GIHON_OUTPUT/lib"; printf meta > "$GIHON_OUTPUT/meta.json"']
toolchain = "compiler-1"
target = "host"
"#;

const PACKAGE: &str = r#"
[products.package]
dependencies = ["compile"]
command = ["sh", "-c", 'cat "$GIHON_DEP_compile/lib" "$GIHON_DEP_compile/meta.json" > "$GIHON_OUTPUT"']
toolchain = "cat-1"
target = "portable"
"#;

fn fixture(config: &str) -> (TempDir, Project) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("source"), "payload").unwrap();
    let file = dir.path().join("Gihon.toml");
    fs::write(&file, config).unwrap();
    let project = Project::open(file).unwrap();
    (dir, project)
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn gihon(root: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_gihon"))
        .current_dir(root)
        .args(args)
        .output()
        .unwrap()
}

fn sha(value: &Value) -> String {
    hex::encode(Sha256::digest(serde_json::to_vec(value).unwrap()))
}

#[test]
fn cli_builds_consumes_and_recovers_an_output_group() {
    let (dir, project) = fixture(&format!("{COMPILE}{PACKAGE}"));
    let root = dir.path();
    let build = gihon(root, &["build"]);
    assert!(build.status.success(), "{build:?}");
    let build: Value = serde_json::from_slice(&build.stdout).unwrap();
    let pin = build["digest"].as_str().unwrap();
    let recover = |product: &str, output: &str| {
        gihon(
            root,
            &[
                "recover",
                "--manifest",
                pin,
                "--product",
                product,
                "--output",
                output,
            ],
        )
    };

    assert!(recover("compile", "restored").status.success());
    let restored = root.join("restored");
    assert_eq!(entries(&restored), ["lib", "meta.json"]);
    assert_eq!(fs::read(restored.join("lib")).unwrap(), b"payload");
    assert_eq!(fs::read(restored.join("meta.json")).unwrap(), b"meta");
    assert!(recover("package", "bundle").status.success());
    assert_eq!(fs::read(root.join("bundle")).unwrap(), b"payloadmeta");

    // Neither an empty directory nor a file may be replaced.
    fs::create_dir(root.join("empty")).unwrap();
    let before = entries(root);
    assert!(!recover("compile", "empty").status.success());
    assert!(!recover("compile", "bundle").status.success());
    assert!(entries(&root.join("empty")).is_empty());
    assert_eq!(fs::read(root.join("bundle")).unwrap(), b"payloadmeta");
    assert_eq!(entries(root), before);

    let plan = project.plan(Some(pin)).unwrap();
    assert!(plan.products.values().all(|p| p.action == Action::Reuse));
}

#[test]
fn producer_can_modify_private_dependency_members_without_changing_the_store() {
    let package = PACKAGE.replace("cat ", "printf changed > \"$GIHON_DEP_compile/lib\"; cat ");
    let (dir, project) = fixture(&format!("{COMPILE}{package}"));
    let build = project.build(None).unwrap();
    let root = dir.path();
    project
        .recover(&build.digest, "compile", root.join("original"))
        .unwrap();
    project
        .recover(&build.digest, "package", root.join("modified"))
        .unwrap();
    assert_eq!(fs::read(root.join("original/lib")).unwrap(), b"payload");
    assert_eq!(fs::read(root.join("modified")).unwrap(), b"changedmeta");
}

#[test]
fn a_bad_member_cannot_be_reused_or_partially_recovered() {
    let (dir, project) = fixture(&format!("{COMPILE}{PACKAGE}"));
    let root = dir.path();
    let build = project.build(None).unwrap();
    let pin = build.digest.as_str();
    // The second member fails, after the first has already been staged.
    let member = &build.manifest.artifacts["compile"].outputs["meta.json"];
    let object = root.join(".gihon/objects").join(member);
    let before = entries(root);

    fs::write(&object, "corrupt").unwrap();
    assert!(
        project
            .recover(pin, "compile", root.join("restored"))
            .is_err()
    );
    assert!(project.plan(Some(pin)).is_err());
    assert_eq!(entries(root), before);

    fs::remove_file(&object).unwrap();
    assert!(
        project
            .recover(pin, "compile", root.join("restored"))
            .is_err()
    );
    assert_eq!(entries(root), before);
    let plan = project.plan(Some(pin)).unwrap();
    assert_eq!(plan.products["compile"].reasons, [Reason::ArtifactMissing]);
    assert_eq!(project.build(Some(pin)).unwrap().digest, pin);
}

#[test]
fn produced_group_must_match_its_declaration_exactly() {
    for script in [
        r#": > "$GIHON_OUTPUT/lib""#,
        r#": > "$GIHON_OUTPUT/lib"; : > "$GIHON_OUTPUT/meta.json"; : > "$GIHON_OUTPUT/extra""#,
        r#": > "$GIHON_OUTPUT/lib"; ln -s lib "$GIHON_OUTPUT/meta.json""#,
        r#": > "$GIHON_OUTPUT/lib"; mkdir "$GIHON_OUTPUT/meta.json""#,
        r#"rmdir "$GIHON_OUTPUT"; : > "$GIHON_OUTPUT""#,
        r#"mv "$GIHON_OUTPUT" "$GIHON_OUTPUT.real"; : > "$GIHON_OUTPUT.real/lib"; : > "$GIHON_OUTPUT.real/meta.json"; ln -s "$GIHON_OUTPUT.real" "$GIHON_OUTPUT""#,
    ] {
        let config = COMPILE.replace(
            r#"cat source > "$GIHON_OUTPUT/lib"; printf meta > "$GIHON_OUTPUT/meta.json""#,
            script,
        );
        let (dir, project) = fixture(&config);
        assert!(project.build(None).is_err(), "accepted {script}");
        assert!(!dir.path().join(".gihon/manifests").exists());
    }
}

#[test]
fn self_consistent_evidence_cannot_smuggle_unsafe_or_unbound_members() {
    let (dir, project) = fixture(COMPILE);
    let root = dir.path();
    let build = project.build(None).unwrap();
    let original = serde_json::to_value(&build.manifest).unwrap();
    let member = build.manifest.artifacts["compile"].outputs["lib"].as_str();
    // Re-pin edited evidence, optionally recomputing the digests that bind it.
    let forge = |outputs: Value, rebind: bool| {
        let mut manifest = original.clone();
        let artifact = &mut manifest["artifacts"]["compile"];
        if rebind {
            artifact["digest"] = sha(&outputs).into();
            // The trailing flags are `imported` and `grouped`.
            let id = sha(&json!([
                "gihon.artifact",
                1,
                artifact["key"],
                artifact["dependencies"],
                artifact["digest"],
                false,
                true
            ]));
            artifact["id"] = id.into();
        }
        artifact["outputs"] = outputs;
        let pin = sha(&manifest);
        fs::write(
            root.join(".gihon/manifests").join(format!("{pin}.json")),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        pin
    };
    let out = root.join("restored");

    for (outputs, rebind) in [
        (json!({"../escape": member}), true),
        (json!({"a/b": member}), true),
        (json!({"..": member}), true),
        (json!({"lib": member, "LIB": member}), true),
        (json!({"lib": "../../source"}), true),
        (json!({"renamed": member}), false),
    ] {
        let pin = forge(outputs.clone(), rebind);
        assert!(
            project.recover(&pin, "compile", &out).is_err(),
            "accepted {outputs}"
        );
        assert!(!out.exists() && !root.join("escape").exists());
    }

    // Control: the same forgery with a safe, bound name is well formed.
    let pin = forge(json!({"renamed": member}), true);
    project.recover(&pin, "compile", &out).unwrap();
    assert_eq!(entries(&out), ["renamed"]);
}

#[test]
fn unsafe_or_ambiguous_declared_names_are_rejected() {
    let (dir, _) = fixture(COMPILE);
    let file = dir.path().join("Gihon.toml");
    for names in [
        r#"["../x"]"#,
        r#"["a/b"]"#,
        r#"["."]"#,
        r#"[".."]"#,
        r#"[""]"#,
        r#"["-rf"]"#,
        r#"["a", "a"]"#,
        r#"["a", "A"]"#,
    ] {
        fs::write(&file, COMPILE.replace(r#"["meta.json", "lib"]"#, names)).unwrap();
        assert!(Project::open(&file).is_err(), "accepted {names}");
    }
}
