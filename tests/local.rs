//! CLI contract for `--local`: reuse products that this store built itself.

#![cfg(unix)]

use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

const CONFIG: &str = r#"
project = "demo"
[products.lib]
generated = ["lib.in"]
command = ["sh", "producer.sh", "lib"]
toolchain = "sh"
target = "host"

[products.app]
dependencies = ["lib"]
generated = ["app.in"]
command = ["sh", "producer.sh", "app"]
toolchain = "sh"
target = "host"
"#;

/// `fail_<name>` fails the producer. `kill_<name>` kills Gihon outright, once.
const PRODUCER: &str = r#"
set -eu
echo "$1" >> calls
test ! -e "fail_$1"
if [ -e "kill_$1" ]; then
    rm "kill_$1"
    kill -KILL "$PPID"
    exit 1
fi
cat "$1.in" ${GIHON_DEP_lib:+"$GIHON_DEP_lib"} > "$GIHON_OUTPUT"
"#;

/// One checkout with its own store.
struct Machine(TempDir);

impl Machine {
    fn new() -> Self {
        let machine = Self(tempfile::tempdir().unwrap());
        machine.write("Gihon.toml", CONFIG);
        machine.write("producer.sh", PRODUCER);
        machine.write("lib.in", "lib\n");
        machine.write("app.in", "app\n");
        machine
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn write(&self, name: &str, contents: &str) {
        fs::write(self.path(name), contents).unwrap();
    }

    fn output(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_gihon"))
            .args(args)
            .current_dir(self.0.path())
            // SIGKILL prevents Gihon from dropping its producer scratch directory.
            .env("TMPDIR", self.0.path())
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> Value {
        let output = self.output(args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn take_calls(&self) -> Vec<String> {
        let calls = fs::read_to_string(self.path("calls")).unwrap_or_default();
        let _ = fs::remove_file(self.path("calls"));
        calls.lines().map(str::to_owned).collect()
    }

    /// Verify the `lib` closure from this store into `to`'s store.
    fn send(&self, to: &Machine, kind: &str, pin: &str) -> String {
        let bundle = self.path(&format!("{pin}{kind}.bundle"));
        let bundle = bundle.to_str().unwrap();
        let project = ["--project", "demo", "--product", "lib"];
        let mut args = vec!["export", kind, pin, "--output", bundle];
        args.extend(project);
        let subset = string(&self.ok(&args)["digest"]);
        let mut args = vec!["receive", kind, &subset, "--input", bundle];
        args.extend(project);
        to.ok(&args);
        subset
    }
}

fn string(value: &Value) -> String {
    value.as_str().unwrap().to_owned()
}

fn assert_actions(plan: &Value, lib: &str, app: &str) {
    assert_eq!(plan["products"]["lib"]["action"], lib, "lib: {plan}");
    assert_eq!(plan["products"]["app"]["action"], app, "app: {plan}");
}

#[test]
fn ordinary_builds_are_reused_only_on_request() {
    let machine = Machine::new();
    let first = machine.ok(&["build"]);
    machine.take_calls();

    assert_actions(&machine.ok(&["plan", "--local"]), "reuse", "reuse");
    assert_actions(
        &machine.ok(&["plan", "--local", "--explain"]),
        "reuse",
        "reuse",
    );
    assert_actions(&machine.ok(&["plan"]), "build", "build");

    let local = machine.ok(&["build", "--local"]);
    assert_eq!(local["built"], json!([]));
    assert_eq!(local["manifest"], first["manifest"]);
    assert!(machine.take_calls().is_empty());

    assert_eq!(machine.ok(&["build"])["built"], json!(["lib", "app"]));
}

#[test]
fn reverted_inputs_reuse_the_earlier_build_but_a_base_alone_does_not() {
    let machine = Machine::new();
    let first = machine.ok(&["build"]);
    machine.write("lib.in", "changed\n");
    let changed = machine.ok(&["build", "--local"]);
    assert_eq!(changed["built"], json!(["lib", "app"]));
    machine.write("lib.in", "lib\n");
    machine.take_calls();

    let pin = string(&changed["digest"]);
    assert_actions(&machine.ok(&["plan", "--base", &pin]), "build", "build");

    let reverted = machine.ok(&["build", "--local"]);
    assert_eq!(reverted["built"], json!([]));
    assert_eq!(reverted["manifest"], first["manifest"]);
    assert!(machine.take_calls().is_empty());
}

#[test]
fn failed_and_killed_builds_keep_finished_products_without_a_pin() {
    for (marker, signal) in [("fail_app", None), ("kill_app", Some(libc::SIGKILL))] {
        let machine = Machine::new();
        machine.write(marker, "");
        let output = machine.output(&["build", "--checkpoint-log", "pins"]);
        assert!(!output.status.success(), "{marker}");
        assert_eq!(output.status.signal(), signal, "{marker}");
        assert_eq!(machine.take_calls(), ["lib", "app"]);
        let manifests = fs::read_dir(machine.path(".gihon/manifests")).map_or(0, Iterator::count);
        assert_eq!(manifests, 0, "{marker}");
        let _ = fs::remove_file(machine.path(marker));

        let retry = machine.ok(&["build", "--local"]);
        assert_eq!(retry["built"], json!(["app"]), "{marker}");
        assert_eq!(machine.take_calls(), ["app"]);

        // History now holds `app`, which a resumed checkpoint alone must not see.
        let event: Value =
            serde_json::from_slice(&fs::read(machine.path("pins")).unwrap()).unwrap();
        let pin = string(&event["digest"]);
        let resumed = machine.ok(&["build", "--resume", &pin]);
        assert_eq!(resumed["built"], json!(["app"]), "{marker}");
    }
}

#[test]
fn received_imported_and_base_products_never_become_local_history() {
    let source = Machine::new();
    let built = source.ok(&["build", "--product", "lib"]);
    let manifest = string(&built["digest"]);
    let lib = &built["manifest"]["artifacts"]["lib"];
    source.write("fail_app", "");
    let failed = source.output(&["build", "--checkpoint-log", "pins"]);
    assert!(!failed.status.success());
    let event: Value = serde_json::from_slice(&fs::read(source.path("pins")).unwrap()).unwrap();
    let checkpoint = string(&event["digest"]);

    for origin in ["--manifest", "--checkpoint", "import"] {
        let machine = Machine::new();
        let pin = match origin {
            "--manifest" => source.send(&machine, origin, &manifest),
            "--checkpoint" => source.send(&machine, origin, &checkpoint),
            _ => {
                machine.write("external", "lib\n");
                let digest = string(&lib["digest"]);
                let key = string(&lib["key"]);
                let mut args = vec!["import", "--product", "lib", "--input", "external"];
                args.extend(["--expected", &digest, "--expected-key", &key]);
                string(&machine.ok(&args)["digest"])
            }
        };
        assert_actions(&machine.ok(&["plan", "--local"]), "build", "build");

        let based = machine.ok(&["build", "--base", &pin]);
        assert_eq!(based["built"], json!(["app"]), "{origin}");
        let plan = machine.ok(&["plan", "--local"]);
        assert_actions(&plan, "build", "build");
    }
}

#[test]
fn a_verified_import_does_not_displace_a_local_consumers_history() {
    let machine = Machine::new();
    let project = gihon::Project::open(machine.path("Gihon.toml"))
        .unwrap()
        .with_local_reuse();
    let original = project.build(None).unwrap();
    let lib = &original.manifest.artifacts["lib"];
    let imported = project
        .import_with_key(
            "lib",
            &machine.path("lib.in"),
            &lib.digest,
            Some(&lib.key),
            &Default::default(),
            None,
        )
        .unwrap();
    let based = project.build(Some(&imported.digest)).unwrap();
    assert_eq!(based.built, ["app"]);
    let retry = project.build(None).unwrap();
    assert!(retry.built.is_empty());
    assert_eq!(retry.digest, original.digest);
}
