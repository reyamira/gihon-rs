//! One commit scheduled on a coordinator, compiled and checked on two
//! independent runners, then verified, fanned in and packaged on a release
//! machine that has neither compiler.
//!
//! Every machine is a separate checkout with its own store and only its own
//! `PATH`. Bundle files are all that travels between stores.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const NEXT_COMMIT: &str = "89abcdef0123456789abcdef0123456789abcdef";

const CONFIG: &str = r#"
project = "demo"

[products.lib_linux]
requires = ["linux-x86_64"]
generated = ["lib.c"]
tools = { cc = ["gihon-test-linux-cc", "--version"] }
toolchain = "cc"
target = "linux-x86_64"
command = ["sh", "-c", 'echo lib_linux >> calls; gihon-test-linux-cc lib.c > "$GIHON_OUTPUT"']

[products.check_linux]
requires = ["linux-x86_64"]
dependencies = ["lib_linux"]
verify = { policy = "smoke", baseline = "v1" }
toolchain = "sh"
target = "linux-x86_64"
command = ["sh", "-c", 'echo check_linux >> calls; grep -q "^linux:" "$GIHON_DEP_lib_linux"']

[products.lib_macos]
requires = ["macos-aarch64"]
generated = ["lib.c"]
tools = { cc = ["gihon-test-macos-cc", "--version"] }
toolchain = "cc"
target = "macos-aarch64"
command = ["sh", "-c", 'echo lib_macos >> calls; gihon-test-macos-cc lib.c > "$GIHON_OUTPUT"']

[products.check_macos]
requires = ["macos-aarch64"]
dependencies = ["lib_macos"]
verify = { policy = "smoke", baseline = "v1" }
toolchain = "sh"
target = "macos-aarch64"
command = ["sh", "-c", 'echo check_macos >> calls; test ! -e broken && grep -q "^macos:" "$GIHON_DEP_lib_macos"']

[products.package]
requires = ["release"]
commit_bound = true
dependencies = ["check_linux", "check_macos", "lib_linux", "lib_macos"]
toolchain = "sh"
target = "portable"
command = ["sh", "-c", 'echo package >> calls; { echo "$GIHON_COMMIT"; cat "$GIHON_DEP_lib_linux" "$GIHON_DEP_lib_macos"; } > "$GIHON_OUTPUT"']
"#;

struct Machine {
    checkout: PathBuf,
    path: String,
}

impl Machine {
    /// A fresh checkout with its own store. `compiler` is installed only here.
    fn new(root: &Path, name: &str, compiler: Option<&str>) -> Self {
        let checkout = root.join(name);
        let bin = root.join(format!("{name}-bin"));
        fs::create_dir(&checkout).unwrap();
        fs::create_dir(&bin).unwrap();
        fs::write(checkout.join("Gihon.toml"), CONFIG).unwrap();
        fs::write(checkout.join("lib.c"), "answer 42\n").unwrap();
        if let Some(os) = compiler {
            let tool = bin.join(format!("gihon-test-{os}-cc"));
            fs::write(
                &tool,
                format!(
                    "#!/bin/sh\nif [ \"$1\" = --version ]; then echo {os}-cc 1.0; exit; fi\n\
                     printf '{os}:'; cat \"$1\"\n"
                ),
            )
            .unwrap();
            fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Self {
            checkout,
            path: format!("{}:/usr/bin:/bin", bin.display()),
        }
    }

    /// No inherited environment, so no proxy, credential or CI variable.
    fn run(&self, commit: &str, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_gihon"))
            .current_dir(&self.checkout)
            .env_clear()
            .env("PATH", &self.path)
            .args(["--commit", commit])
            .args(args)
            .output()
            .unwrap()
    }

    fn ok(&self, commit: &str, args: &[&str]) -> Value {
        let output = self.run(commit, args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    /// The command fails before any producer starts. Returns its error text.
    fn rejects(&self, commit: &str, args: &[&str]) -> String {
        let before = self.calls();
        let output = self.run(commit, args);
        assert!(!output.status.success(), "accepted {args:?}");
        assert_eq!(self.calls(), before, "producer ran for {args:?}");
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.checkout.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Schedule `commit` and hand back the pin to relay with `plan`.
    fn schedule(&self, commit: &str, plan: &str) -> String {
        let scheduled = self.ok(commit, &["schedule", "--output", plan]);
        string(&scheduled["digest"])
    }

    /// Export the closure of `product` here and verify it into `to`'s store.
    fn send(&self, to: &Machine, manifest: &str, product: &str) -> String {
        let bundle = format!("../{product}.bundle");
        let exported = self.ok(
            COMMIT,
            &[
                "export",
                "--project",
                "demo",
                "--manifest",
                manifest,
                "--product",
                product,
                "--output",
                &bundle,
            ],
        );
        let pin = string(&exported["digest"]);
        let received = to.ok(
            COMMIT,
            &[
                "receive",
                "--project",
                "demo",
                "--manifest",
                &pin,
                "--product",
                product,
                "--input",
                &bundle,
            ],
        );
        assert_eq!(received, exported);
        pin
    }

    fn recover(&self, manifest: &str, product: &str, output: &str) -> Vec<u8> {
        self.ok(
            COMMIT,
            &[
                "recover",
                "--project",
                "demo",
                "--manifest",
                manifest,
                "--product",
                product,
                "--output",
                output,
            ],
        );
        fs::read(self.checkout.join(output)).unwrap()
    }
}

fn string(value: &Value) -> String {
    value.as_str().unwrap().to_owned()
}

/// `run` of one product and its dependencies with a single runner capability.
fn run_args<'a>(
    plan: &'a str,
    pin: &'a str,
    capability: &'a str,
    product: &'a str,
) -> Vec<&'a str> {
    vec![
        "run",
        "--plan",
        plan,
        "--pin",
        pin,
        "--capability",
        capability,
        "--product",
        product,
    ]
}

fn fan_in_args<'a>(
    plan: &'a str,
    pin: &'a str,
    manifests: &[&'a str],
    products: &[&'a str],
) -> Vec<&'a str> {
    let mut args = vec!["fan-in", "--plan", plan, "--pin", pin];
    for &manifest in manifests {
        args.extend(["--manifest", manifest]);
    }
    for &product in products {
        args.extend(["--product", product]);
    }
    args
}

#[test]
fn verified_runner_results_fan_in_and_package_for_one_commit() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let release = Machine::new(root, "release", None);
    let linux = Machine::new(root, "linux", Some("linux"));
    let macos = Machine::new(root, "macos", Some("macos"));

    // The release machine, also the coordinator, has no runner-only probe.
    for dir in release.path.split(':') {
        for tool in ["gihon-test-linux-cc", "gihon-test-macos-cc"] {
            assert!(!Path::new(dir).join(tool).exists(), "{tool} in {dir}");
        }
    }
    let pin = release.schedule(COMMIT, "../plan.json");
    let plan = "../plan.json";

    // A runner cannot take work it lacks the capability for.
    let error = linux.rejects(COMMIT, &run_args(plan, &pin, "linux-x86_64", "lib_macos"));
    assert!(error.contains("lib_macos"), "{error}");

    let mut args = run_args(plan, &pin, "linux-x86_64", "check_linux");
    args.extend(["--jobs", "2"]);
    let on_linux = linux.ok(COMMIT, &args);
    assert_eq!(on_linux["built"], json!(["lib_linux", "check_linux"]));
    assert_eq!(on_linux["diagnostics"]["built_count"], 2);

    // The macOS check fails after its library compiled.
    fs::write(macos.checkout.join("broken"), "").unwrap();
    let mut args = run_args(plan, &pin, "macos-aarch64", "check_macos");
    args.extend(["--checkpoint-log", "../macos.log"]);
    assert!(!macos.run(COMMIT, &args).status.success());
    let log = fs::read_to_string(root.join("macos.log")).unwrap();
    let checkpoints: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(checkpoints.len(), 1, "{log}");
    assert_eq!(checkpoints[0]["product"], "lib_macos");
    let checkpoint = string(&checkpoints[0]["digest"]);

    // The unchecked library alone can travel, but it cannot be packaged.
    let mut args = run_args(plan, &pin, "macos-aarch64", "lib_macos");
    args.extend(["--resume", &checkpoint]);
    let unchecked = macos.ok(COMMIT, &args);
    assert_eq!(unchecked["built"], json!([]));

    let from_linux = linux.send(
        &release,
        on_linux["digest"].as_str().unwrap(),
        "check_linux",
    );
    let from_unchecked = macos.send(&release, unchecked["digest"].as_str().unwrap(), "lib_macos");
    let partial = release.ok(
        COMMIT,
        &fan_in_args(
            plan,
            &pin,
            &[&from_linux, &from_unchecked],
            &["check_linux", "lib_macos"],
        ),
    );
    let mut args = run_args(plan, &pin, "release", "package");
    args.extend(["--base", partial["digest"].as_str().unwrap()]);
    release.rejects(COMMIT, &args);

    // Resume on a replacement runner with only the checkpoint's selected work.
    let replacement = Machine::new(root, "replacement", Some("macos"));
    let exported = macos.ok(
        COMMIT,
        &[
            "export",
            "--project",
            "demo",
            "--checkpoint",
            &checkpoint,
            "--product",
            "lib_macos",
            "--output",
            "../resume.bundle",
        ],
    );
    let partial_pin = string(&exported["digest"]);
    let received = replacement.ok(
        COMMIT,
        &[
            "receive",
            "--project",
            "demo",
            "--checkpoint",
            &partial_pin,
            "--product",
            "lib_macos",
            "--input",
            "../resume.bundle",
        ],
    );
    assert_eq!(received, exported);
    assert!(!replacement.checkout.join(".gihon/manifests").exists());
    let mut args = run_args(plan, &pin, "macos-aarch64", "check_macos");
    args.extend(["--resume", &partial_pin]);
    let on_macos = replacement.ok(COMMIT, &args);
    assert_eq!(on_macos["built"], json!(["check_macos"]));
    assert_eq!(macos.calls(), ["lib_macos", "check_macos"]);
    assert_eq!(replacement.calls(), ["check_macos"]);
    let from_macos = replacement.send(
        &release,
        on_macos["digest"].as_str().unwrap(),
        "check_macos",
    );

    // Each runner store holds only its own work.
    linux.rejects(
        COMMIT,
        &[
            "recover",
            "--project",
            "demo",
            "--manifest",
            on_macos["digest"].as_str().unwrap(),
            "--product",
            "lib_macos",
            "--output",
            "foreign",
        ],
    );

    // Fan-in needs exactly the named closure: nothing missing, nothing extra.
    let both = ["check_linux", "check_macos"];
    release.rejects(COMMIT, &fan_in_args(plan, &pin, &[&from_linux], &both));
    release.rejects(
        COMMIT,
        &fan_in_args(plan, &pin, &[&from_linux, &from_macos], &["check_linux"]),
    );
    let fanned = release.ok(
        COMMIT,
        &fan_in_args(plan, &pin, &[&from_linux, &from_macos], &both),
    );
    let fanned_pin = string(&fanned["digest"]);
    let artifacts = &fanned["manifest"]["artifacts"];
    assert_eq!(artifacts.as_object().unwrap().len(), 4);
    for (runner, products) in [
        (&on_linux, ["lib_linux", "check_linux"]),
        (&on_macos, ["lib_macos", "check_macos"]),
    ] {
        for product in products {
            assert_eq!(artifacts[product], runner["manifest"]["artifacts"][product]);
        }
    }

    // Without pinned evidence for foreign prerequisites, nothing can run.
    release.rejects(COMMIT, &run_args(plan, &pin, "release", "package"));
    assert!(release.calls().is_empty());

    let mut args = run_args(plan, &pin, "release", "package");
    args.extend(["--base", &fanned_pin]);
    // The plan is bound to its commit.
    release.rejects(NEXT_COMMIT, &args);
    // Pinned foreign prerequisites are reused without probing their compilers.
    let packaged = release.ok(COMMIT, &args);
    assert_eq!(packaged["built"], json!(["package"]));
    assert_eq!(release.calls(), ["package"]);
    for product in ["lib_linux", "check_linux", "lib_macos", "check_macos"] {
        assert_eq!(
            packaged["manifest"]["artifacts"]["package"]["dependencies"][product],
            artifacts[product]["id"]
        );
    }
    let package = release.recover(
        packaged["digest"].as_str().unwrap(),
        "package",
        "package.out",
    );
    assert_eq!(
        String::from_utf8(package).unwrap(),
        format!("{COMMIT}\nlinux:answer 42\nmacos:answer 42\n")
    );

    // A new commit with the same sources keeps runner results, not the package.
    let next_pin = release.schedule(NEXT_COMMIT, "../next.json");
    assert_ne!(next_pin, pin);
    let refanned = release.ok(
        NEXT_COMMIT,
        &fan_in_args(
            "../next.json",
            &next_pin,
            &[&from_linux, &from_macos],
            &both,
        ),
    );
    let mut args = run_args("../next.json", &next_pin, "release", "package");
    args.extend(["--base", refanned["digest"].as_str().unwrap()]);
    let repackaged = release.ok(NEXT_COMMIT, &args);
    assert_eq!(repackaged["built"], json!(["package"]));
    let package = release.recover(
        repackaged["digest"].as_str().unwrap(),
        "package",
        "next.out",
    );
    assert!(package.starts_with(NEXT_COMMIT.as_bytes()));

    // Once a source changes, the old closure is stale everywhere.
    fs::write(release.checkout.join("lib.c"), "answer 43\n").unwrap();
    let mut args = run_args(plan, &pin, "release", "package");
    args.extend(["--base", &fanned_pin]);
    release.rejects(COMMIT, &args);
    let stale_pin = release.schedule(COMMIT, "../stale.json");
    release.rejects(
        COMMIT,
        &fan_in_args(
            "../stale.json",
            &stale_pin,
            &[&from_linux, &from_macos],
            &both,
        ),
    );
    let mut args = run_args("../stale.json", &stale_pin, "release", "package");
    args.extend(["--base", &fanned_pin]);
    release.rejects(COMMIT, &args);
    // A plan file is trusted only through its own pin.
    release.rejects(
        COMMIT,
        &fan_in_args("../stale.json", &pin, &[&from_linux, &from_macos], &both),
    );
}
