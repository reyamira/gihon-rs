//! One pinned plan, several runners with their own stores, one verified fan-in.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;
use sha2::{Digest, Sha256};

/// `host` is deliberately undeclared: a runner that differs there produces other
/// bytes for the same input key.
const CONFIG: &str = r#"
project = "demo"

[products.lib]
generated = ["lib.src"]
command = ["sh", "-c", 'cat lib.src host > "$GIHON_OUTPUT" # hunter2']
toolchain = "cat-1"
target = "portable"

[products.check]
dependencies = ["lib"]
requires = ["gpu"]
verify = { policy = "policy-1", baseline = "baseline-1" }
command = ["sh", "-c", 'test -s "$GIHON_DEP_lib"']
toolchain = "sh-1"
target = "gpu"

[products.package]
dependencies = ["lib"]
commit_bound = true
command = ["sh", "-c", 'printf "%s " "$GIHON_COMMIT" | cat - "$GIHON_DEP_lib" > "$GIHON_OUTPUT"']
toolchain = "cat-1"
target = "portable"
"#;

const FIRST: &str = "1111111111111111111111111111111111111111";
const SECOND: &str = "2222222222222222222222222222222222222222";

fn checkout(root: &Path, name: &str, host: &str) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir(&dir).unwrap();
    for (file, contents) in [("Gihon.toml", CONFIG), ("lib.src", "lib\n"), ("host", host)] {
        fs::write(dir.join(file), contents).unwrap();
    }
    dir
}

fn run(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_gihon"))
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

fn gihon(dir: &Path, args: &[&str]) -> Value {
    let output = run(dir, args);
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn rejected(dir: &Path, args: &[&str], reason: &str) {
    let output = run(dir, args);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{args:?} succeeded");
    assert!(stderr.contains(reason), "{args:?}: {stderr}");
}

fn digest(value: &Value) -> String {
    value["digest"].as_str().unwrap().to_owned()
}

fn products(value: &Value) -> Vec<&str> {
    value["manifest"]["artifacts"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect()
}

fn schedule(coordinator: &Path, commit: &str, file: &str) -> String {
    digest(&gihon(
        coordinator,
        &["--commit", commit, "schedule", "--output", file],
    ))
}

/// Run part of a plan and deliver the result to the coordinator's store.
fn produce(
    runner: &Path,
    coordinator: &Path,
    commit: &str,
    (file, pin): (&str, &str),
    selection: &[&str],
) -> Value {
    let plan = coordinator.join(file);
    let mut args = vec![
        "--commit",
        commit,
        "run",
        "--plan",
        plan.to_str().unwrap(),
        "--pin",
        pin,
    ];
    args.extend(selection);
    let result = gihon(runner, &args);
    let manifest = digest(&result);
    let staging = tempfile::tempdir().unwrap();
    let bundle = staging.path().join("bundle");
    let bundle = bundle.to_str().unwrap();
    let selected: Vec<_> = products(&result)
        .into_iter()
        .flat_map(|name| ["--product", name])
        .collect();
    let mut export = vec!["export", "--project", "demo", "--manifest", &manifest];
    export.extend(&selected);
    export.extend(["--output", bundle]);
    let exported = digest(&gihon(runner, &export));
    let mut receive = vec!["receive", "--project", "demo", "--manifest", &exported];
    receive.extend(&selected);
    receive.extend(["--input", bundle]);
    gihon(coordinator, &receive);
    result
}

fn fan_in<'a>(
    commit: &'a str,
    (file, pin): (&'a str, &'a str),
    manifests: &[&'a str],
    selection: &[&'a str],
) -> Vec<&'a str> {
    let mut args = vec!["--commit", commit, "fan-in", "--plan", file, "--pin", pin];
    args.extend(manifests.iter().flat_map(|&pin| ["--manifest", pin]));
    args.extend(selection);
    args
}

#[test]
fn results_from_several_runners_combine_into_the_planned_closure() {
    let dir = tempfile::tempdir().unwrap();
    let coordinator = checkout(dir.path(), "coordinator", "");
    let pin = schedule(&coordinator, FIRST, "plan.json");
    let plan = ("plan.json", pin.as_str());

    // The plan is pinned by its bytes, tells nothing about commands and is
    // never overwritten.
    let bytes = fs::read(coordinator.join("plan.json")).unwrap();
    assert_eq!(hex::encode(Sha256::digest(&bytes)), pin);
    let text = String::from_utf8(bytes).unwrap();
    assert!(
        !text.contains("hunter2") && !text.contains("GIHON_"),
        "{text}"
    );
    rejected(
        &coordinator,
        &["--commit", FIRST, "schedule", "--output", "plan.json"],
        "plan.json",
    );

    let first = checkout(dir.path(), "first", "");
    let second = checkout(dir.path(), "second", "");
    let package = produce(&first, &coordinator, FIRST, plan, &["--product", "package"]);
    let check = produce(
        &second,
        &coordinator,
        FIRST,
        plan,
        &["--product", "check", "--capability", "gpu"],
    );
    let (package, check) = (digest(&package), digest(&check));

    let combined = gihon(&coordinator, &fan_in(FIRST, plan, &[&package, &check], &[]));
    assert_eq!(products(&combined), ["check", "lib", "package"]);
    let combined = digest(&combined);
    gihon(
        &coordinator,
        &[
            "recover",
            "--manifest",
            &combined,
            "--product",
            "package",
            "--output",
            "released",
        ],
    );
    assert_eq!(
        fs::read_to_string(coordinator.join("released")).unwrap(),
        format!("{FIRST} lib\n")
    );

    rejected(
        &coordinator,
        &fan_in(FIRST, plan, &[&package], &[]),
        "no manifest provides check",
    );
    let partial = gihon(
        &coordinator,
        &fan_in(FIRST, plan, &[&package], &["--product", "package"]),
    );
    assert_eq!(products(&partial), ["lib", "package"]);

    // A manifest built outside any plan is not bound to the declaration.
    let unbound = digest(&gihon(&coordinator, &["build", "--product", "lib"]));
    rejected(
        &coordinator,
        &fan_in(FIRST, plan, &[&unbound], &["--product", "lib"]),
        "not bound",
    );
    let expected = hex::encode(Sha256::digest("lib\n"));
    let imported = digest(&gihon(
        &coordinator,
        &[
            "import",
            "--product",
            "lib",
            "--input",
            "lib.src",
            "--expected",
            &expected,
        ],
    ));
    rejected(
        &coordinator,
        &fan_in(
            FIRST,
            plan,
            &[&package, &imported],
            &["--product", "package"],
        ),
        "imported",
    );

    let other = checkout(dir.path(), "other", "other host\n");
    let other = digest(&produce(
        &other,
        &coordinator,
        FIRST,
        plan,
        &["--product", "lib"],
    ));
    rejected(
        &coordinator,
        &fan_in(FIRST, plan, &[&package, &check, &other], &[]),
        "conflicting artifacts for lib",
    );
}

#[test]
fn a_new_plan_keeps_only_results_its_changes_do_not_affect() {
    let dir = tempfile::tempdir().unwrap();
    let coordinator = checkout(dir.path(), "coordinator", "");
    let runner = checkout(dir.path(), "runner", "");
    let old_pin = schedule(&coordinator, FIRST, "old.json");
    let old_plan = ("old.json", old_pin.as_str());
    let old = digest(&produce(
        &runner,
        &coordinator,
        FIRST,
        old_plan,
        &["--capability", "gpu"],
    ));

    let new_pin = schedule(&coordinator, SECOND, "new.json");
    let new_plan = ("new.json", new_pin.as_str());
    let scheduled = gihon(
        &coordinator,
        &[
            "--commit",
            SECOND,
            "schedule",
            "--output",
            "reuse.json",
            "--base",
            &old,
        ],
    );
    assert_eq!(digest(&scheduled), new_pin);
    assert_eq!(scheduled["reusable"], serde_json::json!(["lib", "check"]));
    rejected(
        &coordinator,
        &fan_in(SECOND, new_plan, &[&old], &[]),
        "no current artifact for package",
    );
    rejected(
        &coordinator,
        &fan_in(SECOND, old_plan, &[&old], &[]),
        "another commit",
    );
    let package = produce(
        &runner,
        &coordinator,
        SECOND,
        new_plan,
        &["--product", "package"],
    );
    let id = package["manifest"]["artifacts"]["package"]["id"].clone();
    let package = digest(&package);
    let combined = gihon(
        &coordinator,
        &fan_in(SECOND, new_plan, &[&old, &package], &[]),
    );
    assert_eq!(products(&combined), ["check", "lib", "package"]);
    assert_eq!(combined["manifest"]["artifacts"]["package"]["id"], id);

    // An existing but corrupted object is not equivalent to a cache miss.
    let object = coordinator.join(".gihon/objects").join(
        combined["manifest"]["artifacts"]["check"]["digest"]
            .as_str()
            .unwrap(),
    );
    fs::write(object, "corrupt").unwrap();
    rejected(
        &coordinator,
        &[
            "--commit", SECOND, "schedule", "--output", "bad.json", "--base", &old,
        ],
        "digest mismatch",
    );
    assert!(!coordinator.join("bad.json").exists());

    fs::write(coordinator.join("lib.src"), "changed\n").unwrap();
    rejected(
        &coordinator,
        &fan_in(SECOND, new_plan, &[&old, &package], &[]),
        "differ",
    );

    let mut tampered = fs::read(coordinator.join("new.json")).unwrap();
    tampered.push(b' ');
    fs::write(coordinator.join("new.json"), tampered).unwrap();
    rejected(
        &coordinator,
        &fan_in(SECOND, new_plan, &[&old, &package], &[]),
        "plan digest mismatch",
    );
}
