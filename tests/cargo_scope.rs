//! `cargo_inputs` narrows a root package without hiding what it compiles.

use std::fs;
use std::path::Path;
use std::process::Command;

use gihon::Project;
#[cfg(unix)]
use gihon::{Action, Reason};
use tempfile::TempDir;

/// A package at the root of a mixed repository, with a module Cargo does not publish.
const FILES: [(&str, &str); 11] = [
    (".gitignore", ".gihon\ntarget\n"),
    (
        "Cargo.toml",
        r#"[package]
name = "app"
version = "0.1.0"
edition = "2021"
exclude = ["support"]

[dependencies]
dep = { path = "dep" }

[workspace]
"#,
    ),
    (
        "src/main.rs",
        r#"#[path = "../support/helper.rs"]
mod helper;
fn main() {
    println!("{}{}{}", helper::MESSAGE, include_str!("../assets/banner.txt"), dep::DATA);
}
"#,
    ),
    ("support/helper.rs", "pub const MESSAGE: &str = \"hi\";\n"),
    ("build.rs", "fn main() {}\n"),
    ("assets/banner.txt", "banner\n"),
    (
        "dep/Cargo.toml",
        "[package]\nname = \"dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    ),
    (
        "dep/src/lib.rs",
        "pub const DATA: &str = include_str!(\"../data.txt\");\n",
    ),
    ("dep/data.txt", "data\n"),
    ("Sources/App/main.swift", "print(\"app\")\n"),
    ("Package.swift", "// swift\n"),
];

const NARROWED: &str = r#"cargo_inputs = ["assets"]"#;

fn run(root: &Path, program: &str, args: &[&str]) {
    let status = Command::new(program)
        .args(args)
        .current_dir(root)
        .status()
        .unwrap();
    assert!(status.success(), "{program} {args:?}");
}

fn fixture(scope: &str) -> (TempDir, Project) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for (path, contents) in FILES {
        write(root, path, contents);
    }
    let config = format!(
        r#"project = "demo"
[products.app]
cargo = "Cargo.toml"
{scope}
toolchain = "rustc"
target = "host"
command = ["sh", "-c", 'echo built > "$GIHON_OUTPUT"']
"#
    );
    write(root, "Gihon.toml", &config);
    run(
        root,
        "cargo",
        &["generate-lockfile", "--offline", "--quiet"],
    );
    run(root, "git", &["init", "--quiet"]);
    run(root, "git", &["add", "--all"]);
    let project = Project::open(root.join("Gihon.toml")).unwrap();
    (dir, project)
}

fn write(root: &Path, path: &str, contents: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

fn append(root: &Path, path: &str) {
    let mut contents = fs::read_to_string(root.join(path)).unwrap();
    contents.push('\n');
    write(root, path, &contents);
}

fn inputs(project: &Project) -> String {
    let mut plan = project.plan(None).unwrap();
    plan.products.remove("app").unwrap().fingerprint.inputs
}

#[cfg(unix)]
#[test]
fn narrowing_skips_unrelated_files_but_not_real_inputs() {
    let (dir, project) = fixture(NARROWED);
    let root = dir.path();
    let report = project.inventory().unwrap();
    let omitted = &report.products["app"].omitted;
    assert!(omitted.contains("Sources/App/main.swift"));
    assert!(!omitted.contains("dep/data.txt"));
    assert!(!omitted.contains("assets/banner.txt"));
    let base = project.build(None).unwrap().digest;

    append(root, "Sources/App/main.swift");
    append(root, "Package.swift");
    write(root, "Sources/App/new.swift", "// untracked\n");
    let plan = project.plan(Some(&base)).unwrap();
    assert_eq!(plan.products["app"].action, Action::Reuse);
    assert_eq!(plan.products["app"].reasons, [Reason::Unchanged]);

    for path in [
        "src/main.rs",
        "support/helper.rs",
        "build.rs",
        "assets/banner.txt",
        "dep/data.txt",
        "Cargo.toml",
    ] {
        let before = inputs(&project);
        append(root, path);
        assert_ne!(inputs(&project), before, "{path}");
    }

    write(root, "support/new.rs", "// untracked\n");
    let error = format!("{:#}", project.plan(None).unwrap_err());
    assert!(
        error.contains("untracked file \"support/new.rs\""),
        "{error}"
    );
}

#[test]
fn membership_is_the_whole_package_directory_by_default() {
    let (dir, project) = fixture("");
    let before = inputs(&project);
    append(dir.path(), "Sources/App/main.swift");
    assert_ne!(inputs(&project), before);
}

#[test]
fn missing_boundary_fails() {
    let (_dir, project) = fixture(r#"cargo_inputs = ["assets", "resources"]"#);
    let error = format!("{:#}", project.plan(None).unwrap_err());
    assert!(error.contains("\"resources\""), "{error}");

    let (dir, project) = fixture(NARROWED);
    fs::remove_file(dir.path().join("assets/banner.txt")).unwrap();
    let error = format!("{:#}", project.plan(None).unwrap_err());
    assert!(error.contains("assets/banner.txt"), "{error}");
}
