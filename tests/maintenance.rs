//! Cleanup must never remove anything a manifest or checkpoint still needs.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use gihon::{Build, Project, Store};
use sha2::{Digest, Sha256};

const CONFIG: &str = r#"
project = "PROJECT"
[products.lib]
generated = ["source"]
command = ["sh", "-c", 'cat source > "$GIHON_OUTPUT"']
toolchain = "cat-1"
target = "host"

[products.bundle]
dependencies = ["lib"]
outputs = ["code", "meta"]
command = ["sh", "-c", 'cp "$GIHON_DEP_lib" "$GIHON_OUTPUT/code"; cat source source > "$GIHON_OUTPUT/meta"']
toolchain = "cp-1"
target = "host"
"#;

fn sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn project(root: &Path, name: &str, config: &str, store: &Path) -> Project {
    fs::create_dir(root).unwrap();
    fs::write(root.join("source"), name).unwrap();
    let file = root.join("Gihon.toml");
    fs::write(&file, config.replace("PROJECT", name)).unwrap();
    Project::open(file).unwrap().with_store(Store::new(store))
}

/// Add an object nothing refers to, as an interrupted write would.
fn orphan(store: &Path, bytes: &[u8]) -> String {
    let digest = sha(bytes);
    fs::write(store.join("objects").join(&digest), bytes).unwrap();
    digest
}

fn manifest_path(store: &Path, build: &Build) -> PathBuf {
    store.join(format!("manifests/{}.json", build.digest))
}

/// The object of a group member that no single-file artifact shares.
fn member_path(store: &Path, build: &Build) -> PathBuf {
    store
        .join("objects")
        .join(&build.manifest.artifacts["bundle"].outputs["meta"])
}

/// Move `path` out of the way and leave a symlink to it.
fn displace(path: &Path, store: &Path) {
    let elsewhere = store.with_file_name("elsewhere");
    fs::rename(path, &elsewhere).unwrap();
    symlink(elsewhere, path).unwrap();
}

/// Every path below `root` with its bytes or link target.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            let contents = if kind.is_dir() {
                pending.push(path.clone());
                Vec::new()
            } else if kind.is_symlink() {
                let target = fs::read_link(&path).unwrap();
                target.into_os_string().into_encoded_bytes()
            } else {
                fs::read(&path).unwrap()
            };
            found.insert(path, contents);
        }
    }
    found
}

#[test]
fn only_orphans_are_removed_across_projects_groups_and_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let store = Store::new(&root);
    for name in ["one", "two"] {
        project(&dir.path().join(name), name, CONFIG, &root)
            .build(None)
            .unwrap();
    }
    // Only a checkpoint protects the product a failed build finished.
    let failing = CONFIG.replace("cp \"$GIHON_DEP_lib\"", "exit 1; cp \"$GIHON_DEP_lib\"");
    let three = project(&dir.path().join("three"), "three", &failing, &root);
    assert!(three.build(None).is_err());
    let orphan = orphan(&root, b"orphan");
    for leftover in ["manifests/.tmp1a2b3c", "objects/.tmp1a2b3c"] {
        fs::write(root.join(leftover), "keep").unwrap();
    }
    symlink(dir.path().join("one/source"), root.join("objects/link")).unwrap();
    let mut expected = snapshot(dir.path());

    let report = store.usage().unwrap();
    assert_eq!(
        (report.manifests, report.checkpoints, report.objects),
        (2, 5, 6)
    );
    assert_eq!((report.object_bytes, report.candidate_bytes), (29, 6));
    assert_eq!(report.candidates, [orphan.as_str()]);
    assert!(report.deleted.is_empty());
    assert_eq!(
        report.unknown,
        ["manifests/.tmp1a2b3c", "objects/.tmp1a2b3c", "objects/link"]
    );
    assert!(store.cleanup(false).unwrap().deleted.is_empty());
    assert_eq!(snapshot(dir.path()), expected);

    assert_eq!(store.cleanup(true).unwrap().deleted, [orphan.as_str()]);
    expected.remove(&root.join("objects").join(orphan));
    assert_eq!(snapshot(dir.path()), expected);
}

#[test]
fn damaged_or_unsafe_contents_fail_before_any_removal() {
    type Damage = fn(&Path, &Build);
    let cases: [(&str, Damage); 10] = [
        ("altered manifest", |store, build| {
            let path = manifest_path(store, build);
            let mut bytes = fs::read(&path).unwrap();
            bytes.push(b'\n');
            fs::write(path, bytes).unwrap();
        }),
        ("inconsistent manifest", |store, build| {
            let mut manifest = serde_json::to_value(&build.manifest).unwrap();
            manifest["artifacts"]["lib"]["id"] = "0".into();
            let bytes = serde_json::to_vec(&manifest).unwrap();
            let path = store.join(format!("manifests/{}.json", sha(&bytes)));
            fs::write(path, bytes).unwrap();
        }),
        ("altered checkpoint", |store, _| {
            let entry = fs::read_dir(store.join("checkpoints")).unwrap().next();
            fs::write(entry.unwrap().unwrap().path(), "{}").unwrap();
        }),
        ("renamed manifest", |store, build| {
            let renamed = store.join("manifests/previous.json");
            fs::rename(manifest_path(store, build), renamed).unwrap();
        }),
        ("symlinked manifest", |store, build| {
            displace(&manifest_path(store, build), store);
        }),
        ("missing group member", |store, build| {
            fs::remove_file(member_path(store, build)).unwrap();
        }),
        ("symlinked object", |store, build| {
            displace(&member_path(store, build), store);
        }),
        ("corrupt orphan", |store, _| {
            let path = store.join("objects").join(sha(b"orphan"));
            fs::write(path, "other").unwrap();
        }),
        ("directory at an object name", |store, _| {
            fs::create_dir(store.join("objects").join(sha(b"directory"))).unwrap();
        }),
        ("symlinked objects directory", |store, _| {
            displace(&store.join("objects"), store);
        }),
    ];
    for (case, damage) in cases {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("store");
        let build = project(&dir.path().join("demo"), "demo", CONFIG, &root)
            .build(None)
            .unwrap();
        orphan(&root, b"orphan");
        damage(&root, &build);
        let before = snapshot(dir.path());
        assert!(Store::new(&root).cleanup(true).is_err(), "{case}");
        assert_eq!(snapshot(dir.path()), before, "{case}");
    }
}

#[test]
fn removal_needs_a_real_directory_with_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    assert!(Store::new(&missing).usage().is_err());
    assert!(Store::new(&missing).cleanup(true).is_err());
    assert!(!missing.exists());

    // Nothing proves that objects without any manifest are a Gihon store's.
    let bare = dir.path().join("bare");
    fs::create_dir_all(bare.join("objects")).unwrap();
    let digest = orphan(&bare, b"orphan");
    let report = Store::new(&bare).usage().unwrap();
    assert_eq!(report.candidates, [digest.as_str()]);
    assert!(Store::new(&bare).cleanup(true).is_err());
    assert!(bare.join("objects").join(digest).exists());

    let real = dir.path().join("real");
    project(&dir.path().join("demo"), "demo", CONFIG, &real)
        .build(None)
        .unwrap();
    let digest = orphan(&real, b"orphan");
    let link = dir.path().join("link");
    symlink(&real, &link).unwrap();
    for alias in [link.join(""), link] {
        assert!(Store::new(alias).cleanup(true).is_err());
    }
    assert!(real.join("objects").join(&digest).exists());

    // Anything else in the root may make it somebody's directory.
    fs::write(real.join("notes"), "keep").unwrap();
    assert_eq!(Store::new(&real).usage().unwrap().unknown, ["notes"]);
    assert!(Store::new(&real).cleanup(true).is_err());
    assert!(real.join("objects").join(digest).exists());
}

#[test]
fn cleanup_is_refused_while_a_build_holds_the_store() {
    // The producer runs cleanup against the store of its own unfinished build.
    let config = r#"
project = "PROJECT"
[products.probe]
generated = ["source"]
command = ["sh", "-c", 'if "$0" --store ../store cleanup --apply 2> ../refusal; then exit 1; fi; cat source > "$GIHON_OUTPUT"', '@BIN@']
toolchain = "sh-1"
target = "host"
"#
    .replace("@BIN@", env!("CARGO_BIN_EXE_gihon"));
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let demo = project(&dir.path().join("demo"), "demo", &config, &root);
    fs::create_dir_all(root.join("objects")).unwrap();
    let orphan = orphan(&root, b"orphan");
    demo.build(None).unwrap();
    let refusal = fs::read_to_string(dir.path().join("refusal")).unwrap();
    assert!(refusal.contains("is busy"), "{refusal}");
    assert!(root.join("objects").join(&orphan).exists());
    // The lock ends with the build.
    let report = Store::new(&root).cleanup(true).unwrap();
    assert_eq!(report.deleted, [orphan]);
}

#[test]
fn cli_requires_all_requested_pins_and_defaults_to_preview() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let built = project(&dir.path().join("demo"), "demo", CONFIG, &root)
        .build(None)
        .unwrap();
    let digest = orphan(&root, b"orphan");
    let object = root.join("objects").join(&digest);
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_gihon"))
            .current_dir(dir.path())
            .args(["--store", "store"])
            .args(args)
            .output()
            .unwrap()
    };
    for args in [
        vec!["usage"],
        vec![
            "cleanup",
            "--manifest",
            &built.digest,
            "--checkpoint",
            &built.digest,
        ],
    ] {
        let output = run(&args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["candidates"][0], digest);
        assert!(object.exists());
    }
    for flag in ["--manifest", "--checkpoint"] {
        assert!(
            !run(&["cleanup", "--apply", flag, &sha(b"absent")])
                .status
                .success()
        );
        assert!(object.exists());
    }
    assert!(
        run(&[
            "cleanup",
            "--apply",
            "--manifest",
            &built.digest,
            "--checkpoint",
            &built.digest
        ])
        .status
        .success()
    );
    assert!(!object.exists());
}
