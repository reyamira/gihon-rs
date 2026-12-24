#![cfg(unix)]

use std::{fs, os::unix::fs::symlink, path::Path, process::Command};

use gihon::{Project, Store};

fn config(dir: &Path, input: &str, isolation: &str) {
    fs::write(
        dir.join("Gihon.toml"),
        format!(
            r#"project = "example"
[products.copy]
generated = [{input:?}]
toolchain = "sh"
target = "local"
command = ["sh", "-c", 'cat data > "$GIHON_OUTPUT"']
{isolation}
"#
        ),
    )
    .unwrap();
}

#[test]
fn separate_checkout_preserves_keys_and_keeps_store_next_to_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let src = root.join("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("data"), "source").unwrap();
    fs::write(root.join("data"), "other").unwrap();
    config(root, "data", "");
    let built = Command::new(env!("CARGO_BIN_EXE_gihon"))
        .current_dir(root)
        .args(["--input-root", "src", "build"])
        .output()
        .unwrap();
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&built.stdout).unwrap();
    let pin = result["digest"].as_str().unwrap();
    assert!(!src.join(".gihon").exists());
    let open = || Project::open(root.join("Gihon.toml")).unwrap();
    open().recover(pin, "copy", root.join("output")).unwrap();
    assert_eq!(fs::read(root.join("output")).unwrap(), b"source");
    fs::write(root.join("data"), "source").unwrap();
    config(root, "data", "isolated = false");
    let ordinary = open().build(Some(pin)).unwrap();
    assert!(ordinary.built.is_empty());
    config(root, "data", "isolated = true");
    let isolated = open().build(Some(pin)).unwrap();
    assert_eq!(isolated.built, ["copy"]);
    assert!(
        open()
            .build(Some(&isolated.digest))
            .unwrap()
            .built
            .is_empty()
    );
    let store = Store::new(root.join(".gihon"));
    assert!(store.cleanup(true).unwrap().deleted.is_empty());
}

#[test]
fn invalid_roots_and_escaping_inputs_fail_before_production() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let src = root.join("src");
    fs::create_dir(&src).unwrap();
    fs::write(root.join("data"), "private").unwrap();
    symlink(root, src.join("escape")).unwrap();
    symlink(&src, root.join("alias")).unwrap();
    let open = || Project::open(root.join("Gihon.toml")).unwrap();
    config(root, "data", "");
    for path in ["missing", "data", "alias/"] {
        assert!(open().with_input_root(root.join(path)).is_err());
    }
    for path in [
        "../data",
        "escape/data",
        root.join("data").to_str().unwrap(),
    ] {
        config(root, path, "isolated = true");
        let result = Project::open(root.join("Gihon.toml"))
            .and_then(|p| p.with_input_root(&src))
            .and_then(|p| p.inventory());
        assert!(result.is_err(), "accepted {path}");
    }
}
