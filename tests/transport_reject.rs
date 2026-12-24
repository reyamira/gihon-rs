//! A transfer either matches the caller's pin and selection exactly, or it
//! publishes no manifest and no output. It reveals only the selected closure.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::ops::Range;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

use gihon::{Project, Store};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

/// A grouped dependency and a single-file consumer (three distinct objects),
/// plus an unrelated product that a selection must not disclose.
const CONFIG: &str = r#"
project = "demo"
[products.compile]
generated = ["source"]
outputs = ["lib", "meta.json"]
command = ["sh", "-c", 'cat source > "$GIHON_OUTPUT/lib"; printf meta > "$GIHON_OUTPUT/meta.json"']
toolchain = "compiler-1"
target = "host"

[products.package]
dependencies = ["compile"]
command = ["sh", "-c", 'cat "$GIHON_DEP_compile/lib" "$GIHON_DEP_compile/meta.json" > "$GIHON_OUTPUT"']
toolchain = "cat-1"
target = "portable"

[products.unrelated]
generated = ["private"]
command = ["sh", "-c", 'cat private > "$GIHON_OUTPUT"']
toolchain = "cat-1"
target = "portable"
"#;

struct Fixture {
    dir: TempDir,
    project: Project,
    source: Store,
    /// The pin of the full build, which names every product.
    pin: String,
    /// The pin of the exported subset manifest, which `receive` requires.
    derived: String,
    /// A valid transfer of `package` and its dependency.
    bytes: Vec<u8>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("source"), "payload").unwrap();
        fs::write(root.join("private"), "confidential").unwrap();
        let file = root.join("Gihon.toml");
        fs::write(&file, CONFIG).unwrap();
        let project = Project::open(file).unwrap();
        let pin = project.build(None).unwrap().digest;
        let source = Store::new(root.join(".gihon"));
        let output = root.join("transfer");
        let derived = source
            .export("demo", &pin, &names(&["package"]), &output)
            .unwrap()
            .digest;
        let bytes = fs::read(output).unwrap();
        Self {
            dir,
            project,
            source,
            pin,
            derived,
            bytes,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Receive `bytes` into `store`, requiring rejection that leaves every
    /// manifest in that store as it was.
    fn reject_into(
        &self,
        store: &Path,
        bytes: &[u8],
        (project, pin, products): (&str, &str, &[&str]),
        case: &str,
    ) {
        let input = self.path("input");
        fs::write(&input, bytes).unwrap();
        let before = manifests(store);
        let result = Store::new(store).receive(project, pin, &names(products), &input);
        assert!(result.is_err(), "accepted {case}");
        assert_eq!(manifests(store), before, "published a manifest: {case}");
    }

    /// Reject into a new, empty store with the honest request.
    fn reject(&self, bytes: &[u8], case: &str) {
        let store = tempfile::tempdir().unwrap();
        self.reject_into(
            store.path(),
            bytes,
            ("demo", &self.derived, &["package"]),
            case,
        );
    }

    /// The control for every rejection: these bytes are acceptable to `store`.
    fn accept_into(&self, store: &Path) {
        let input = self.path("input");
        fs::write(&input, &self.bytes).unwrap();
        Store::new(store)
            .receive("demo", &self.derived, &names(&["package"]), &input)
            .unwrap();
    }
}

fn names(products: &[&str]) -> Vec<String> {
    products.iter().map(|name| name.to_string()).collect()
}

fn sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn manifests(store: &Path) -> BTreeMap<String, Vec<u8>> {
    let Ok(entries) = fs::read_dir(store.join("manifests")) else {
        return BTreeMap::new();
    };
    entries
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name().into_string().unwrap(),
                fs::read(entry.path()).unwrap(),
            )
        })
        .collect()
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Payload ranges of the length-prefixed frames after the magic: the subset
/// manifest, then the objects.
fn frames(bytes: &[u8]) -> Vec<Range<usize>> {
    let mut frames = Vec::new();
    let mut at = 8;
    while at < bytes.len() {
        let length = u64::from_be_bytes(bytes[at..at + 8].try_into().unwrap()) as usize;
        frames.push(at + 8..at + 8 + length);
        at += 8 + length;
    }
    assert_eq!(at, bytes.len(), "malformed control transfer");
    frames
}

/// Reassemble a transfer, so that edits keep the framing well formed.
fn encode(magic: &[u8], payloads: &[&[u8]]) -> Vec<u8> {
    let mut bytes = magic.to_vec();
    for payload in payloads {
        bytes.extend((payload.len() as u64).to_be_bytes());
        bytes.extend(*payload);
    }
    bytes
}

fn payloads(bytes: &[u8]) -> Vec<&[u8]> {
    frames(bytes).into_iter().map(|at| &bytes[at]).collect()
}

#[test]
fn damaged_truncated_or_extended_transfers_publish_nothing() {
    let fixture = Fixture::new();
    let bytes = &fixture.bytes;
    let frames = frames(bytes);
    assert_eq!(frames.len(), 4, "manifest and three objects");
    let control = tempfile::tempdir().unwrap();
    fixture.accept_into(control.path());

    let flip = |at: usize| {
        let mut damaged = bytes.clone();
        damaged[at] ^= 1;
        damaged
    };
    fixture.reject(&flip(0), "a wrong magic");
    for (index, frame) in frames.iter().enumerate() {
        fixture.reject(&flip(frame.start), &format!("damage in frame {index}"));
        fixture.reject(&flip(frame.start - 1), &format!("length of frame {index}"));
        let mut huge = bytes.clone();
        huge[frame.start - 8..frame.start].fill(0xff);
        fixture.reject(&huge, &format!("huge length of frame {index}"));
        for cut in [frame.start - 8, frame.start - 4, frame.start, frame.end - 1] {
            fixture.reject(&bytes[..cut], &format!("truncation at {cut}"));
        }
    }
    fixture.reject(&[], "an empty file");
    fixture.reject(&bytes[..4], "a partial magic");

    let magic = &bytes[..8];
    let parts = payloads(bytes);
    fixture.reject(&encode(magic, &parts[..3]), "a missing object");
    let mut swapped = parts.clone();
    swapped.swap(1, 2);
    fixture.reject(&encode(magic, &swapped), "objects out of order");
    let mut trailing = bytes.clone();
    trailing.push(0);
    fixture.reject(&trailing, "a trailing byte");
    let mut extra = parts.clone();
    extra.push(parts[3]);
    fixture.reject(&encode(magic, &extra), "an extra object frame");
}

#[test]
fn the_callers_pin_project_and_selection_are_binding() {
    let fixture = Fixture::new();
    let pin = fixture.pin.as_str();
    let derived = fixture.derived.as_str();
    fs::write(fixture.path("source"), "changed").unwrap();
    let other = fixture.project.build(None).unwrap().digest;
    let absent = "0".repeat(64);
    let traversal = format!("../manifests/{derived}");

    let store = tempfile::tempdir().unwrap();
    for request in [
        // The full build's pin does not name the transferred subset.
        ("demo", pin, &["package"][..]),
        ("demo", other.as_str(), &["package"]),
        ("demo", &absent, &["package"]),
        ("demo", &traversal, &["package"]),
        ("foreign", derived, &["package"]),
        ("demo", derived, &["unknown"]),
        ("demo", derived, &["package", "unknown"]),
        ("demo", derived, &["../package"]),
        // Valid products, but not the closure that the file carries.
        ("demo", derived, &["compile"]),
        ("demo", derived, &["package", "unrelated"]),
    ] {
        fixture.reject_into(
            store.path(),
            &fixture.bytes,
            request,
            &format!("{request:?}"),
        );
    }

    let out = fixture.path("out");
    fs::create_dir(&out).unwrap();
    for (project, pin, product) in [
        ("demo", absent.as_str(), "package"),
        ("demo", &traversal, "package"),
        ("foreign", pin, "package"),
        ("demo", pin, "unknown"),
        ("demo", pin, "../package"),
    ] {
        let result = fixture
            .source
            .export(project, pin, &names(&[product]), &out.join("transfer"));
        assert!(result.is_err(), "exported {project} {pin} {product}");
        assert!(entries(&out).is_empty());
    }
}

#[test]
fn a_transfer_discloses_only_the_selected_closure() {
    let fixture = Fixture::new();
    let parts = payloads(&fixture.bytes);
    assert_ne!(fixture.derived, fixture.pin);
    assert_eq!(sha(parts[0]), fixture.derived);
    let manifest: Value = serde_json::from_slice(parts[0]).unwrap();
    let artifacts: Vec<_> = manifest["artifacts"].as_object().unwrap().keys().collect();
    assert_eq!(artifacts, ["compile", "package"]);
    let mut objects: Vec<_> = parts[1..].to_vec();
    objects.sort();
    assert_eq!(objects, [&b"meta"[..], b"payload", b"payloadmeta"]);

    // The unrelated product's object is not needed to export the selection.
    fs::remove_file(fixture.path(".gihon/objects").join(sha(b"confidential"))).unwrap();
    let again = fixture.path("again");
    fixture
        .source
        .export("demo", &fixture.pin, &names(&["package"]), &again)
        .unwrap();
    assert_eq!(fs::read(again).unwrap(), fixture.bytes);
}

#[test]
fn export_needs_every_selected_object_and_never_replaces_a_path() {
    let fixture = Fixture::new();
    let out = fixture.path("out");
    fs::create_dir(&out).unwrap();
    let export = |name: &str| {
        fixture
            .source
            .export("demo", &fixture.pin, &names(&["package"]), &out.join(name))
    };

    fs::write(out.join("file"), "keep").unwrap();
    fs::create_dir(out.join("directory")).unwrap();
    symlink("nowhere", out.join("dangling")).unwrap();
    symlink("file", out.join("link")).unwrap();
    let before = entries(&out);
    for name in ["file", "directory", "dangling", "link"] {
        assert!(export(name).is_err(), "replaced {name}");
    }
    assert_eq!(entries(&out), before);
    assert_eq!(fs::read(out.join("file")).unwrap(), b"keep");
    assert!(entries(&out.join("directory")).is_empty());
    assert_eq!(fs::read_link(out.join("link")).unwrap(), Path::new("file"));

    // A dependency's member, which fails after the export has begun.
    let object = fixture.path(".gihon/objects").join(sha(b"meta"));
    fs::write(&object, "corrupt").unwrap();
    assert!(export("corrupt").is_err());
    fs::remove_file(object).unwrap();
    assert!(export("missing").is_err());
    assert_eq!(entries(&out), before);
}

#[test]
fn existing_entries_are_reused_only_when_they_verify() {
    let fixture = Fixture::new();
    let control = tempfile::tempdir().unwrap();
    fixture.accept_into(control.path());
    // Receiving again over identical objects and manifests is not a collision.
    fixture.accept_into(control.path());
    let request = ("demo", fixture.derived.as_str(), &["package"][..]);

    // The last object in digest order fails after the others were accepted.
    let last = frames(&fixture.bytes).pop().unwrap();
    let object = sha(&fixture.bytes[last.clone()]);
    for kind in ["corrupt", "directory", "symlink"] {
        let store = tempfile::tempdir().unwrap();
        let objects = store.path().join("objects");
        fs::create_dir(&objects).unwrap();
        let path = objects.join(&object);
        match kind {
            "corrupt" => fs::write(&path, "corrupt").unwrap(),
            "directory" => fs::create_dir(&path).unwrap(),
            _ => {
                let outside = store.path().join("outside");
                fs::write(&outside, &fixture.bytes[last.clone()]).unwrap();
                symlink(outside, &path).unwrap();
            }
        }
        fixture.reject_into(store.path(), &fixture.bytes, request, kind);
        if kind == "corrupt" {
            assert_eq!(fs::read(path).unwrap(), b"corrupt");
        }
    }

    let published = manifests(control.path());
    assert!(!published.is_empty());
    let store = tempfile::tempdir().unwrap();
    let dir = store.path().join("manifests");
    fs::create_dir(&dir).unwrap();
    for name in published.keys() {
        fs::write(dir.join(name), "corrupt").unwrap();
    }
    fixture.reject_into(store.path(), &fixture.bytes, request, "a corrupt manifest");

    for name in ["objects", "manifests"] {
        let store = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), store.path().join(name)).unwrap();
        fixture.reject_into(store.path(), &fixture.bytes, request, name);
        assert!(entries(outside.path()).is_empty(), "wrote through {name}");
    }
}

#[test]
fn a_pinned_manifest_cannot_name_unsafe_members() {
    let fixture = Fixture::new();
    let parts = payloads(&fixture.bytes);
    let original: Value = serde_json::from_slice(parts[0]).unwrap();
    let member = sha(b"payload");
    let identity = |value: &Value| sha(&serde_json::to_vec(value).unwrap());
    // A self-consistent `compile`-only manifest and transfer, under its own pin.
    let forge = |name: &str| {
        let mut manifest = original.clone();
        manifest["artifacts"]
            .as_object_mut()
            .unwrap()
            .remove("package");
        let artifact = &mut manifest["artifacts"]["compile"];
        let outputs = json!({ name: &member });
        artifact["digest"] = identity(&outputs).into();
        // The trailing flags are `imported` and `grouped`.
        artifact["id"] = identity(&json!([
            "gihon.artifact",
            1,
            artifact["key"],
            artifact["dependencies"],
            artifact["digest"],
            false,
            true
        ]))
        .into();
        artifact["outputs"] = outputs;
        let manifest =
            serde_json::to_vec(&serde_json::from_value::<gihon::Manifest>(manifest).unwrap())
                .unwrap();
        let pin = sha(&manifest);
        let bytes = encode(&fixture.bytes[..8], &[&manifest, b"payload"]);
        (pin, bytes)
    };

    for name in ["../escape", "/escape", "a/b", "..", ""] {
        let parent = tempfile::tempdir().unwrap();
        let store = parent.path().join("store");
        let (pin, bytes) = forge(name);
        fixture.reject_into(&store, &bytes, ("demo", &pin, &["compile"]), name);
        assert!(!parent.path().join("escape").exists());
        assert!(!store.join("escape").exists());
    }

    // Control: the same forgery with a safe name is well formed.
    let (pin, bytes) = forge("renamed");
    let input = fixture.path("input");
    fs::write(&input, bytes).unwrap();
    Store::new(fixture.path("control"))
        .receive("demo", &pin, &names(&["compile"]), &input)
        .unwrap();
}

#[test]
fn the_cli_reports_rejection_without_a_result() {
    let fixture = Fixture::new();
    // No configuration is present in the working directory.
    let cwd = tempfile::tempdir().unwrap();
    fs::write(cwd.path().join("transfer"), &fixture.bytes).unwrap();
    let receive = |pin: &str| {
        Command::new(env!("CARGO_BIN_EXE_gihon"))
            .current_dir(cwd.path())
            .args(["--store", "store", "receive", "--project", "demo"])
            .args(["--manifest", pin, "--product", "package"])
            .args(["--input", "transfer"])
            .output()
            .unwrap()
    };

    let rejected = receive(&fixture.pin);
    assert!(!rejected.status.success(), "{rejected:?}");
    assert!(rejected.stdout.is_empty(), "{rejected:?}");
    assert!(manifests(&cwd.path().join("store")).is_empty());

    let accepted = receive(&fixture.derived);
    assert!(accepted.status.success(), "{accepted:?}");
}
