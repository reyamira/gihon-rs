//! The real CLI on each supported platform: a coordinator schedules a build and
//! its check, runners execute them, and only plan and bundle files travel between
//! fresh stores. This test binary is its own compiler, version probe and check,
//! so no shell, Git or other external program is involved.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::{env, fs, io, process};

use serde_json::{Value, json};
use tempfile::TempDir;

/// Set on every Gihon child, so that its producers and probes act as the helper.
/// Producers never inherit `GIHON_` variables, hence the other prefix.
const HELPER: &str = "NATIVE_VERIFICATION_HELPER";

/// Not a test by itself: the probe, producer and check of the tests below.
#[test]
fn helper() {
    if env::var_os(HELPER).is_none() {
        return;
    }
    let output = |name: &str| PathBuf::from(env::var_os(name).unwrap());
    match env::args().next_back().unwrap().as_str() {
        "version" => io::stdout()
            .write_all(&fs::read("tool-version").unwrap())
            .unwrap(),
        "compile" => {
            record("lib");
            let mut object = b"compiled:".to_vec();
            object.extend(fs::read("source").unwrap());
            fs::write(output("GIHON_OUTPUT"), object).unwrap();
        }
        "check" => {
            record("check");
            assert_eq!(env::var("GIHON_POLICY").unwrap(), "smoke");
            assert_eq!(
                fs::read(output("GIHON_DEP_lib")).unwrap(),
                b"compiled:answer 42\n"
            );
            assert!(!Path::new("fail").exists(), "requested failure");
        }
        role => panic!("unknown helper role {role}"),
    }
    io::stdout().flush().unwrap();
    // The harness summary reports a duration, which would change probe output.
    process::exit(0);
}

fn record(product: &str) {
    let mut calls = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("calls")
        .unwrap();
    writeln!(calls, "{product}").unwrap();
}

fn config() -> String {
    let exe = env::current_exe().unwrap();
    // A JSON array of strings is also a TOML array, whatever the path holds.
    let helper = |role: &str| {
        json!([
            exe.to_str().unwrap(),
            "--exact",
            "helper",
            "--nocapture",
            role
        ])
    };
    format!(
        r#"
project = "native"

[products.lib]
requires = ["gpu"]
generated = ["source"]
tools = {{ cc = {version} }}
toolchain = "helper"
target = "native"
command = {compile}

[products.check]
requires = ["gpu"]
dependencies = ["lib"]
verify = {{ policy = "smoke", baseline = "v1" }}
toolchain = "helper"
target = "native"
command = {check}
"#,
        version = helper("version"),
        compile = helper("compile"),
        check = helper("check"),
    )
}

/// A checkout with its own, initially empty store.
struct Machine(TempDir);

impl Machine {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("Gihon.toml"), config()).unwrap();
        fs::write(dir.path().join("source"), "answer 42\n").unwrap();
        fs::write(dir.path().join("tool-version"), "1\n").unwrap();
        Self(dir)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn gihon(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_gihon"))
            .args(args)
            .current_dir(self.0.path())
            .env(HELPER, "1")
            .output()
            .unwrap()
    }

    fn ok(&self, args: &[&str]) -> Value {
        let output = self.gihon(args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    /// The command fails for `reason` and reports no result.
    fn rejects(&self, args: &[&str], reason: &str) {
        let output = self.gihon(args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "accepted {args:?}");
        assert!(output.stdout.is_empty(), "result for failed {args:?}");
        assert!(stderr.contains(reason), "{args:?}: {stderr}");
    }

    /// Producers started since the previous call, in order.
    fn take_calls(&self) -> Vec<String> {
        let path = self.path("calls");
        if !path.exists() {
            return Vec::new();
        }
        let calls = fs::read_to_string(&path).unwrap();
        fs::remove_file(path).unwrap();
        calls.lines().map(str::to_owned).collect()
    }
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

/// Schedule on `coordinator` and hand the plan file to each runner.
fn schedule(coordinator: &Machine, runners: &[&Machine]) -> String {
    let scheduled = coordinator.ok(&["schedule", "--output", "plan.json"]);
    assert_eq!(coordinator.take_calls(), [""; 0]);
    for runner in runners {
        fs::copy(coordinator.path("plan.json"), runner.path("plan.json")).unwrap();
    }
    text(&scheduled["digest"]).to_owned()
}

fn run_args<'a>(pin: &'a str, extra: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec!["run", "--plan", "plan.json", "--pin", pin];
    args.extend(extra);
    args
}

/// `export` or `receive` of one product's closure through the file `bundle`.
fn transfer_args<'a>(verb: &'a str, kind: &'a str, pin: &'a str, product: &'a str) -> [&'a str; 9] {
    let file = if verb == "export" {
        "--output"
    } else {
        "--input"
    };
    [
        verb,
        "--project",
        "native",
        kind,
        pin,
        "--product",
        product,
        file,
        "bundle",
    ]
}

/// Move a closure recorded in a manifest or checkpoint of `from` into the store
/// of `to`. Returns the bundle's pin.
fn send(from: &Machine, to: &Machine, kind: &str, pin: &str, product: &str) -> String {
    let exported = from.ok(&transfer_args("export", kind, pin, product));
    let pin = text(&exported["digest"]);
    fs::copy(from.path("bundle"), to.path("bundle")).unwrap();
    assert_eq!(
        to.ok(&transfer_args("receive", kind, pin, product)),
        exported
    );
    pin.to_owned()
}

fn recover_args(pin: &str) -> [&str; 9] {
    [
        "recover",
        "--project",
        "native",
        "--manifest",
        pin,
        "--product",
        "check",
        "--output",
        "receipt",
    ]
}

#[test]
fn scheduled_verification_transfers_and_is_reused() {
    let (coordinator, runner, release) = (Machine::new(), Machine::new(), Machine::new());
    let plan = schedule(&coordinator, &[&runner, &release]);

    runner.rejects(&run_args(&plan, &[]), "missing runner capability gpu");
    assert_eq!(runner.take_calls(), [""; 0]);

    let ready = runner.ok(&run_args(&plan, &["--preflight", "--capability", "gpu"]));
    assert_eq!(ready["products"]["check"]["action"], "build");
    assert!(ready.get("manifest").is_none());
    assert!(runner.take_calls().is_empty());
    assert!(!runner.path(".gihon").join("checkpoints").exists());
    assert!(!runner.path(".gihon").join("manifests").exists());

    let done = runner.ok(&run_args(&plan, &["--capability", "gpu"]));
    assert_eq!(done["built"], json!(["lib", "check"]));
    assert_eq!(runner.take_calls(), ["lib", "check"]);
    let artifacts = &done["manifest"]["artifacts"];
    assert_eq!(
        artifacts["check"]["fingerprint"]["verify"]["platform"],
        format!("{}-{}", env::consts::OS, env::consts::ARCH)
    );

    // Without the version file this machine could not even probe the tool.
    fs::remove_file(release.path("tool-version")).unwrap();
    let pin = send(
        &runner,
        &release,
        "--manifest",
        text(&done["digest"]),
        "check",
    );
    release.ok(&recover_args(&pin));
    let receipt: Value =
        serde_json::from_slice(&fs::read(release.path("receipt")).unwrap()).unwrap();
    assert_eq!(receipt["kind"], "gihon.verification");
    assert_eq!(receipt["dependencies"]["lib"], artifacts["lib"]["id"]);
    let reused = release.ok(&run_args(&plan, &["--base", &pin]));
    assert_eq!(reused["built"], json!([]));
    assert_eq!(release.take_calls(), [""; 0]);

    let again = ["--capability", "gpu", "--base", text(&done["digest"])];
    assert_eq!(runner.ok(&run_args(&plan, &again))["built"], json!([]));
    assert_eq!(runner.take_calls(), [""; 0]);

    fs::write(runner.path("tool-version"), "2\n").unwrap();
    let upgraded = runner.ok(&run_args(&plan, &again));
    assert_eq!(upgraded["built"], json!(["lib", "check"]));
    assert_eq!(
        upgraded["diagnostics"]["products"]["lib"]["reasons"],
        json!(["toolchain_changed"])
    );
}

#[test]
fn failed_check_is_no_success_and_resumes_from_a_transferred_checkpoint() {
    let (coordinator, runner, recovery) = (Machine::new(), Machine::new(), Machine::new());
    let plan = schedule(&coordinator, &[&runner, &recovery]);

    fs::write(runner.path("fail"), "").unwrap();
    runner.rejects(
        &run_args(
            &plan,
            &["--capability", "gpu", "--checkpoint-log", "checkpoints"],
        ),
        "producer failed",
    );
    assert_eq!(runner.take_calls(), ["lib", "check"]);
    assert!(!runner.path(".gihon").join("manifests").exists());
    let log = fs::read_to_string(runner.path("checkpoints")).unwrap();
    let events: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["product"], "lib");

    let checkpoint = send(
        &runner,
        &recovery,
        "--checkpoint",
        text(&events[0]["digest"]),
        "lib",
    );
    let resumed = recovery.ok(&run_args(
        &plan,
        &["--capability", "gpu", "--resume", &checkpoint],
    ));
    assert_eq!(resumed["built"], json!(["check"]));
    assert_eq!(recovery.take_calls(), ["check"]);
}

#[test]
fn tampered_plan_bundle_and_object_are_rejected() {
    let (coordinator, runner, release) = (Machine::new(), Machine::new(), Machine::new());
    let plan = schedule(&coordinator, &[&runner]);
    let run = run_args(&plan, &["--capability", "gpu"]);

    let original = fs::read(runner.path("plan.json")).unwrap();
    fs::write(runner.path("plan.json"), [&original[..], b" "].concat()).unwrap();
    runner.rejects(&run, "execution plan digest mismatch");
    assert_eq!(runner.take_calls(), [""; 0]);
    fs::write(runner.path("plan.json"), original).unwrap();
    let done = runner.ok(&run);

    let digest = text(&done["digest"]);
    let exported = runner.ok(&transfer_args("export", "--manifest", digest, "check"));
    let pin = text(&exported["digest"]);
    let receive = transfer_args("receive", "--manifest", pin, "check");
    let intact = fs::read(runner.path("bundle")).unwrap();
    let mut tampered = intact.clone();
    *tampered.last_mut().unwrap() ^= 1;
    fs::write(release.path("bundle"), tampered).unwrap();
    release.rejects(&receive, "invalid bundle object");
    assert!(!release.path(".gihon").join("manifests").exists());

    fs::write(release.path("bundle"), intact).unwrap();
    release.ok(&receive);
    let object = text(&done["manifest"]["artifacts"]["check"]["digest"]);
    fs::write(
        release.path(".gihon").join("objects").join(object),
        "forged pass",
    )
    .unwrap();
    release.rejects(&recover_args(pin), "artifact digest mismatch");
    assert!(!release.path("receipt").exists());
}

#[cfg(windows)]
#[test]
fn isolated_local_execution_is_rejected() {
    let machine = Machine::new();
    let declared = config().replace("requires = [\"gpu\"]\n", "");
    let isolated = declared.replace("[products.lib]\n", "[products.lib]\nisolated = true\n");
    fs::write(machine.path("Gihon.toml"), isolated).unwrap();
    let pin = schedule(&machine, &[]);
    machine.rejects(&run_args(&pin, &["--preflight"]), "isolat");
    machine.rejects(&run_args(&pin, &[]), "isolat");
    machine.rejects(&["build"], "isolat");
    assert_eq!(machine.take_calls(), [""; 0]);
    assert!(!machine.path(".gihon").join("manifests").exists());
}
