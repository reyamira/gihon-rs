//! Offline transfer of a WASM module and its host and npm consumers between stores.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;
use sha2::{Digest, Sha256};

/// A module exporting `answer() -> 42`.
const WASM: &[u8] = b"\0asm\x01\0\0\0\
    \x01\x05\x01\x60\x00\x01\x7f\
    \x03\x02\x01\x00\
    \x07\x0a\x01\x06answer\x00\x00\
    \x0a\x06\x01\x04\x00\x41\x2a\x0b";

const PACKAGE_JSON: &str = r#"{"name":"answer","version":"1.0.0","main":"index.js"}"#;
const INDEX_JS: &str = r#"const bytes = require("fs").readFileSync(__dirname + "/module.wasm");
module.exports = new WebAssembly.Instance(new WebAssembly.Module(bytes)).exports;
"#;

/// The `wasm` producer always fails: its artifact can only be imported or reused.
const CONFIG: &str = r#"
project = "demo"
[products.wasm]
generated = ["wasm.src"]
command = ["sh", "-c", 'echo wasm >> calls; exit 1']
toolchain = "prebuilt"
target = "wasm32"

[products.npm]
dependencies = ["wasm"]
generated = ["package.json", "index.js"]
outputs = ["package.json", "index.js", "module.wasm"]
command = ["sh", "-c", 'echo npm >> calls; cp package.json index.js "$GIHON_OUTPUT"; cp "$GIHON_DEP_wasm" "$GIHON_OUTPUT/module.wasm"']
toolchain = "cp-1"
target = "node"

[products.host]
dependencies = ["wasm"]
generated = ["host.head"]
command = ["sh", "-c", 'echo host >> calls; cat host.head "$GIHON_DEP_wasm" > "$GIHON_OUTPUT"']
toolchain = "cat-1"
target = "host"

[products.docs]
generated = ["README"]
command = ["sh", "-c", 'echo docs >> calls; cat README > "$GIHON_OUTPUT"']
toolchain = "cat-1"
target = "portable"
"#;

fn checkout(root: &Path) {
    fs::create_dir(root).unwrap();
    for (name, contents) in [
        ("Gihon.toml", CONFIG),
        ("wasm.src", "answer 42"),
        ("package.json", PACKAGE_JSON),
        ("index.js", INDEX_JS),
        ("host.head", "host-1"),
        ("README", "unrelated"),
    ] {
        fs::write(root.join(name), contents).unwrap();
    }
}

fn sha(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// `offline` leaves no environment and no tool on `PATH`, as transfer must not
/// need Git, Cargo or a producer.
fn run<S: AsRef<OsStr>>(cwd: &Path, offline: bool, args: &[S]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gihon"));
    command.current_dir(cwd).args(args);
    if offline {
        command.env_clear().env("PATH", "/nonexistent");
    }
    command.output().unwrap()
}

fn gihon<S: AsRef<OsStr>>(cwd: &Path, offline: bool, args: &[S]) -> Value {
    let output = run(cwd, offline, args);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

/// The length-prefixed sections that follow the 8-byte magic.
fn sections(mut bundle: &[u8]) -> Vec<&[u8]> {
    bundle = &bundle[8..];
    let mut sections = Vec::new();
    while !bundle.is_empty() {
        let (length, rest) = bundle.split_first_chunk().unwrap();
        let (section, rest) = rest.split_at(u64::from_be_bytes(*length) as usize);
        sections.push(section);
        bundle = rest;
    }
    sections
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn selected_graph_moves_between_stores_and_is_reused_selectively() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = root.join("source");
    checkout(&source);
    let plan = gihon(&source, false, &["plan", "--product", "wasm"]);
    fs::write(source.join("prebuilt.wasm"), WASM).unwrap();
    let wasm = sha(WASM);

    let imported = gihon(
        &source,
        false,
        &[
            "--store",
            "../sender",
            "import",
            "--product",
            "wasm",
            "--input",
            "prebuilt.wasm",
            "--expected",
            &wasm,
            "--expected-key",
            plan["products"]["wasm"]["key"].as_str().unwrap(),
        ],
    );
    let built = gihon(
        &source,
        false,
        &[
            "--store",
            "../sender",
            "build",
            "--base",
            imported["digest"].as_str().unwrap(),
        ],
    );
    // The imported module was never produced.
    let calls = fs::read_to_string(source.join("calls")).unwrap();
    let mut calls: Vec<_> = calls.lines().collect();
    calls.sort();
    assert_eq!(calls, ["docs", "host", "npm"]);
    let pin = built["digest"].as_str().unwrap();
    let artifacts = &built["manifest"]["artifacts"];
    assert_eq!(artifacts["wasm"], imported["manifest"]["artifacts"]["wasm"]);
    fs::remove_dir_all(&source).unwrap();

    // Neither transfer command has a checkout or declarations from here on.
    let export = |products: &[&str], output: &str| {
        let mut args = vec![
            "--store",
            "sender",
            "export",
            "--project",
            "demo",
            "--manifest",
            pin,
            "--output",
            output,
        ];
        for &product in products {
            args.extend(["--product", product]);
        }
        gihon(root, true, &args)
    };
    let exported = export(&["npm", "host"], "bundle");
    // The subset is a different manifest, so it has its own pin.
    let subset = exported["digest"].as_str().unwrap();
    assert_ne!(subset, pin);
    let selected: BTreeMap<String, Value> =
        serde_json::from_value(exported["manifest"]["artifacts"].clone()).unwrap();
    assert_eq!(selected.keys().collect::<Vec<_>>(), ["host", "npm", "wasm"]);
    for (product, artifact) in &selected {
        assert_eq!(artifact, &artifacts[product], "{product}");
    }
    // Selection order and naming a prerequisite do not change a single byte.
    assert_eq!(export(&["wasm", "host", "npm"], "again"), exported);
    let bundle = fs::read(root.join("bundle")).unwrap();
    assert_eq!(fs::read(root.join("again")).unwrap(), bundle);

    // The package's module is the dependency's bytes, so it travels only once.
    assert_eq!(selected["npm"]["outputs"]["module.wasm"], wasm.as_str());
    let mut objects = vec![
        wasm.clone(),
        sha(PACKAGE_JSON.as_bytes()),
        sha(INDEX_JS.as_bytes()),
        selected["host"]["digest"].as_str().unwrap().to_owned(),
    ];
    objects.sort();
    let parts = sections(&bundle);
    assert_eq!(sha(parts[0]), subset);
    assert_eq!(
        serde_json::from_slice::<Value>(parts[0]).unwrap(),
        exported["manifest"]
    );
    // Nothing about the unrelated product leaves the sender.
    let docs = &artifacts["docs"];
    for private in [
        "docs",
        docs["key"].as_str().unwrap(),
        docs["id"].as_str().unwrap(),
        docs["digest"].as_str().unwrap(),
        docs["fingerprint"]["inputs"].as_str().unwrap(),
    ] {
        assert!(
            !bundle
                .windows(private.len())
                .any(|window| window == private.as_bytes()),
            "bundle leaks {private}"
        );
    }
    assert_eq!(
        parts[1..].iter().map(|part| sha(part)).collect::<Vec<_>>(),
        objects
    );

    // The bundle is all that reaches the other side.
    fs::remove_dir_all(root.join("sender")).unwrap();
    let receive = |manifest| {
        [
            "--store",
            "receiver",
            "receive",
            "--project",
            "demo",
            "--manifest",
            manifest,
            "--product",
            "host",
            "--product",
            "npm",
            "--input",
            "bundle",
        ]
    };
    // Only the derived pin, relayed by a trusted caller, identifies the bundle.
    assert!(!run(root, true, &receive(pin)).status.success());
    assert_eq!(gihon(root, true, &receive(subset)), exported);
    // Identical objects and manifests that already exist are accepted.
    assert_eq!(gihon(root, true, &receive(subset)), exported);
    assert_eq!(
        names(&root.join("receiver/manifests")),
        [format!("{subset}.json")]
    );
    assert_eq!(names(&root.join("receiver/objects")), objects);

    let recover = |manifest: &str, product: &str, output: &str| {
        let args = [
            "--store",
            "receiver",
            "recover",
            "--project",
            "demo",
            "--manifest",
            manifest,
            "--product",
            product,
            "--output",
            output,
        ];
        run(root, true, &args).status.success()
    };
    for product in selected.keys() {
        assert!(recover(subset, product, product), "{product}");
    }
    assert!(!recover(subset, "docs", "docs"));
    let host = [b"host-1".as_slice(), WASM].concat();
    assert_eq!(fs::read(root.join("wasm")).unwrap(), WASM);
    assert_eq!(fs::read(root.join("host")).unwrap(), host);
    let npm = root.join("npm");
    assert_eq!(names(&npm), ["index.js", "module.wasm", "package.json"]);
    for (name, bytes) in [
        ("package.json", PACKAGE_JSON.as_bytes()),
        ("index.js", INDEX_JS.as_bytes()),
        ("module.wasm", WASM),
    ] {
        assert_eq!(fs::read(npm.join(name)).unwrap(), bytes, "{name}");
    }

    // A later host-only change rebuilds against the received module.
    let consumer = root.join("consumer");
    checkout(&consumer);
    fs::write(consumer.join("host.head"), "host-2").unwrap();
    let next = gihon(
        &consumer,
        false,
        &[
            "--store",
            "../receiver",
            "build",
            "--base",
            subset,
            "--product",
            "host",
            "--product",
            "npm",
        ],
    );
    assert_eq!(next["built"], serde_json::json!(["host"]));
    assert_eq!(
        fs::read_to_string(consumer.join("calls")).unwrap(),
        "host\n"
    );
    for product in ["wasm", "npm"] {
        assert_eq!(next["manifest"]["artifacts"][product], artifacts[product]);
    }
    assert!(recover(
        next["digest"].as_str().unwrap(),
        "host",
        "next-host"
    ));
    assert_eq!(
        fs::read(root.join("next-host")).unwrap(),
        [b"host-2".as_slice(), WASM].concat()
    );
}
