//! End-to-end contract of `examples/mixed`: selective rebuilds and recovery.

#![cfg(unix)]

use std::{
    fs, io,
    path::Path,
    process::{Command, Output},
};

use serde_json::Value;
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const GIHON: &str = env!("CARGO_BIN_EXE_gihon");

struct Fixture(TempDir);

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/mixed");
        copy_tree(&source, dir.path()).unwrap();
        let native = dir.path().join("native");
        fs::rename(native.join("Cargo.toml.in"), native.join("Cargo.toml")).unwrap();
        let fixture = Self(dir);
        fixture.run("git", &["init", "--quiet"]);
        // The generated input stays untracked, as a real generator would leave it.
        fixture.run("git", &["add", "--", ".", ":(exclude)swift/generated"]);
        fixture
    }

    fn path(&self) -> &Path {
        self.0.path()
    }

    fn output(&self, program: &str, args: &[&str]) -> Output {
        Command::new(program)
            .args(args)
            .current_dir(self.path())
            .output()
            .unwrap()
    }

    fn run(&self, program: &str, args: &[&str]) -> Vec<u8> {
        let output = self.output(program, args);
        assert!(
            output.status.success(),
            "{program} {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    fn gihon(&self, args: &[&str]) -> Value {
        serde_json::from_slice(&self.run(GIHON, args)).unwrap()
    }

    fn append(&self, file: &str, text: &str) {
        let path = self.path().join(file);
        let mut contents = fs::read_to_string(&path).unwrap();
        contents.push_str(text);
        fs::write(path, contents).unwrap();
    }

    /// Returns the producers run since the previous call, sorted.
    fn take_invocations(&self) -> Vec<String> {
        let path = self.path().join("invocations.log");
        let log = match fs::read_to_string(&path) {
            Ok(log) => log,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Vec::new(),
            Err(error) => panic!("{error}"),
        };
        fs::remove_file(path).unwrap();
        let mut products: Vec<String> = log.lines().map(str::to_owned).collect();
        products.sort();
        products
    }
}

fn copy_tree(from: &Path, to: &Path) -> io::Result<()> {
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        // Left behind when the example is run in place.
        if matches!(
            entry.file_name().to_str(),
            Some("invocations.log" | ".gihon" | ".git" | "target")
        ) {
            continue;
        }
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            fs::create_dir(&target)?;
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn built(build: &Value) -> Vec<&str> {
    let mut products: Vec<&str> = build["built"]
        .as_array()
        .unwrap()
        .iter()
        .map(text)
        .collect();
    products.sort();
    products
}

fn assert_actions(plan: &Value, native: &str, swift: &str, client: &str) {
    for (product, action) in [("native", native), ("swift", swift), ("client", client)] {
        assert_eq!(plan["products"][product]["action"], action, "{product}");
    }
}

#[test]
fn publication_exclusions_do_not_hide_compiled_modules() {
    let fixture = Fixture::new();
    let manifest = fixture.path().join("native/Cargo.toml");
    let config = fs::read_to_string(&manifest).unwrap();
    fs::write(
        manifest,
        config.replace("[package]", "[package]\nexclude = [\"src/helper.rs\"]"),
    )
    .unwrap();
    let helper = fixture.path().join("native/src/helper.rs");
    fs::write(&helper, "pub const MESSAGE: &str = \"first\";").unwrap();
    fs::write(
        fixture.path().join("native/src/main.rs"),
        r#"mod helper; fn main() { println!("{}", helper::MESSAGE); }"#,
    )
    .unwrap();
    fixture.run("git", &["add", "--", "native"]);
    let listed = fixture.run(
        "cargo",
        &[
            "package",
            "--manifest-path",
            "native/Cargo.toml",
            "--list",
            "--allow-dirty",
            "--offline",
            "--locked",
        ],
    );
    assert!(
        !String::from_utf8(listed)
            .unwrap()
            .lines()
            .any(|p| p == "src/helper.rs")
    );
    let first = fixture.gihon(&["build"]);
    let base = text(&first["digest"]);
    fs::write(helper, "pub const MESSAGE: &str = \"second\";").unwrap();
    let plan = fixture.gihon(&["plan", "--base", base]);
    assert_actions(&plan, "build", "build", "reuse");
    let next = fixture.gihon(&["build", "--base", base]);
    assert_eq!(built(&next), ["native", "swift"]);
    assert_ne!(
        first["manifest"]["artifacts"]["native"]["digest"],
        next["manifest"]["artifacts"]["native"]["digest"]
    );
}

#[test]
fn rebuilds_only_what_changed() {
    let fixture = Fixture::new();
    let inventory = fixture.gihon(&["inventory"]);
    let native = inventory["products"]["native"]["files"].as_array().unwrap();
    for file in [
        "native/Cargo.lock",
        "native/Cargo.toml",
        "native/src/main.rs",
    ] {
        assert!(
            native
                .iter()
                .any(|i| i["path"] == file && i["source"] == "cargo")
        );
    }
    let swift = &inventory["products"]["swift"];
    assert_eq!(swift["dependencies"][0], "native");
    assert!(
        swift["files"].as_array().unwrap().iter().any(|i| {
            i["path"] == "swift/generated/Version.swift" && i["source"] == "generated"
        })
    );
    let first = fixture.gihon(&["build"]);
    assert_eq!(built(&first), ["client", "native", "swift"]);
    assert_eq!(fixture.take_invocations(), ["client", "native", "swift"]);

    // Independent rebuilds of unchanged inputs are byte-identical.
    let again = fixture.gihon(&["build"]);
    assert_eq!(again["manifest"], first["manifest"]);
    assert_eq!(again["digest"], first["digest"]);
    fixture.take_invocations();

    let base = text(&first["digest"]);
    assert_actions(
        &fixture.gihon(&["plan", "--base", base]),
        "reuse",
        "reuse",
        "reuse",
    );
    let unchanged = fixture.gihon(&["build", "--base", base]);
    assert_eq!(unchanged["digest"], first["digest"]);
    assert!(built(&unchanged).is_empty());
    assert!(fixture.take_invocations().is_empty());

    fixture.append("swift/Sources/App/main.swift", "print(\"changed\")\n");
    assert_actions(
        &fixture.gihon(&["plan", "--base", base]),
        "reuse",
        "build",
        "reuse",
    );
    let swift = fixture.gihon(&["build", "--base", base]);
    assert_eq!(built(&swift), ["swift"]);
    assert_eq!(fixture.take_invocations(), ["swift"]);
    let artifacts = &swift["manifest"]["artifacts"];
    for product in ["native", "client"] {
        assert_eq!(artifacts[product], first["manifest"]["artifacts"][product]);
    }

    let base = text(&swift["digest"]);
    fixture.append("native/src/main.rs", "// changed\n");
    assert_actions(
        &fixture.gihon(&["plan", "--base", base]),
        "build",
        "build",
        "reuse",
    );
    let native = fixture.gihon(&["build", "--base", base]);
    assert_eq!(built(&native), ["native", "swift"]);
    assert_eq!(fixture.take_invocations(), ["native", "swift"]);
    assert_eq!(
        native["manifest"]["artifacts"]["client"],
        first["manifest"]["artifacts"]["client"]
    );
}

#[test]
fn missing_declared_inputs_fail_before_any_producer() {
    for input in [
        "swift/generated/Version.swift",
        "native/src/main.rs",
        "client/main.swift",
        "native/Cargo.lock",
    ] {
        let fixture = Fixture::new();
        fs::remove_file(fixture.path().join(input)).unwrap();

        let output = fixture.output(GIHON, &["build"]);

        assert!(!output.status.success(), "built without {input}");
        assert!(fixture.take_invocations().is_empty(), "{input}");
    }
}

#[test]
fn recovers_the_exact_artifact_after_the_caller_fails() {
    let fixture = Fixture::new();
    // The build succeeds, then its caller fails before using the result.
    let caller = fixture.output(
        "sh",
        &["-c", "\"$1\" build >build.json && exit 7", "caller", GIHON],
    );
    assert_eq!(caller.status.code(), Some(7));
    fixture.take_invocations();
    let build: Value =
        serde_json::from_slice(&fs::read(fixture.path().join("build.json")).unwrap()).unwrap();

    // Recovery must not depend on sources or producers.
    for sources in ["native", "swift", "client"] {
        fs::remove_dir_all(fixture.path().join(sources)).unwrap();
    }
    fixture.run(
        GIHON,
        &[
            "recover",
            "--manifest",
            text(&build["digest"]),
            "--product",
            "swift",
            "--output",
            "recovered.tar",
        ],
    );
    assert!(fixture.take_invocations().is_empty());

    let bytes = fs::read(fixture.path().join("recovered.tar")).unwrap();
    let digest = hex::encode(Sha256::digest(&bytes));
    let recorded = text(&build["manifest"]["artifacts"]["swift"]["digest"]);
    assert_eq!(recorded, digest);

    fs::create_dir(fixture.path().join("unpacked")).unwrap();
    fixture.run("tar", &["-xf", "recovered.tar", "-C", "unpacked"]);
    assert_eq!(
        fixture.run("unpacked/bin/native", &[]),
        b"hello from native\n"
    );
}
