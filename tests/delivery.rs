//! CLI contract for `build --output`: deliver selected products under their declared filenames.

#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

/// `core` has no filename, so it is only valid as an implicit dependency.
const CONFIG: &str = r#"
project = "demo"
[defaults]
toolchain = "sh"
target = "host"
environment = ["VERSION"]

[products.core]
generated = ["producer.sh"]
command = ["sh", "producer.sh", "core"]

[products.c]
dependencies = ["core"]
command = ["sh", "producer.sh", "c"]
filename = "sdk-c-${VERSION}.tar.gz"

[products.python]
dependencies = ["core"]
command = ["sh", "producer.sh", "python"]
filename = "sdk-python-${VERSION}.whl"
"#;

const PRODUCER: &str = r#"
set -eu
echo "$1" >> calls
test ! -e "fail_$1"
echo "$1 ${VERSION-}" > "$GIHON_OUTPUT"
"#;

const SELECTED: &[&str] = &["--product", "c", "--product", "python"];

struct Checkout(TempDir);

impl Checkout {
    fn new(config: &str) -> Self {
        let checkout = Self(tempfile::tempdir().unwrap());
        checkout.write("Gihon.toml", config);
        checkout.write("producer.sh", PRODUCER);
        fs::create_dir(checkout.path("out")).unwrap();
        checkout
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn write(&self, name: &str, contents: &str) {
        fs::write(self.path(name), contents).unwrap();
    }

    fn build(&self, version: Option<&str>, output: &str, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_gihon"));
        command
            .args(["build", "--local", "--output", output])
            .args(args)
            .current_dir(self.0.path());
        match version {
            Some(version) => command.env("VERSION", version),
            None => command.env_remove("VERSION"),
        };
        command.output().unwrap()
    }

    fn ok(&self, version: &str, output: &str, args: &[&str]) -> Value {
        let result = self.build(Some(version), output, args);
        assert!(
            result.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        serde_json::from_slice(&result.stdout).unwrap()
    }

    /// A reported error, as opposed to a usage error or a crash.
    fn rejected(&self, version: Option<&str>, output: &str, args: &[&str]) {
        let result = self.build(version, output, args);
        assert_eq!(
            result.status.code(),
            Some(1),
            "{args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    fn take_calls(&self) -> Vec<String> {
        let calls = fs::read_to_string(self.path("calls")).unwrap_or_default();
        let _ = fs::remove_file(self.path("calls"));
        calls.lines().map(str::to_owned).collect()
    }

    /// Every entry of a delivered folder, which must hold only regular files.
    fn delivered(&self, folder: &str) -> BTreeMap<String, String> {
        fs::read_dir(self.path(folder))
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                assert!(entry.file_type().unwrap().is_file(), "{:?}", entry.path());
                let name = entry.file_name().into_string().unwrap();
                (name, fs::read_to_string(entry.path()).unwrap())
            })
            .collect()
    }

    /// Neither a partial delivery nor staging leftovers remain beside `out/dist`.
    fn assert_nothing_delivered(&self) {
        assert_eq!(fs::read_dir(self.path("out")).unwrap().count(), 0);
    }
}

fn files(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|&(name, contents)| (name.to_owned(), contents.to_owned()))
        .collect()
}

#[test]
fn renaming_reuses_builds_but_a_new_version_rebuilds() {
    let checkout = Checkout::new(CONFIG);
    checkout.ok("1.0", "first", SELECTED);
    assert_eq!(checkout.take_calls(), ["core", "c", "python"]);
    // The implicit dependency `core` is not delivered.
    assert_eq!(
        checkout.delivered("first"),
        files(&[
            ("sdk-c-1.0.tar.gz", "c 1.0\n"),
            ("sdk-python-1.0.whl", "python 1.0\n"),
        ])
    );

    checkout.write("Gihon.toml", &CONFIG.replace("sdk-", "renamed-"));
    let args = [SELECTED, &["--diagnostics"]].concat();
    let renamed = checkout.ok("1.0", "renamed", &args);
    assert_eq!(renamed["built"], json!([]));
    assert_eq!(renamed["diagnostics"]["built_count"], 0);
    assert_eq!(renamed["diagnostics"]["reused_count"], 3);
    assert!(checkout.take_calls().is_empty());
    assert_eq!(
        checkout.delivered("renamed"),
        files(&[
            ("renamed-c-1.0.tar.gz", "c 1.0\n"),
            ("renamed-python-1.0.whl", "python 1.0\n"),
        ])
    );

    checkout.ok("2.0", "next", SELECTED);
    assert_eq!(checkout.take_calls(), ["core", "c", "python"]);
    assert_eq!(
        checkout.delivered("next"),
        files(&[
            ("renamed-c-2.0.tar.gz", "c 2.0\n"),
            ("renamed-python-2.0.whl", "python 2.0\n"),
        ])
    );
}

#[test]
fn every_requested_product_needs_a_filename_before_producers_start() {
    let checkout = Checkout::new(CONFIG);
    // Without `--product`, `core` is requested too.
    checkout.rejected(Some("1.0"), "out/dist", &[]);
    checkout.rejected(Some("1.0"), "out/dist", &["--product", "core"]);
    assert!(checkout.take_calls().is_empty());
    checkout.assert_nothing_delivered();

    let named = CONFIG.replace(
        "[products.core]",
        "[products.core]\nfilename = \"core.bin\"",
    );
    checkout.write("Gihon.toml", &named);
    checkout.ok("1.0", "out/dist", &[]);
    assert_eq!(
        checkout.delivered("out/dist"),
        files(&[
            ("core.bin", "core 1.0\n"),
            ("sdk-c-1.0.tar.gz", "c 1.0\n"),
            ("sdk-python-1.0.whl", "python 1.0\n"),
        ])
    );
}

#[test]
fn an_unset_filename_variable_fails_before_producers_start() {
    // `c` is valid and builds first, so a late check would run it.
    let checkout = Checkout::new(&CONFIG.replace("sdk-c-${VERSION}", "sdk-c"));
    checkout.rejected(None, "out/dist", SELECTED);
    assert!(checkout.take_calls().is_empty());
    checkout.assert_nothing_delivered();
}

#[test]
fn unsafe_or_colliding_names_deliver_nothing() {
    for (name, version) in [
        ("", "1.0"),
        (".", "1.0"),
        ("..", "1.0"),
        ("../escape", "1.0"),
        ("nested/name", "1.0"),
        ("/absolute", "1.0"),
        ("python-${VERSION}", "/../../escape"),
        ("SDK-C-${VERSION}.TAR.GZ", "1.0"),
    ] {
        let config = CONFIG.replace("sdk-python-${VERSION}.whl", name);
        let checkout = Checkout::new(&config);
        checkout.rejected(Some(version), "out/dist", SELECTED);
        assert!(checkout.take_calls().is_empty());
        checkout.assert_nothing_delivered();
        assert!(!checkout.path("escape").exists(), "{name}");
    }
}

#[test]
fn a_failed_producer_delivers_nothing_until_the_retry_completes_the_set() {
    let checkout = Checkout::new(CONFIG);
    checkout.write("fail_python", "");
    checkout.rejected(Some("1.0"), "out/dist", SELECTED);
    assert_eq!(checkout.take_calls(), ["core", "c", "python"]);
    checkout.assert_nothing_delivered();

    fs::remove_file(checkout.path("fail_python")).unwrap();
    checkout.ok("1.0", "out/dist", SELECTED);
    assert_eq!(checkout.take_calls(), ["python"]);
    // The reused `c` is delivered with the newly built `python`.
    assert_eq!(
        checkout.delivered("out/dist"),
        files(&[
            ("sdk-c-1.0.tar.gz", "c 1.0\n"),
            ("sdk-python-1.0.whl", "python 1.0\n"),
        ])
    );
}

#[test]
fn existing_output_paths_are_left_untouched() {
    let checkout = Checkout::new(CONFIG);
    // An empty directory can be silently replaced by a rename.
    fs::create_dir(checkout.path("empty")).unwrap();
    fs::create_dir(checkout.path("used")).unwrap();
    checkout.write("used/sdk-c-1.0.tar.gz", "mine");
    checkout.write("file", "mine");

    for output in ["empty", "used", "file"] {
        checkout.rejected(Some("1.0"), output, SELECTED);
    }
    assert!(checkout.delivered("empty").is_empty());
    assert_eq!(
        checkout.delivered("used"),
        files(&[("sdk-c-1.0.tar.gz", "mine")])
    );
    assert_eq!(fs::read_to_string(checkout.path("file")).unwrap(), "mine");
}
