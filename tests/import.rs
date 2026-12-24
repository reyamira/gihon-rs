use std::fs;
use std::path::Path;

use gihon::Project;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

// Every producer leaves a trace in `calls`, so an import that runs one is seen.
const CONFIG: &str = r#"
project = "demo"
[products.compile]
generated = ["source"]
command = ["sh", "-c", 'echo compile >> calls; cat source > "$GIHON_OUTPUT"']
toolchain = "compiler-1"
target = "host"

[products.package]
dependencies = ["compile"]
generated = ["BUILD.json"]
command = ["sh", "-c", 'echo package >> calls; cat "$GIHON_DEP_compile" BUILD.json > "$GIHON_OUTPUT"']
toolchain = "cat-1"
target = "portable"

[products.other]
generated = ["unrelated"]
command = ["sh", "-c", 'echo other >> calls; cat unrelated > "$GIHON_OUTPUT"']
toolchain = "cat-1"
target = "portable"
"#;

fn fixture() -> (TempDir, Project) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("source"), "payload").unwrap();
    fs::write(root.join("BUILD.json"), "first").unwrap();
    fs::write(root.join("unrelated"), "other").unwrap();
    fs::write(root.join("Gihon.toml"), CONFIG).unwrap();
    let project = Project::open(root.join("Gihon.toml")).unwrap();
    (dir, project)
}

fn external(root: &Path, bytes: &str) -> (std::path::PathBuf, String) {
    let path = root.join("external");
    fs::write(&path, bytes).unwrap();
    (path, hex::encode(Sha256::digest(bytes)))
}

#[cfg(unix)]
#[test]
fn imported_bytes_are_recorded_recoverable_and_reused_without_a_producer() {
    let (dir, project) = fixture();
    let root = dir.path();
    let (path, digest) = external(root, "elsewhere");
    let plan = project.plan(None).unwrap();
    let key = &plan.products["compile"].key;
    let import = project
        .import_with_key(
            "compile",
            &path,
            &digest,
            Some(key),
            &Default::default(),
            None,
        )
        .unwrap();
    assert!(import.built.is_empty());
    assert_eq!(
        import.manifest.artifacts.keys().collect::<Vec<_>>(),
        ["compile"]
    );
    let artifact = &import.manifest.artifacts["compile"];
    assert_eq!(artifact.digest, digest);
    assert_eq!(serde_json::to_value(artifact).unwrap()["imported"], true);
    assert!(!root.join("calls").exists());

    fs::remove_file(path).unwrap();
    let output = root.join("recovered");
    let recovered = project.recover(&import.digest, "compile", &output).unwrap();
    assert_eq!(recovered.id, artifact.id);
    assert_eq!(fs::read_to_string(output).unwrap(), "elsewhere");

    let next = project.build(Some(&import.digest)).unwrap();
    assert_eq!(next.manifest.artifacts["compile"].id, artifact.id);
    assert!(!next.built.contains(&"compile".to_owned()));
}

#[cfg(unix)]
#[test]
fn imported_evidence_is_part_of_the_artifact_identity() {
    let (dir, project) = fixture();
    let built = project.build(None).unwrap();
    let (path, digest) = external(dir.path(), "payload");
    let import = project.import("compile", &path, &digest, None).unwrap();
    let produced = &built.manifest.artifacts["compile"];
    let imported = &import.manifest.artifacts["compile"];
    assert_eq!(produced.key, imported.key);
    assert_eq!(produced.digest, imported.digest);
    assert_ne!(produced.id, imported.id);
}

#[test]
fn a_wrong_digest_publishes_no_manifest() {
    let (dir, project) = fixture();
    let (path, _) = external(dir.path(), "elsewhere");
    let wrong = hex::encode(Sha256::digest("expected"));
    assert!(project.import("compile", &path, &wrong, None).is_err());
    assert!(!dir.path().join(".gihon/manifests").exists());
    assert_eq!(
        fs::read_dir(dir.path().join(".gihon/objects"))
            .unwrap()
            .count(),
        0
    );
}

#[cfg(unix)]
#[test]
fn dependencies_must_be_reusable_and_only_the_closure_is_returned() {
    let (dir, project) = fixture();
    let root = dir.path();
    let (path, digest) = external(root, "packaged");
    assert!(project.import("package", &path, &digest, None).is_err());

    let base = project.build(None).unwrap();
    fs::remove_file(root.join("calls")).unwrap();
    // Outside the closure, so its missing input must not matter.
    fs::remove_file(root.join("unrelated")).unwrap();
    fs::write(root.join("BUILD.json"), "next").unwrap();
    let import = project
        .import("package", &path, &digest, Some(&base.digest))
        .unwrap();
    let artifacts = &import.manifest.artifacts;
    assert_eq!(artifacts.keys().collect::<Vec<_>>(), ["compile", "package"]);
    assert_eq!(
        artifacts["compile"].id,
        base.manifest.artifacts["compile"].id
    );
    assert_eq!(
        artifacts["package"].dependencies["compile"],
        artifacts["compile"].id
    );
    project
        .recover(&import.digest, "package", root.join("recovered"))
        .unwrap();

    fs::write(root.join("source"), "changed").unwrap();
    assert!(
        project
            .import("package", &path, &digest, Some(&base.digest))
            .is_err()
    );
    assert!(!root.join("calls").exists());
}

#[test]
fn cli_import_binds_the_complete_named_group() {
    let (dir, _) = fixture();
    let root = dir.path();
    fs::write(
        root.join("Gihon.toml"),
        CONFIG.replace(
            "[products.compile]",
            "[products.compile]\noutputs = [\"b\", \"a\"]",
        ),
    )
    .unwrap();
    let group = root.join("group");
    fs::create_dir(&group).unwrap();
    fs::write(group.join("a"), b"one").unwrap();
    fs::write(group.join("b"), b"two").unwrap();
    let json = format!(
        r#"{{"a":"{:x}","b":"{:x}"}}"#,
        Sha256::digest(b"one"),
        Sha256::digest(b"two")
    );
    let expected = hex::encode(Sha256::digest(json));
    let import = || {
        std::process::Command::new(env!("CARGO_BIN_EXE_gihon"))
            .current_dir(root)
            .args([
                "import",
                "--product",
                "compile",
                "--input",
                "group",
                "--expected",
                &expected,
            ])
            .output()
            .unwrap()
    };
    let output = import();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let build: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        build["manifest"]["artifacts"]["compile"]["digest"],
        expected
    );
    fs::write(group.join("b"), b"changed").unwrap();
    assert!(!import().status.success());
    assert_eq!(
        fs::read_dir(root.join(".gihon/objects")).unwrap().count(),
        2
    );
    assert!(!root.join("calls").exists());
}

#[cfg(unix)]
#[test]
fn an_old_digest_does_not_prove_current_inputs() {
    let (dir, project) = fixture();
    let before = project.plan(None).unwrap();
    let (path, digest) = external(dir.path(), "old bytes");
    fs::write(dir.path().join("source"), "new source").unwrap();
    let old_key = &before.products["compile"].key;
    assert!(
        project
            .import_with_key(
                "compile",
                &path,
                &digest,
                Some(old_key),
                &Default::default(),
                None
            )
            .is_err()
    );
    assert!(!dir.path().join(".gihon/objects").exists());
    let receipt = project.import("compile", &path, &digest, None).unwrap();
    let plan = project.plan(Some(&receipt.digest)).unwrap();
    assert_eq!(
        plan.products["compile"].reasons,
        [gihon::Reason::UnverifiedImport]
    );
    let build = project.build(Some(&receipt.digest)).unwrap();
    assert!(build.built.iter().any(|p| p == "compile"));
    assert_ne!(build.manifest.artifacts["compile"].digest, digest);
}

#[test]
fn identical_recipes_cannot_substitute_different_dependency_bytes() {
    let (dir, project) = fixture();
    let root = dir.path();
    let plan = project.plan(None).unwrap();
    let key = &plan.products["compile"].key;
    let dependency = |bytes| {
        let (path, digest) = external(root, bytes);
        project
            .import_with_key(
                "compile",
                &path,
                &digest,
                Some(key),
                &Default::default(),
                None,
            )
            .unwrap()
    };
    let original = dependency("first");
    let replacement = dependency("second");
    let first = &original.manifest.artifacts["compile"];
    let second = &replacement.manifest.artifacts["compile"];
    assert_eq!(first.key, second.key);
    assert_ne!(first.digest, second.digest);
    let (_, digest) = external(root, "first-package");
    let evidence = format!("compile={}", first.id);
    let import = |base: &str, ids: &[&str]| {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_gihon"));
        cmd.current_dir(root).args([
            "import",
            "--product",
            "package",
            "--input",
            "external",
            "--expected",
            &digest,
            "--expected-key",
            &plan.products["package"].key,
            "--base",
            base,
        ]);
        for pair in ids {
            cmd.args(["--expected-dependency", pair]);
        }
        cmd.output().unwrap()
    };
    assert!(!import(&replacement.digest, &[&evidence]).status.success());
    assert!(!import(&original.digest, &[]).status.success());
    assert!(
        !import(&original.digest, &[&evidence, &evidence])
            .status
            .success()
    );
    assert!(!root.join(".gihon/objects").join(&digest).exists());
    let result = import(&original.digest, &[&evidence]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}
