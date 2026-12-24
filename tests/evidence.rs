//! CLI contract for trusted checks and commit-bound packages.

#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

/// `lint` checks what `lib` built; `package` ships it for one commit. The
/// untracked `nonce` makes `lib` produce other bytes for the same key.
const CONFIG: &str = r#"
project = "demo"
[products.lib]
generated = ["source"]
command = ["sh", "-c", 'echo lib >> calls; cat source > "$GIHON_OUTPUT"; test ! -e nonce || cat nonce >> "$GIHON_OUTPUT"']
toolchain = "sh"
target = "host"
[products.lint]
dependencies = ["lib"]
generated = ["check.sh"]
command = ["sh", "check.sh"]
toolchain = "sh"
target = "host"
[products.lint.verify]
policy = "strict-1"
baseline = "release-7"
[products.package]
dependencies = ["lib", "lint"]
commit_bound = true
command = ["sh", "-c", 'echo package >> calls; test ! -e fail_package || exit 9; { cat "$GIHON_DEP_lib"; printf %s "$GIHON_COMMIT"; } > "$GIHON_OUTPUT"']
toolchain = "sh"
target = "host"
"#;

const CHECK: &str = r#"
set -eu
echo lint >> calls
test -z "${GIHON_COMMIT+set}"
test "$GIHON_POLICY" = strict-1
test "$GIHON_BASELINE" = release-7
grep -q payload "$GIHON_DEP_lib"
if [ -e interrupt ]; then kill -KILL $$; fi
if [ -e write_output ]; then echo log > "$GIHON_OUTPUT"; fi
test ! -e fail_lint
"#;

fn commit_a() -> String {
    "a1".repeat(20)
}

fn commit_b() -> String {
    "0f".repeat(32)
}

fn fixture() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("Gihon.toml"), CONFIG).unwrap();
    fs::write(dir.path().join("check.sh"), CHECK).unwrap();
    fs::write(dir.path().join("source"), "payload\n").unwrap();
    dir
}

fn gihon(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_gihon"))
        .args(args)
        .current_dir(root)
        .env_remove("GIHON_COMMIT")
        .output()
        .unwrap()
}

fn success(root: &Path, args: &[&str]) -> Value {
    let output = gihon(root, args);
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

/// The stderr of an invocation that must fail.
fn failure(root: &Path, args: &[&str]) -> String {
    let output = gihon(root, args);
    assert!(!output.status.success(), "{args:?} succeeded");
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Producers started since the previous call, in order.
fn take_calls(root: &Path) -> Vec<String> {
    let path = root.join("calls");
    let calls = fs::read_to_string(&path).unwrap_or_default();
    let _ = fs::remove_file(path);
    calls.lines().map(str::to_owned).collect()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn sha(bytes: impl AsRef<[u8]>) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn recover(root: &Path, pin: &str, product: &str, name: &str) -> Vec<u8> {
    success(
        root,
        &[
            "recover",
            "--manifest",
            pin,
            "--product",
            product,
            "--output",
            name,
        ],
    );
    fs::read(root.join(name)).unwrap()
}

/// The checkpoint named last on a failed build's error chain.
fn checkpoint(stderr: &str) -> &str {
    let (_, rest) = stderr.split_once("checkpoint: ").expect("no checkpoint");
    &rest[..64]
}

#[test]
fn a_check_records_a_receipt_bound_to_what_it_verified() {
    let dir = fixture();
    let root = dir.path();
    let commit = commit_a();
    let build = success(root, &["build", "--commit", &commit]);
    let pin = text(&build["digest"]);
    let artifacts = &build["manifest"]["artifacts"];

    let receipt: Value = serde_json::from_slice(&recover(root, pin, "lint", "receipt")).unwrap();
    assert_eq!(
        receipt,
        json!({
            "kind": "gihon.verification",
            "schema": 1,
            "key": artifacts["lint"]["key"],
            "verification": {
                "policy": sha("strict-1"),
                "baseline": sha("release-7"),
                "platform": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            },
            "dependencies": { "lib": artifacts["lib"]["id"] },
        })
    );
    assert_eq!(
        recover(root, pin, "package", "shipped"),
        format!("payload\n{commit}").as_bytes()
    );
}

#[test]
fn a_new_commit_repackages_without_repeating_checks() {
    let dir = fixture();
    let root = dir.path();
    let first = success(root, &["build", "--commit", &commit_a()]);
    let pin = text(&first["digest"]);
    take_calls(root);

    let next = commit_b();
    let plan = success(root, &["plan", "--base", pin, "--commit", &next]);
    assert_eq!(plan["products"]["lint"]["action"], "reuse");
    assert_eq!(
        plan["products"]["package"]["reasons"],
        json!(["commit_changed"])
    );
    let second = success(root, &["build", "--base", pin, "--commit", &next]);
    assert_eq!(second["built"], json!(["package"]));
    assert_eq!(take_calls(root), ["package"]);
    assert_eq!(
        second["manifest"]["artifacts"]["lint"],
        first["manifest"]["artifacts"]["lint"]
    );
    assert_eq!(
        recover(root, text(&second["digest"]), "package", "shipped"),
        format!("payload\n{next}").as_bytes()
    );
}

#[test]
fn a_commit_bound_package_needs_a_full_lowercase_commit() {
    let dir = fixture();
    let root = dir.path();
    failure(root, &["build"]);
    for commit in [
        "a1b2c3d",
        &"A1".repeat(20),
        &"g".repeat(40),
        &"a".repeat(41),
        &"a".repeat(63),
    ] {
        failure(root, &["build", "--commit", commit]);
    }
    assert!(take_calls(root).is_empty());
}

#[test]
fn a_changed_policy_or_baseline_repeats_the_check() {
    let dir = fixture();
    let root = dir.path();
    let commit = commit_a();
    let base = success(root, &["build", "--commit", &commit]);
    let pin = text(&base["digest"]);
    for (from, to, reason) in [
        ("strict-1", "strict-2", "policy_changed"),
        ("release-7", "release-8", "baseline_changed"),
    ] {
        let config = CONFIG.replace(from, to);
        fs::write(root.join("Gihon.toml"), config).unwrap();
        let plan = success(root, &["plan", "--base", pin, "--commit", &commit]);
        assert_eq!(plan["products"]["lib"]["action"], "reuse", "{to}");
        assert_eq!(plan["products"]["lint"]["reasons"], json!([reason]), "{to}");
        assert_eq!(plan["products"]["package"]["action"], "build", "{to}");
    }
}

#[test]
fn failed_or_interrupted_checks_leave_no_receipt_and_resume_reruns_them() {
    for marker in ["fail_lint", "interrupt", "write_output"] {
        let dir = fixture();
        let root = dir.path();
        let commit = commit_a();
        fs::write(root.join(marker), "").unwrap();
        let stderr = failure(root, &["build", "--commit", &commit]);
        assert_eq!(take_calls(root), ["lib", "lint"], "{marker}");
        fs::remove_file(root.join(marker)).unwrap();

        let resumed = success(
            root,
            &[
                "build",
                "--resume",
                checkpoint(&stderr),
                "--commit",
                &commit,
            ],
        );
        assert_eq!(resumed["built"], json!(["lint", "package"]), "{marker}");
    }
}

#[test]
fn resume_keeps_passed_checks_and_rejects_a_package_of_another_commit() {
    let dir = fixture();
    let root = dir.path();
    fs::write(root.join("fail_package"), "").unwrap();
    let stderr = failure(root, &["build", "--commit", &commit_a()]);
    let pin = checkpoint(&stderr);
    fs::remove_file(root.join("fail_package")).unwrap();
    take_calls(root);

    // Neither checkpointed product depends on the commit.
    let log = root.join("pins");
    let resumed = success(
        root,
        &[
            "build",
            "--resume",
            pin,
            "--commit",
            &commit_b(),
            "--checkpoint-log",
            log.to_str().unwrap(),
        ],
    );
    assert_eq!(resumed["built"], json!(["package"]));
    assert_eq!(take_calls(root), ["package"]);

    let complete: Value = serde_json::from_str(fs::read_to_string(log).unwrap().trim()).unwrap();
    failure(
        root,
        &[
            "build",
            "--resume",
            text(&complete["digest"]),
            "--commit",
            &commit_a(),
        ],
    );
    assert!(take_calls(root).is_empty());
}

#[test]
fn changed_dependency_bytes_repeat_the_check_under_the_same_key() {
    let dir = fixture();
    let root = dir.path();
    let commit = commit_a();
    let first = success(root, &["build", "--commit", &commit]);
    let old = &first["manifest"]["artifacts"];
    take_calls(root);
    fs::write(root.join("nonce"), "drift").unwrap();
    fs::remove_file(
        root.join(".gihon/objects")
            .join(text(&old["lib"]["digest"])),
    )
    .unwrap();

    let second = success(
        root,
        &[
            "build",
            "--base",
            text(&first["digest"]),
            "--commit",
            &commit,
        ],
    );
    let new = &second["manifest"]["artifacts"];
    assert_eq!(take_calls(root), ["lib", "lint", "package"]);
    assert_eq!(new["lint"]["key"], old["lint"]["key"]);
    assert_ne!(new["lib"]["id"], old["lib"]["id"]);
    assert_eq!(new["lint"]["dependencies"]["lib"], new["lib"]["id"]);
    assert_ne!(new["lint"]["digest"], old["lint"]["digest"]);
}

#[test]
fn a_manifest_cannot_claim_a_check_with_other_bytes() {
    let dir = fixture();
    let root = dir.path();
    let commit = commit_a();
    let build = success(root, &["build", "--commit", &commit]);
    let mut manifest = build["manifest"].clone();

    // Internally consistent IDs and pin, but `lint` is not its receipt.
    let artifacts = &mut manifest["artifacts"];
    let forged = artifacts["lib"]["digest"].clone();
    artifacts["lint"]["digest"] = forged;
    for name in ["lint", "package"] {
        if name == "package" {
            let id = artifacts["lint"]["id"].clone();
            artifacts["package"]["dependencies"]["lint"] = id;
        }
        let artifact = &artifacts[name];
        let id = json!([
            "gihon.artifact",
            1,
            artifact["key"],
            artifact["dependencies"],
            artifact["digest"]
        ]);
        artifacts[name]["id"] = sha(id.to_string()).into();
    }
    let bytes = manifest.to_string();
    let pin = sha(&bytes);
    fs::write(root.join(format!(".gihon/manifests/{pin}.json")), bytes).unwrap();

    let stderr = failure(
        root,
        &[
            "recover",
            "--manifest",
            &pin,
            "--product",
            "lint",
            "--output",
            "stolen",
        ],
    );
    assert!(stderr.contains("verification receipt"), "{stderr}");
    assert!(!root.join("stolen").exists());
}

#[test]
fn checks_and_packages_cannot_be_imported() {
    let dir = fixture();
    let root = dir.path();
    let commit = commit_a();
    let build = success(root, &["build", "--commit", &commit]);
    let pin = text(&build["digest"]);
    for product in ["lint", "package"] {
        let bytes = recover(root, pin, product, product);
        failure(
            root,
            &[
                "import",
                "--product",
                product,
                "--input",
                product,
                "--expected",
                &sha(bytes),
                "--base",
                pin,
                "--commit",
                &commit,
            ],
        );
    }
}

#[test]
fn products_without_checks_keep_their_identity_under_a_commit() {
    let dir = fixture();
    let root = dir.path();
    let build = success(root, &["build", "--product", "lib"]);
    let artifact = &build["manifest"]["artifacts"]["lib"];
    let mut fields: Vec<_> = artifact["fingerprint"]
        .as_object()
        .unwrap()
        .keys()
        .collect();
    fields.sort();
    assert_eq!(
        fields,
        ["command", "inputs", "settings", "target", "toolchain"]
    );

    let plan = success(
        root,
        &[
            "plan",
            "--product",
            "lib",
            "--base",
            text(&build["digest"]),
            "--commit",
            &commit_a(),
        ],
    );
    assert_eq!(plan["products"]["lib"]["action"], "reuse");
    assert_eq!(plan["products"]["lib"]["key"], artifact["key"]);
}
