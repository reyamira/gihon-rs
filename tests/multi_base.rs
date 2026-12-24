//! CLI contract for combining several trusted `--base` pins.

#![cfg(unix)]

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use serde_json::{Value, json};
use tempfile::TempDir;

/// Logs each call. An undeclared `<name>.salt` changes the bytes but not the
/// input key, and `fail_<name>` fails without changing the declaration.
const PRODUCER: &str = r#"
set -eu
name=$1
shift
echo "$name" >> calls
test ! -e "fail_$name"
{
    cat "$name.in"
    if [ -e "$name.salt" ]; then cat "$name.salt"; fi
    for dep; do eval "cat \"\$GIHON_DEP_$dep\""; done
} > "$GIHON_OUTPUT"
"#;

const PROBE: &str = "echo \"$1\" >> probes\necho \"$1 1.0\"\n";

/// One machine: a checkout with its own store. `app` consumes `lib` and `res`,
/// so plan order differs from name order. `z` sorts after its peers and is only
/// used to interrupt an attempt, leaving a checkpoint without a manifest.
struct Machine(TempDir);

impl Machine {
    /// `runners` pins each product to its own capability, which needs `run`.
    fn new(runners: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut config = String::from("project = \"demo\"\n");
        for (name, dependencies, runner) in [
            ("app", &["lib", "res"][..], "release"),
            ("lib", &[], "linux"),
            ("res", &[], "mac"),
            ("z", &[], "mac"),
        ] {
            let mut command = vec!["sh", "producer.sh", name];
            command.extend_from_slice(dependencies);
            config.push_str(&format!(
                "[products.{name}]\ndependencies = {dependencies:?}\n\
                 generated = [\"{name}.in\"]\ncommand = {command:?}\n\
                 tools = {{ sh = [\"sh\", \"probe.sh\", \"{name}\"] }}\n\
                 toolchain = \"sh\"\ntarget = \"host\"\n"
            ));
            if runners {
                config.push_str(&format!("requires = [\"{runner}\"]\n"));
            }
            fs::write(dir.path().join(format!("{name}.in")), format!("{name}\n")).unwrap();
        }
        fs::write(dir.path().join("Gihon.toml"), config).unwrap();
        fs::write(dir.path().join("producer.sh"), PRODUCER).unwrap();
        fs::write(dir.path().join("probe.sh"), PROBE).unwrap();
        Self(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn write(&self, name: &str, contents: &str) {
        fs::write(self.path(name), contents).unwrap();
    }

    fn output(&self, args: &[&str]) -> Output {
        Command::new("timeout")
            .arg("30")
            .arg(env!("CARGO_BIN_EXE_gihon"))
            .args(args)
            .current_dir(self.0.path())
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

    /// The command fails before any producer starts. Returns its error text.
    fn rejects(&self, args: &[&str]) -> String {
        let before = self.lines("calls");
        let output = self.output(args);
        assert!(!output.status.success(), "accepted {args:?}");
        assert_eq!(self.lines("calls"), before, "producer ran for {args:?}");
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    fn lines(&self, name: &str) -> Vec<String> {
        fs::read_to_string(self.path(name))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn take_calls(&self) -> Vec<String> {
        let calls = self.lines("calls");
        let _ = fs::remove_file(self.path("calls"));
        calls
    }

    /// Fail `z` after the one product sorting before it has succeeded.
    fn checkpoint<'a>(&self, mut args: Vec<&'a str>, product: &'a str) -> String {
        self.write("fail_z", "");
        args.extend(["--product", product, "--product", "z"]);
        args.extend(["--checkpoint-log", "pins"]);
        let output = self.output(&args);
        assert!(!output.status.success(), "z did not fail");
        fs::remove_file(self.path("fail_z")).unwrap();
        let log = self.lines("pins");
        fs::remove_file(self.path("pins")).unwrap();
        assert_eq!(log.len(), 1, "{}", String::from_utf8_lossy(&output.stderr));
        let event: Value = serde_json::from_str(&log[0]).unwrap();
        assert_eq!(event["product"], product);
        let pin = string(&event["digest"]);
        assert!(!self.path(&format!(".gihon/manifests/{pin}.json")).exists());
        pin
    }

    fn schedule(&self, plan: &str, bases: &[&str]) -> Value {
        let args = vec!["schedule", "--product", "app", "--output", plan];
        self.ok(&with_bases(args, bases))
    }

    /// Verify one product's closure from this store into `to`'s store.
    fn send(&self, to: &Machine, kind: &str, pin: &str, product: &str) -> String {
        let bundle = self.path(&format!("{product}-{pin}.bundle"));
        let bundle = bundle.to_str().unwrap();
        let project = ["--project", "demo", "--product", product];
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

fn with_bases<'a>(mut args: Vec<&'a str>, bases: &[&'a str]) -> Vec<&'a str> {
    for &base in bases {
        args.extend(["--base", base]);
    }
    args
}

fn run_args<'a>(plan: &'a str, pin: &'a str, capability: &'a str) -> Vec<&'a str> {
    vec![
        "run",
        "--plan",
        plan,
        "--pin",
        pin,
        "--capability",
        capability,
    ]
}

fn assert_actions(plan: &Value, lib: &str, res: &str, app: &str) {
    assert_eq!(plan["order"], json!(["lib", "res", "app"]));
    for (product, action) in [("lib", lib), ("res", res), ("app", app)] {
        assert_eq!(plan["products"][product]["action"], action, "{product}");
    }
}

#[test]
fn disjoint_manifest_and_checkpoint_combine_while_resume_stays_strict() {
    let machine = Machine::new(false);
    let lib = machine.ok(&["build", "--product", "lib"]);
    let lib_pin = string(&lib["digest"]);
    let res_pin = machine.checkpoint(vec!["build"], "res");
    machine.take_calls();

    for bases in [[&*lib_pin, &*res_pin], [&*res_pin, &*lib_pin]] {
        let plan = machine.ok(&with_bases(vec!["plan", "--product", "app"], &bases));
        assert_actions(&plan, "reuse", "reuse", "build");
        let explained = machine.ok(&with_bases(
            vec!["plan", "--explain", "--product", "app"],
            &bases,
        ));
        assert_actions(&explained, "reuse", "reuse", "build");
        assert!(
            explained["explanations"]["app"]["rebuilding_dependencies"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        let build = machine.ok(&with_bases(vec!["build", "--product", "app"], &bases));
        assert_eq!(build["built"], json!(["app"]));
        assert_eq!(machine.take_calls(), ["app"]);
        let artifacts = &build["manifest"]["artifacts"];
        assert_eq!(artifacts["lib"], lib["manifest"]["artifacts"]["lib"]);
        for product in ["lib", "res"] {
            assert_eq!(
                artifacts["app"]["dependencies"][product],
                artifacts[product]["id"]
            );
        }
    }

    for command in ["plan", "build"] {
        machine.rejects(&[command, "--resume", &res_pin, "--base", &lib_pin]);
    }
    let resume = ["build", "--product", "app", "--resume", &res_pin];
    machine.write("res.in", "changed\n");
    let error = machine.rejects(&resume);
    assert!(error.contains("checkpoint"), "{error}");
    // The same checkpoint is only a reuse candidate when given as a base.
    let next = machine.ok(&with_bases(
        vec!["build", "--product", "app"],
        &[&lib_pin, &res_pin],
    ));
    assert_eq!(next["built"], json!(["res", "app"]));
}

#[test]
fn stale_bases_are_ignored_and_consumers_follow_the_selected_dependencies() {
    let machine = Machine::new(false);
    let build = ["build", "--product", "app"];
    let old = machine.ok(&build);
    let old_pin = string(&old["digest"]);
    machine.write("lib.in", "changed\n");
    let lib_pin = string(&machine.ok(&["build", "--product", "lib"])["digest"]);
    machine.take_calls();

    // The only recorded `app` consumed the stale `lib`.
    for bases in [[&*old_pin, &*lib_pin], [&*lib_pin, &*old_pin]] {
        let plan = machine.ok(&with_bases(vec!["plan", "--product", "app"], &bases));
        assert_actions(&plan, "reuse", "reuse", "build");
    }

    let new = machine.ok(&build);
    let new_pin = string(&new["digest"]);
    assert_ne!(
        new["manifest"]["artifacts"]["app"]["id"],
        old["manifest"]["artifacts"]["app"]["id"]
    );
    machine.take_calls();
    for bases in [[&*old_pin, &*new_pin], [&*new_pin, &*old_pin]] {
        let reused = machine.ok(&with_bases(build.to_vec(), &bases));
        assert_eq!(reused["built"], json!([]));
        assert_eq!(reused["manifest"], new["manifest"]);
        assert_eq!(reused["digest"], new["digest"]);
    }
    assert!(machine.take_calls().is_empty());
}

#[test]
fn conflicting_current_artifacts_are_rejected_in_either_order() {
    let machine = Machine::new(false);
    machine.write("lib.salt", "one\n");
    let first = string(&machine.ok(&["build", "--product", "app"])["digest"]);
    machine.write("lib.salt", "two\n");
    let second = string(&machine.ok(&["build", "--product", "lib"])["digest"]);

    for bases in [[&*first, &*second], [&*second, &*first]] {
        for command in ["plan", "build"] {
            let error = machine.rejects(&with_bases(vec![command, "--product", "app"], &bases));
            assert!(
                error.contains("lib: conflicting current artifacts in the trusted bases"),
                "{error}"
            );
        }
    }
}

#[test]
fn schedule_reports_reusable_portable_results_without_probing() {
    let machine = Machine::new(false);
    // Local build results are not portable evidence.
    let local = string(&machine.ok(&["build", "--product", "app"])["digest"]);
    let probes = machine.lines("probes");
    let scheduled = machine.schedule("old.json", &[&local]);
    assert_eq!(scheduled["reusable"], json!([]));
    assert_eq!(machine.lines("probes"), probes);

    let old_plan = string(&scheduled["digest"]);
    let old = machine.ok(&["run", "--plan", "old.json", "--pin", &old_plan]);
    let old = string(&old["digest"]);

    machine.write("lib.in", "changed\n");
    // This plan also holds `z`, so that an attempt can be interrupted by it.
    let full = string(&machine.ok(&["schedule", "--output", "full.json"])["digest"]);
    let run = ["run", "--plan", "full.json", "--pin", &full];
    let mut args = run.to_vec();
    args.extend(["--product", "lib"]);
    let lib = string(&machine.ok(&args)["digest"]);
    let res = machine.checkpoint(run.to_vec(), "res");
    let mut args = run.to_vec();
    args.extend(["--product", "app"]);
    let complete = string(&machine.ok(&args)["digest"]);

    let calls = machine.take_calls();
    let probes = machine.lines("probes");
    let plain = machine.schedule("plain.json", &[]);
    for (bases, reusable) in [
        (vec![&*old], json!(["res"])),
        (vec![&*lib, &*res], json!(["lib", "res"])),
        (vec![&*res, &*lib], json!(["lib", "res"])),
        (vec![&*old, &*complete], json!(["lib", "res", "app"])),
        (vec![&*complete, &*old], json!(["lib", "res", "app"])),
    ] {
        fs::remove_file(machine.path("new.json")).ok();
        let scheduled = machine.schedule("new.json", &bases);
        assert_eq!(scheduled["reusable"], reusable, "{bases:?}");
        assert_eq!(scheduled["order"], json!(["lib", "res", "app"]));
        assert_eq!(scheduled["digest"], plain["digest"]);
        assert_eq!(
            fs::read(machine.path("new.json")).unwrap(),
            fs::read(machine.path("plain.json")).unwrap()
        );
    }
    assert_eq!(machine.lines("probes"), probes);
    assert!(machine.take_calls().is_empty(), "after {calls:?}");

    machine.write("lib.salt", "other\n");
    let mut args = run.to_vec();
    args.extend(["--product", "lib"]);
    let conflicting = string(&machine.ok(&args)["digest"]);
    for bases in [[&*lib, &*conflicting], [&*conflicting, &*lib]] {
        let error = machine.rejects(&with_bases(
            vec!["schedule", "--product", "app", "--output", "conflict.json"],
            &bases,
        ));
        assert!(
            error.contains("lib") && error.contains("conflicting"),
            "{error}"
        );
    }
}

#[test]
fn a_runner_combines_foreign_prerequisites_from_separate_stores() {
    let [linux, mac, release] = [(); 3].map(|()| Machine::new(true));
    let plan = |machine: &Machine| string(&machine.schedule("plan.json", &[])["digest"]);
    // `z` must be in the mac runner's plan to interrupt its attempt.
    let mac_plan = string(&mac.ok(&["schedule", "--output", "full.json"])["digest"]);
    let linux_plan = plan(&linux);
    let mut lib_args = run_args("plan.json", &linux_plan, "linux");
    lib_args.extend(["--product", "lib"]);
    let lib = linux.ok(&lib_args);
    let res = mac.checkpoint(run_args("full.json", &mac_plan, "mac"), "res");

    let lib_pin = linux.send(
        &release,
        "--manifest",
        lib["digest"].as_str().unwrap(),
        "lib",
    );
    let res_pin = mac.send(&release, "--checkpoint", &res, "res");
    let release_plan = plan(&release);
    let run = run_args("plan.json", &release_plan, "release");
    release.rejects(&with_bases(run.clone(), &[&lib_pin]));

    let mut digests = Vec::new();
    for bases in [[&*lib_pin, &*res_pin], [&*res_pin, &*lib_pin]] {
        let package = release.ok(&with_bases(run.clone(), &bases));
        assert_eq!(package["built"], json!(["app"]));
        assert_eq!(release.take_calls(), ["app"]);
        let artifacts = &package["manifest"]["artifacts"];
        assert_eq!(artifacts["lib"], lib["manifest"]["artifacts"]["lib"]);
        for product in ["lib", "res"] {
            assert_eq!(
                artifacts["app"]["dependencies"][product],
                artifacts[product]["id"]
            );
        }
        digests.push(string(&package["digest"]));
    }
    assert_eq!(digests[0], digests[1]);
    // Foreign tools are neither probed nor required here.
    assert!(release.lines("probes").iter().all(|name| name == "app"));

    linux.write("lib.salt", "other\n");
    let other = linux.ok(&lib_args);
    let other_pin = linux.send(
        &release,
        "--manifest",
        other["digest"].as_str().unwrap(),
        "lib",
    );
    for bases in [
        [&*lib_pin, &*other_pin, &*res_pin],
        [&*other_pin, &*lib_pin, &*res_pin],
    ] {
        let error = release.rejects(&with_bases(run.clone(), &bases));
        assert!(
            error.contains("lib: conflicting pinned prerequisites"),
            "{error}"
        );
    }
}
