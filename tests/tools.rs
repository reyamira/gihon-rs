//! Opt-in tool and environment identity, through the CLI.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};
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
environment = ["FLAVOR"]
tools = { found = ["gihon-probe", "--key=SECRET_ARGUMENT"], direct = ["./bin/gihon-probe"] }

[products.package]
dependencies = ["compile"]
generated = ["source"]
command = ["sh", "-c", 'cat "$GIHON_DEP_compile" > "$GIHON_OUTPUT"']
toolchain = "cat-1"
target = "portable"
"#;

/// Its output stays the same when only `$EXTRA` in the script changes.
const PROBE: &str = "cat version; echo SECRET_OUTPUT >&2";

const SECRETS: [&str; 3] = ["SECRET_ARGUMENT", "SECRET_OUTPUT", "SECRET_VALUE"];

fn fixture() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for name in ["bin", "elsewhere"] {
        fs::create_dir(root.join(name)).unwrap();
    }
    fs::write(root.join("source"), "payload").unwrap();
    fs::write(root.join("version"), "1.0 SECRET_OUTPUT").unwrap();
    fs::write(root.join("Gihon.toml"), CONFIG).unwrap();
    script(root, PROBE);
    dir
}

/// Written by a child process: a write descriptor held by this one could be
/// inherited by a concurrent test's child and make the script "busy".
fn script(root: &Path, body: &str) {
    let status = Command::new("sh")
        .args([
            "-c",
            r#"printf '#!/bin/sh\n%s\n' "$1" > "$2" && chmod 755 "$2""#,
            "sh",
            body,
        ])
        .arg(root.join("bin/gihon-probe"))
        .status()
        .unwrap();
    assert!(status.success());
}

/// Runs outside the project root, with a PATH entry relative to that root.
fn gihon(root: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let path = format!("bin:{}", std::env::var("PATH").unwrap());
    Command::new(env!("CARGO_BIN_EXE_gihon"))
        .args(["--config", "../Gihon.toml"])
        .args(args)
        .current_dir(root.join("elsewhere"))
        .env("PATH", path)
        .env_remove("FLAVOR")
        .envs(envs.iter().copied())
        .output()
        .unwrap()
}

fn assert_no_secrets(bytes: &[u8]) {
    let text = String::from_utf8_lossy(bytes);
    for secret in SECRETS {
        assert!(!text.contains(secret), "leaked {secret}: {text}");
    }
}

fn success(output: Output) -> Value {
    assert_no_secrets(&output.stdout);
    assert_no_secrets(&output.stderr);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn build(root: &Path, envs: &[(&str, &str)]) -> String {
    let build = success(gihon(root, &["build"], envs));
    build["digest"].as_str().unwrap().to_owned()
}

fn plan(root: &Path, base: &str, envs: &[(&str, &str)]) -> Value {
    success(gihon(root, &["plan", "--base", base], envs))
}

fn assert_reasons(plan: &Value, compile: &str, package: &str) {
    assert_eq!(plan["products"]["compile"]["reasons"], json!([compile]));
    assert_eq!(plan["products"]["package"]["reasons"], json!([package]));
}

#[test]
fn changed_tools_invalidate_the_product_and_its_dependents() {
    let dir = fixture();
    let root = dir.path();
    let base = build(root, &[]);
    let unchanged = plan(root, &base, &[]);
    assert_eq!(unchanged, plan(root, &base, &[]));
    assert_reasons(&unchanged, "unchanged", "unchanged");
    let changed = || {
        assert_reasons(
            &plan(root, &base, &[]),
            "toolchain_changed",
            "dependencies_changed",
        );
    };

    // Same reported version, different executable.
    script(root, &format!("{PROBE}\n# rebuilt"));
    changed();
    script(root, PROBE);
    assert_reasons(&plan(root, &base, &[]), "unchanged", "unchanged");

    // Same executable, different reported version.
    fs::write(root.join("version"), "1.1").unwrap();
    changed();
    fs::write(root.join("version"), "1.0 SECRET_OUTPUT").unwrap();

    for (from, to) in [("SECRET_ARGUMENT", "other"), ("compiler-1", "compiler-2")] {
        fs::write(root.join("Gihon.toml"), CONFIG.replace(from, to)).unwrap();
        changed();
    }
}

#[test]
fn selected_environment_invalidates_without_exposing_values() {
    let dir = fixture();
    let root = dir.path();
    let secret = [("FLAVOR", "SECRET_VALUE")];
    let base = build(root, &secret);
    let same = [secret[0], ("UNSELECTED", "anything")];
    assert_reasons(&plan(root, &base, &same), "unchanged", "unchanged");
    let empty = plan(root, &base, &[("FLAVOR", "")]);
    assert_reasons(&empty, "settings_changed", "dependencies_changed");
    let unset = plan(root, &base, &[]);
    assert_reasons(&unset, "settings_changed", "dependencies_changed");
    assert_ne!(
        empty["products"]["compile"]["fingerprint"]["settings"],
        unset["products"]["compile"]["fingerprint"]["settings"]
    );
    for entry in fs::read_dir(root.join(".gihon/manifests")).unwrap() {
        assert_no_secrets(&fs::read(entry.unwrap().path()).unwrap());
    }
}

#[test]
fn unusable_tools_fail_before_producers_without_leaking() {
    let dir = fixture();
    let root = dir.path();
    let probe = root.join("bin/gihon-probe");
    let fails = || {
        for operation in ["plan", "build"] {
            let output = gihon(root, &[operation], &[("FLAVOR", "SECRET_VALUE")]);
            assert!(!output.status.success());
            assert_no_secrets(&output.stdout);
            assert_no_secrets(&output.stderr);
        }
        assert!(!root.join("calls").exists());
    };

    script(root, &format!("{PROBE}; cat version; exit 3"));
    fails();
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o644)).unwrap();
    fails();
    fs::remove_file(&probe).unwrap();
    fails();
}

#[test]
fn a_tool_changed_during_production_is_not_published() {
    let dir = fixture();
    let root = dir.path();
    // Producers start in the project root.
    let config = CONFIG.replace("echo compile", "echo : >> bin/gihon-probe; echo compile");
    fs::write(root.join("Gihon.toml"), config).unwrap();
    assert!(!gihon(root, &["build"], &[]).status.success());
    assert!(root.join("calls").exists());
    let manifests = fs::read_dir(root.join(".gihon/manifests"));
    assert_eq!(manifests.map_or(0, Iterator::count), 0);
}

#[test]
fn products_without_opt_ins_keep_their_identities() {
    let dir = fixture();
    let root = dir.path();
    let settings = hex::encode(Sha256::digest(br#"{"mode":"debug"}"#));
    let compile = |config: String| {
        fs::write(root.join("Gihon.toml"), config).unwrap();
        let plan = success(gihon(root, &["plan"], &[("FLAVOR", "SECRET_VALUE")]));
        plan["products"]["compile"]["fingerprint"].clone()
    };
    let without = |prefix: &str| -> String {
        CONFIG
            .lines()
            .filter(|line| !line.starts_with(prefix))
            .map(|line| format!("{line}\n"))
            .collect()
    };

    let tools_only = compile(without("environment"));
    assert_eq!(tools_only["settings"], settings.as_str());
    assert_ne!(tools_only["toolchain"], "compiler-1");

    let environment_only = compile(without("tools"));
    assert_eq!(environment_only["toolchain"], "compiler-1");
    assert_ne!(environment_only["settings"], settings.as_str());

    let neither = compile(without("tools").replace("environment = [\"FLAVOR\"]\n", ""));
    assert_eq!(neither["toolchain"], "compiler-1");
    assert_eq!(neither["settings"], settings.as_str());
}
