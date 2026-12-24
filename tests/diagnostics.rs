//! CLI contract for `build --diagnostics`: measured, explanatory and identity-neutral.

#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::Command;

use serde_json::{Value, json};
use tempfile::TempDir;

const GIHON: &str = env!("CARGO_BIN_EXE_gihon");
/// Every producer sleeps this long, a lower bound on its measured time.
const PRODUCER_NS: u64 = 50_000_000;

/// `app` consumes `lib`; `docs` is independent.
fn fixture() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let mut config = String::from("project = \"demo\"\n");
    for (name, dependencies, script) in [
        ("lib", "[]", "cat lib.in"),
        ("app", "[\"lib\"]", "cat app.in \"$GIHON_DEP_lib\""),
        ("docs", "[]", "cat docs.in"),
    ] {
        let script = format!("sleep 0.05; {script} > \"$GIHON_OUTPUT\"");
        config.push_str(&format!(
            "[products.{name}]\ndependencies = {dependencies}\ngenerated = [\"{name}.in\"]\n\
             command = {:?}\ntoolchain = \"sh\"\ntarget = \"host\"\n",
            ["sh", "-c", &script]
        ));
        fs::write(dir.path().join(format!("{name}.in")), name).unwrap();
    }
    fs::write(dir.path().join("Gihon.toml"), config).unwrap();
    dir
}

fn build(root: &Path, args: &[&str]) -> Value {
    let output = Command::new("timeout")
        .args(["60", GIHON, "build"])
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

/// Removes and returns the run's diagnostics, leaving the ordinary build result.
fn take_diagnostics(result: &mut Value) -> Value {
    result
        .as_object_mut()
        .unwrap()
        .remove("diagnostics")
        .expect("diagnostics")
}

/// Checks one product's decision and that only executed producers have a time.
fn assert_product(diagnostics: &Value, name: &str, action: &str, reasons: Value) {
    let product = &diagnostics["products"][name];
    assert_eq!(product["action"], action, "{name}");
    assert_eq!(product["reasons"], reasons, "{name}");
    let producer_ns = &product["producer_ns"];
    if action == "reuse" {
        assert_eq!(product.get("producer_ns"), Some(&Value::Null), "{name}");
    } else {
        assert!(producer_ns.as_u64().unwrap() >= PRODUCER_NS, "{name}");
        assert!(diagnostics["total_ns"].as_u64() >= producer_ns.as_u64());
    }
}

#[test]
fn diagnostics_explain_and_time_a_build_without_changing_it() {
    let dir = fixture();
    let root = dir.path();
    let plain = build(root, &[]);
    assert!(plain.get("diagnostics").is_none());

    let mut first = build(root, &["--diagnostics"]);
    let diagnostics = take_diagnostics(&mut first);
    assert_eq!(first, plain);
    assert_eq!(diagnostics["built_count"], 3);
    assert_eq!(diagnostics["reused_count"], 0);
    for name in ["lib", "app", "docs"] {
        assert_product(&diagnostics, name, "build", json!(["no_base"]));
    }
    // A serial build's total covers its producers one after another.
    assert!(diagnostics["total_ns"].as_u64().unwrap() >= 3 * PRODUCER_NS);

    let base = plain["digest"].as_str().unwrap();
    let mut reused = build(root, &["--diagnostics", "--base", base]);
    let diagnostics = take_diagnostics(&mut reused);
    assert_eq!(reused["digest"], plain["digest"]);
    assert_eq!(reused["manifest"], plain["manifest"]);
    assert_eq!(reused["built"], json!([]));
    assert_eq!(diagnostics["built_count"], 0);
    assert_eq!(diagnostics["reused_count"], 3);
    for name in ["lib", "app", "docs"] {
        assert_product(&diagnostics, name, "reuse", json!(["unchanged"]));
    }

    fs::write(root.join("lib.in"), "changed").unwrap();
    let mut changed = build(root, &["--diagnostics", "--base", base]);
    let diagnostics = take_diagnostics(&mut changed);
    assert_eq!(diagnostics["built_count"], 2);
    assert_eq!(diagnostics["reused_count"], 1);
    assert_product(&diagnostics, "lib", "build", json!(["inputs_changed"]));
    assert_product(
        &diagnostics,
        "app",
        "build",
        json!(["dependencies_changed"]),
    );
    assert_product(&diagnostics, "docs", "reuse", json!(["unchanged"]));
    assert_eq!(
        changed["manifest"]["artifacts"]["docs"],
        plain["manifest"]["artifacts"]["docs"]
    );
}
