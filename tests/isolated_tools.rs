//! Tool probes of `isolated = true` products, through the CLI: planning and production run
//! them in the product's tree, so the identity is that of what its producer really sees.

#![cfg(unix)]

use std::fs::{self, OpenOptions};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use tempfile::TempDir;

/// A version-manager shim: the `version` file selects an installed build outside the project.
/// A `local` file beside it, or a `shim-version` pin in an ancestor directory, counts too.
/// Each run records its working directory.
const SHIM: &str = r#"
set -eu
pwd -P >> "$1/probes"
cat "$1/installed/$(cat version)"
if [ -f local ]; then cat local; fi
dir=$(pwd -P)
while dir=${dir%/*}; [ -n "$dir" ]; do
    if [ -f "$dir/shim-version" ]; then cat "$dir/shim-version"; break; fi
done
"#;

/// Records that it ran and where, then runs the test's hook for this product.
const PRODUCER: &str = r#"
set -eu
echo "$2" >> "$1/producers"
pwd -P > "$1/$2.pwd"
if [ -f "$1/$2.hook" ]; then . "$1/$2.hook"; fi
cat version > "$GIHON_OUTPUT"
"#;

/// A project and, beside it, the installed builds and the logs, all in a disposable directory.
struct Fixture {
    _dir: TempDir,
    outside: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let fixture = Self {
            outside: dir.path().canonicalize().unwrap(),
            _dir: dir,
        };
        fixture.write("project/version", "1.0");
        fixture.write("installed/1.0", "build-a");
        fixture.write("installed/1.1", "build-b");
        fixture
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.outside.join(relative)
    }

    fn write(&self, relative: &str, content: &str) {
        let path = self.path(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    /// The declaration of a product that probes the shim.
    fn shim(&self) -> String {
        let argv = ["sh", "-c", SHIM, "sh", self.outside.to_str().unwrap()];
        format!("tools = {{ shim = {argv:?} }}")
    }

    fn isolated_shim(&self) -> String {
        format!("isolated = true\n{}", self.shim())
    }

    /// Every product reads `version`; each declaration adds its own keys.
    fn declare(&self, products: &[(&str, &str)]) {
        let outside = self.outside.to_str().unwrap();
        let mut config = String::from("project = \"demo\"\n");
        for &(name, declaration) in products {
            let command = ["sh", "-c", PRODUCER, "sh", outside, name];
            config.push_str(&format!(
                "[products.{name}]\ngenerated = [\"version\"]\ncommand = {command:?}\n\
                 toolchain = \"shim\"\ntarget = \"host\"\n{declaration}\n"
            ));
        }
        self.write("project/Gihon.toml", &config);
    }

    /// Every invocation has its own deadline, so that a stuck tree lock fails.
    fn gihon(&self, args: &[&str]) -> Command {
        let mut command = Command::new("timeout");
        command
            .arg("60")
            .arg(env!("CARGO_BIN_EXE_gihon"))
            .args(args)
            .current_dir(self.path("project"))
            .env_remove("FLAVOR");
        command
    }

    fn json(&self, args: &[&str]) -> Value {
        success(self.gihon(args).output().unwrap())
    }

    /// Builds from scratch and returns the manifest pin.
    fn build(&self) -> String {
        digest_of(&self.json(&["build"]))
    }

    fn plan(&self, base: &str) -> Value {
        self.json(&["plan", "--base", base])
    }

    /// The lines logged since the previous call.
    fn drain(&self, log: &str) -> Vec<String> {
        let path = self.path(log);
        let Ok(lines) = fs::read_to_string(&path) else {
            return Vec::new();
        };
        fs::remove_file(path).unwrap();
        lines.lines().map(str::to_owned).collect()
    }

    /// The working directories of the probes run since the previous call.
    fn probed(&self) -> Vec<PathBuf> {
        self.drain("probes")
            .into_iter()
            .map(PathBuf::from)
            .collect()
    }

    /// The products whose producers ran since the previous call.
    fn produced(&self) -> Vec<String> {
        self.drain("producers")
    }

    /// The directory `product`'s latest producer ran in.
    fn producer_dir(&self, product: &str) -> PathBuf {
        let pwd = fs::read_to_string(self.path(&format!("{product}.pwd"))).unwrap();
        PathBuf::from(pwd.trim_end())
    }
}

fn success(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn digest_of(build: &Value) -> String {
    build["digest"].as_str().unwrap().to_owned()
}

fn reasons<'a>(plan: &'a Value, product: &str) -> &'a Value {
    &plan["products"][product]["reasons"]
}

#[test]
fn planning_and_production_identify_tools_from_the_isolated_tree() {
    let fixture = Fixture::new();
    // Undeclared, so only a probe run in the source root finds it.
    fixture.write("project/local", "override");
    fixture.declare(&[("app", &fixture.isolated_shim()), ("host", &fixture.shim())]);
    let plan = fixture.json(&["plan"]);
    assert_ne!(
        plan["products"]["app"]["fingerprint"]["toolchain"],
        plan["products"]["host"]["fingerprint"]["toolchain"]
    );
    assert!(fixture.produced().is_empty(), "planning ran a producer");
    fixture.probed();

    // One product alone shows where its probes run.
    fixture.json(&["plan", "--product", "app"]);
    let planning = fixture.probed();
    fixture.json(&["build", "--product", "app"]);
    let production = fixture.probed();
    let tree = fixture.producer_dir("app");
    assert_ne!(tree, fixture.path("project"));
    for probes in [planning, production] {
        assert!(!probes.is_empty());
        assert!(probes.iter().all(|dir| *dir == tree), "{probes:?}");
    }

    let pin = fixture.build();
    fixture.write("project/local", "another override");
    let plan = fixture.plan(&pin);
    assert_eq!(reasons(&plan, "app"), &json!(["unchanged"]));
    assert_eq!(reasons(&plan, "host"), &json!(["toolchain_changed"]));
}

#[test]
fn an_unchanged_hit_reuses_without_rewriting_the_tree() {
    let fixture = Fixture::new();
    fixture.declare(&[("app", &fixture.isolated_shim())]);
    let pin = fixture.build();
    let tree = fixture.producer_dir("app");
    let copy = tree.join("version");
    // A known old time survives only if the file is neither written nor replaced.
    OpenOptions::new()
        .write(true)
        .open(&copy)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000))
        .unwrap();
    let stamp = || {
        let metadata = fs::metadata(&copy).unwrap();
        (metadata.ino(), metadata.modified().unwrap())
    };
    let before = stamp();
    fixture.probed();
    fixture.produced();

    let plan = fixture.plan(&pin);
    assert_eq!(reasons(&plan, "app"), &json!(["unchanged"]));
    let hit = fixture.json(&["build", "--base", &pin]);
    assert_eq!(hit["built"], json!([]));
    assert!(fixture.produced().is_empty());
    let probes = fixture.probed();
    assert!(!probes.is_empty());
    assert!(probes.iter().all(|dir| *dir == tree), "{probes:?}");
    assert_eq!(stamp(), before);
}

#[test]
fn drift_in_the_isolated_context_invalidates_reuse() {
    let fixture = Fixture::new();
    // In an ancestor of the tree, but not of the source root.
    fixture.write("project/.gihon/shim-version", "pin-1");
    fixture.declare(&[("app", &fixture.isolated_shim()), ("host", &fixture.shim())]);
    let pin = fixture.build();
    assert_eq!(reasons(&fixture.plan(&pin), "app"), &json!(["unchanged"]));
    fixture.produced();

    fixture.write("project/.gihon/shim-version", "pin-2");
    let plan = fixture.plan(&pin);
    assert_eq!(reasons(&plan, "app"), &json!(["toolchain_changed"]));
    assert_eq!(reasons(&plan, "host"), &json!(["unchanged"]));
    assert!(fixture.produced().is_empty(), "planning ran a producer");
    let rebuilt = fixture.json(&["build", "--base", &pin]);
    assert_eq!(rebuilt["built"], json!(["app"]));
    let pin = digest_of(&rebuilt);
    assert_eq!(reasons(&fixture.plan(&pin), "app"), &json!(["unchanged"]));

    // Planning must refresh the tree's version file before probing with it.
    fixture.write("project/version", "1.1");
    assert_eq!(
        reasons(&fixture.plan(&pin), "app"),
        &json!(["inputs_changed", "toolchain_changed"])
    );
}

#[test]
fn a_producer_that_changes_its_version_file_publishes_nothing() {
    let fixture = Fixture::new();
    fixture.declare(&[("app", &fixture.isolated_shim())]);
    // The producer edits the tree's copy; the source keeps its version.
    fixture.write("app.hook", "echo 1.1 > version");
    let output = fixture.gihon(&["build"]).output().unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("changed during production"), "{error}");
    assert_eq!(fixture.produced(), ["app"]);
    let source = fs::read_to_string(fixture.path("project/version")).unwrap();
    assert_eq!(source, "1.0");
    for kind in ["objects", "manifests", "checkpoints"] {
        let saved = fs::read_dir(fixture.path("project/.gihon").join(kind));
        assert_eq!(saved.map_or(0, Iterator::count), 0, "published {kind}");
    }
}

#[test]
fn hits_without_tool_probes_stage_no_tree() {
    let fixture = Fixture::new();
    fixture.declare(&[
        ("plain", "isolated = true"),
        ("flavored", "isolated = true\nenvironment = [\"FLAVOR\"]"),
    ]);
    let trees = fixture.path("project/.gihon/trees");
    fixture.json(&["plan"]);
    assert!(!trees.exists(), "planning staged a tree");
    let pin = fixture.build();
    // Gihon-owned scratch: anything that stages recreates it.
    fs::remove_dir_all(&trees).unwrap();

    let plan = fixture.plan(&pin);
    assert_eq!(reasons(&plan, "plain"), &json!(["unchanged"]));
    assert_eq!(reasons(&plan, "flavored"), &json!(["unchanged"]));
    let hit = fixture.json(&["build", "--base", &pin]);
    assert_eq!(hit["built"], json!([]));
    // Nor does planning a miss that the environment alone explains.
    let drift = success(
        fixture
            .gihon(&["plan", "--base", &pin])
            .env("FLAVOR", "other")
            .output()
            .unwrap(),
    );
    assert_eq!(reasons(&drift, "flavored"), &json!(["settings_changed"]));
    assert!(!trees.exists());
}

#[test]
fn an_identity_changed_after_planning_stops_the_dependent_producer() {
    let fixture = Fixture::new();
    let second = format!("dependencies = [\"first\"]\n{}", fixture.isolated_shim());
    fixture.declare(&[("first", ""), ("second", &second)]);
    // The dependency replaces the installed build that planning identified.
    fixture.write("first.hook", r#"printf build-c > "$1/installed/1.0""#);
    let output = fixture.gihon(&["build"]).output().unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("building second"), "{error}");
    assert_eq!(fixture.produced(), ["first"]);
}
