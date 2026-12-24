#![cfg(unix)]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use gihon::{Project, Store};
use serde_json::Value;
use tempfile::TempDir;

/// A single file, then an output group, then another single file, in the order
/// recovery visits them.
const CONFIG: &str = r#"
project = "demo"
[products.archive]
dependencies = ["compile"]
command = ["sh", "-c", 'cat "$GIHON_DEP_compile/lib" "$GIHON_DEP_compile/meta.json" > "$GIHON_OUTPUT"']
toolchain = "cat-1"
target = "portable"
[products.compile]
generated = ["source"]
outputs = ["meta.json", "lib"]
command = ["sh", "-c", 'cat source > "$GIHON_OUTPUT/lib"; printf meta > "$GIHON_OUTPUT/meta.json"']
toolchain = "compiler-1"
target = "host"
[products.notes]
generated = ["source"]
command = ["sh", "-c", 'printf notes > "$GIHON_OUTPUT"']
toolchain = "printf-1"
target = "portable"
"#;

struct Fixture {
    dir: TempDir,
    project: Project,
    pin: String,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("source"), "payload").unwrap();
    let file = dir.path().join("Gihon.toml");
    fs::write(&file, CONFIG).unwrap();
    let project = Project::open(file).unwrap();
    let pin = project.build(None).unwrap().digest;
    Fixture { dir, project, pin }
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Run `recover` against the checkout, or with `--project` from an unrelated
/// directory that has only the store.
fn recover(fixture: &Fixture, offline: Option<&Path>, products: &[&str], output: &Path) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gihon"));
    command.current_dir(offline.unwrap_or(fixture.dir.path()));
    command.args(["recover", "--manifest", &fixture.pin]);
    if offline.is_some() {
        command.args(["--project", "demo", "--store"]);
        command.arg(fixture.dir.path().join(".gihon"));
    }
    for product in products {
        command.args(["--product", product]);
    }
    command.arg("--output").arg(output).output().unwrap()
}

fn json(output: Output) -> Value {
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn cli_recovers_groups_and_singles_with_and_without_a_checkout() {
    let fixture = fixture();
    let elsewhere = tempfile::tempdir().unwrap();
    for offline in [None, Some(elsewhere.path())] {
        let out = tempfile::tempdir().unwrap();
        let many = out.path().join("many");
        let map = json(recover(&fixture, offline, &["compile", "archive"], &many));
        let keys: Vec<_> = map.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["archive", "compile"]);
        assert_eq!(entries(&many), ["archive", "compile"]);
        assert_eq!(entries(&many.join("compile")), ["lib", "meta.json"]);
        assert_eq!(fs::read(many.join("compile/lib")).unwrap(), b"payload");
        assert_eq!(fs::read(many.join("compile/meta.json")).unwrap(), b"meta");
        assert_eq!(fs::read(many.join("archive")).unwrap(), b"payloadmeta");

        // One product keeps its artifact result and unwrapped output.
        let single = out.path().join("single");
        let artifact = json(recover(&fixture, offline, &["archive"], &single));
        assert_eq!(artifact, map["archive"]);
        assert_eq!(fs::read(&single).unwrap(), b"payloadmeta");
        let group = out.path().join("group");
        let artifact = json(recover(&fixture, offline, &["compile"], &group));
        assert_eq!(artifact, map["compile"]);
        assert_eq!(entries(&group), ["lib", "meta.json"]);

        for products in [["archive", "archive"], ["archive", "absent"]] {
            let output = out.path().join("rejected");
            assert!(
                !recover(&fixture, offline, &products, &output)
                    .status
                    .success(),
                "accepted {products:?}"
            );
        }
        assert_eq!(entries(out.path()), ["group", "many", "single"]);
    }
}

#[test]
fn invalid_requests_and_existing_paths_change_nothing() {
    let fixture = fixture();
    let store = Store::new(fixture.dir.path().join(".gihon"));
    let out = tempfile::tempdir().unwrap();
    let recover = |products: &[&str], name: &str| {
        let products: Vec<_> = products.iter().map(|p| p.to_string()).collect();
        store.recover_many("demo", &fixture.pin, &products, out.path().join(name))
    };

    for products in [
        &[] as &[&str],
        &[""],
        &[".."],
        &["../escape"],
        &["compile/lib"],
        &["/tmp"],
        &["ARCHIVE"],
        &["archive", "archive"],
        &["archive", "absent"],
    ] {
        assert!(recover(products, "new").is_err(), "accepted {products:?}");
    }
    assert!(entries(out.path()).is_empty());

    fs::create_dir(out.path().join("empty")).unwrap();
    fs::write(out.path().join("file"), "kept").unwrap();
    std::os::unix::fs::symlink("target", out.path().join("link")).unwrap();
    for name in ["empty", "file", "link"] {
        assert!(recover(&["archive"], name).is_err(), "replaced {name}");
    }
    assert_eq!(entries(out.path()), ["empty", "file", "link"]);
    assert!(entries(&out.path().join("empty")).is_empty());
    assert_eq!(fs::read(out.path().join("file")).unwrap(), b"kept");
    assert_eq!(
        fs::read_link(out.path().join("link")).unwrap(),
        Path::new("target")
    );
}

#[test]
fn late_corruption_publishes_nothing() {
    let fixture = fixture();
    let root = fixture.dir.path();
    let manifest = Store::new(root.join(".gihon"))
        .manifest("demo", &fixture.pin)
        .unwrap();
    let out = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    // The last member of a group, then the last single file, after earlier
    // products have already been staged.
    for member in [
        &manifest.artifacts["compile"].outputs["meta.json"],
        &manifest.artifacts["notes"].digest,
    ] {
        let object = root.join(".gihon/objects").join(member);
        let original = fs::read(&object).unwrap();
        fs::write(&object, "corrupt").unwrap();
        for offline in [None, Some(elsewhere.path())] {
            let result = recover(
                &fixture,
                offline,
                &["archive", "compile", "notes"],
                &out.path().join("new"),
            );
            assert!(!result.status.success(), "{result:?}");
            assert!(entries(out.path()).is_empty());
        }
        fs::write(&object, original).unwrap();
    }
    assert!(fixture.project.plan(Some(&fixture.pin)).is_ok());
}
