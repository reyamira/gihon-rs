//! CLI contract for product selection, bounded parallel builds and checkpoint resume.

#![cfg(unix)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const GIHON: &str = env!("CARGO_BIN_EXE_gihon");
/// Bounds the wait for an event that a correct build always delivers.
const DEADLINE: Duration = Duration::from_secs(20);

/// Run by every product with its name, then its dependencies. A `fail_<name>` marker
/// fails it without changing its declaration. FIFOs in `gate/`, if any, hold it.
const PRODUCER: &str = r#"
set -eu
name=$1
shift
echo "$name" >> calls
if [ -p gate/events ]; then
    echo "start $name" > gate/events
    head -n 1 "gate/$name" > /dev/null
fi
test ! -e "fail_$name"
{
    cat "$name.in"
    for dep; do eval "cat \"\$GIHON_DEP_$dep\""; done
} > "$GIHON_OUTPUT"
if [ -p gate/events ]; then
    echo "end $name" > gate/events
fi
"#;

/// A project of `(name, dependencies)` products, each with a generated `<name>.in`.
fn fixture(products: &[(&str, &[&str])]) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let mut config = String::from("project = \"demo\"\n");
    for &(name, dependencies) in products {
        let mut command = vec!["timeout", "30", "sh", "producer.sh", name];
        command.extend_from_slice(dependencies);
        config.push_str(&format!(
            "[products.{name}]\ndependencies = {dependencies:?}\ngenerated = [\"{name}.in\"]\n\
             command = {command:?}\ntoolchain = \"sh\"\ntarget = \"host\"\n"
        ));
        fs::write(dir.path().join(format!("{name}.in")), format!("{name}\n")).unwrap();
    }
    fs::write(dir.path().join("Gihon.toml"), config).unwrap();
    fs::write(dir.path().join("producer.sh"), PRODUCER).unwrap();
    dir
}

/// Every invocation has its own deadline, so that a stuck scheduler fails.
fn command(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("timeout");
    command.arg("60").arg(GIHON).args(args).current_dir(root);
    command
}

fn gihon(root: &Path, args: &[&str]) -> Output {
    command(root, args).output().unwrap()
}

fn success(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

/// Every producer that has started, sorted, including repeats.
fn calls(root: &Path) -> Vec<String> {
    let log = fs::read_to_string(root.join("calls")).unwrap_or_default();
    let mut calls: Vec<String> = log.lines().map(str::to_owned).collect();
    calls.sort();
    calls
}

fn keys(value: &Value) -> Vec<&str> {
    value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect()
}

/// A build whose producers are held until released. Producer events and the
/// build's exit share one FIFO, so they arrive in the order they happened.
struct Run {
    events: mpsc::Receiver<String>,
    gates: BTreeMap<String, File>,
    build: JoinHandle<Output>,
}

impl Run {
    fn start(root: &Path, args: &[&str], products: &[&str]) -> Self {
        fs::create_dir(root.join("gate")).unwrap();
        let fifo = |name: &str| {
            let path = root.join("gate").join(name);
            assert!(
                Command::new("mkfifo")
                    .arg(&path)
                    .status()
                    .unwrap()
                    .success()
            );
            // Opening both ends never blocks, and keeps readers from seeing end of file.
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .unwrap()
        };
        let pipe = fifo("events");
        let gates = products
            .iter()
            .map(|&name| (name.to_owned(), fifo(name)))
            .collect();
        let mut exit = pipe.try_clone().unwrap();
        let (sender, events) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(pipe).lines() {
                let line = line.unwrap();
                let last = line == "exit";
                if sender.send(line).is_err() || last {
                    break;
                }
            }
        });
        let child = command(root, args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let build = thread::spawn(move || {
            let output = child.wait_with_output().unwrap();
            if !output.status.success() {
                eprintln!("{}", String::from_utf8_lossy(&output.stderr));
            }
            writeln!(exit, "exit").unwrap();
            output
        });
        Self {
            events,
            gates,
            build,
        }
    }

    fn next(&self) -> String {
        self.events
            .recv_timeout(DEADLINE)
            .expect("no build event before the deadline")
    }

    fn release(&self, name: &str) {
        writeln!(&self.gates[name], "go").unwrap();
    }

    fn exit(self) -> Value {
        assert_eq!(self.next(), "exit");
        success(self.build.join().unwrap())
    }
}

/// Moves a product from `waiting` to `held`; any other event breaks the contract.
fn admit(event: &str, waiting: &mut BTreeSet<&str>, held: &mut BTreeSet<String>) {
    let name = event.strip_prefix("start ");
    let name = name.filter(|name| waiting.remove(*name));
    held.insert(
        name.unwrap_or_else(|| panic!("expected an independent product to start, got {event:?}"))
            .to_owned(),
    );
}

/// Builds five independent products and their consumer, holding each producer
/// and releasing the highest held name first, unlike a serial build's order.
fn drive(jobs: usize) -> Value {
    const LEAVES: [&str; 5] = ["a", "b", "c", "d", "e"];
    let dir = fixture(&[
        ("a", &[]),
        ("b", &[]),
        ("c", &[]),
        ("d", &[]),
        ("e", &[]),
        ("join", &LEAVES),
    ]);
    let run = Run::start(
        dir.path(),
        &["build", "--jobs", &jobs.to_string()],
        &["a", "b", "c", "d", "e", "join"],
    );
    let mut waiting = BTreeSet::from(LEAVES);
    let mut held = BTreeSet::new();
    while !waiting.is_empty() || !held.is_empty() {
        // Each freed slot must refill while the other producers remain held.
        while held.len() < jobs && !waiting.is_empty() {
            admit(&run.next(), &mut waiting, &mut held);
        }
        let name = held.pop_last().unwrap();
        run.release(&name);
        assert_eq!(run.next(), format!("end {name}"));
    }
    assert_eq!(run.next(), "start join");
    run.release("join");
    assert_eq!(run.next(), "end join");
    run.exit()
}

#[test]
fn parallel_builds_overlap_within_the_bound_and_match_a_serial_build() {
    assert_eq!(drive(2), drive(1));
}

#[test]
fn a_ready_consumer_starts_before_an_unrelated_slow_worker_finishes() {
    let dir = fixture(&[("a", &[]), ("b", &[]), ("c", &["b"]), ("join", &["a", "c"])]);
    let run = Run::start(
        dir.path(),
        &["build", "--jobs", "2"],
        &["a", "b", "c", "join"],
    );
    assert_eq!(
        BTreeSet::from([run.next(), run.next()]),
        BTreeSet::from(["start a".into(), "start b".into()])
    );
    for name in ["b", "c", "a", "join"] {
        if matches!(name, "c" | "join") {
            assert_eq!(run.next(), format!("start {name}"));
        }
        run.release(name);
        assert_eq!(run.next(), format!("end {name}"));
    }
    assert_eq!(run.exit()["built"], json!(["a", "b", "c", "join"]));
}

#[test]
fn callback_failure_stops_admission_but_preserves_inflight_successes() {
    let dir = fixture(&[("a", &[]), ("b", &[]), ("c", &["a"]), ("d", &[])]);
    let root = dir.path();
    // Neither producer can complete until both slots are occupied.
    assert!(
        Command::new("mkfifo")
            .arg(root.join("barrier"))
            .status()
            .unwrap()
            .success()
    );
    let script = PRODUCER.replace(
        "shift",
        r#"shift
case "$name" in
    a) echo ready > barrier ;;
    b) read -r signal < barrier ;;
esac"#,
    );
    fs::write(root.join("producer.sh"), script).unwrap();
    let project = gihon::Project::open(root.join("Gihon.toml")).unwrap();
    let mut pins = Vec::new();
    let result = project.build_with(
        gihon::BuildOptions {
            jobs: 2,
            ..Default::default()
        },
        |event| {
            pins.push(event.digest.clone());
            anyhow::ensure!(pins.len() != 1, "checkpoint callback failed");
            Ok(())
        },
    );
    assert!(format!("{:#}", result.unwrap_err()).contains("checkpoint callback failed"));
    assert_eq!(calls(root), ["a", "b"]);
    assert_eq!(pins.len(), 2);
    let resumed = success(gihon(root, &["build", "--resume", &pins[1], "--jobs", "2"]));
    assert_eq!(resumed["built"], json!(["c", "d"]));
    assert_eq!(calls(root), ["a", "b", "c", "d"]);
}

#[test]
fn failed_producer_never_unlocks_its_consumer_and_the_other_success_resumes() {
    let dir = fixture(&[("a", &[]), ("b", &[]), ("c", &["b"])]);
    let root = dir.path();
    fs::write(root.join("fail_b"), "").unwrap();
    let run = Run::start(
        root,
        &["build", "--jobs", "2", "--checkpoint-log", "pins"],
        &["a", "b", "c"],
    );
    let starts = BTreeSet::from([run.next(), run.next()]);
    assert_eq!(
        starts,
        BTreeSet::from([String::from("start a"), String::from("start b")])
    );
    run.release("b");
    run.release("a");
    assert_eq!(run.next(), "end a");
    assert_eq!(run.next(), "exit");
    assert!(!run.build.join().unwrap().status.success());
    assert_eq!(calls(root), ["a", "b"]);
    let event: Value = serde_json::from_slice(&fs::read(root.join("pins")).unwrap()).unwrap();
    assert_eq!(event["product"], "a");
    fs::remove_file(root.join("fail_b")).unwrap();
    fs::remove_dir_all(root.join("gate")).unwrap();
    let resumed = success(gihon(
        root,
        &[
            "build",
            "--resume",
            event["digest"].as_str().unwrap(),
            "--jobs",
            "2",
        ],
    ));
    assert_eq!(resumed["built"], json!(["b", "c"]));
    assert_eq!(calls(root), ["a", "b", "b", "c"]);
}

#[test]
fn selection_takes_dependencies_and_skips_everything_else() {
    let dir = fixture(&[
        ("lib", &[]),
        ("app", &["lib"]),
        ("docs", &[]),
        ("installer", &["app"]),
    ]);
    let root = dir.path();
    // A consumer of the selection is outside its closure, even if it cannot build.
    fs::remove_file(root.join("installer.in")).unwrap();
    assert!(!gihon(root, &["plan"]).status.success());

    let plan = success(gihon(
        root,
        &["plan", "--product", "app", "--product", "docs"],
    ));
    assert_eq!(keys(&plan["products"]), ["app", "docs", "lib"]);
    let order = plan["order"].as_array().unwrap();
    let position = |name| order.iter().position(|p| p == name).unwrap();
    assert_eq!(order.len(), 3);
    assert!(position("lib") < position("app"));
    let reversed = ["plan", "--product", "docs", "--product", "app"];
    assert_eq!(success(gihon(root, &reversed)), plan);
    assert!(calls(root).is_empty());

    let build = success(gihon(
        root,
        &[
            "build",
            "--jobs",
            "2",
            "--product",
            "app",
            "--product",
            "docs",
        ],
    ));
    assert_eq!(
        keys(&build["manifest"]["artifacts"]),
        ["app", "docs", "lib"]
    );
    assert_eq!(calls(root), ["app", "docs", "lib"]);

    let unknown = ["build", "--product", "app", "--product", "typo"];
    assert!(!gihon(root, &unknown).status.success());
    assert_eq!(calls(root), ["app", "docs", "lib"]);
}

#[test]
fn keep_going_only_unlocks_successful_branches() {
    for portable in [false, true] {
        let dir = fixture(&[
            ("a", &[]),
            ("b", &["a"]),
            ("c", &[]),
            ("d", &["c"]),
            ("e", &["b", "d"]),
        ]);
        let root = dir.path();
        fs::write(root.join("fail_a"), "").unwrap();
        let schedule = success(gihon(root, &["schedule", "--output", "plan"]));
        let mut args = if portable {
            vec![
                "run",
                "--plan",
                "plan",
                "--pin",
                schedule["digest"].as_str().unwrap(),
            ]
        } else {
            vec!["build"]
        };
        args.extend(["--keep-going", "--checkpoint-log", "log"]);
        let mut invalid = args.clone();
        invalid.push("--fail-fast");
        assert!(!gihon(root, &invalid).status.success());
        assert!(!root.join("log").exists());
        let result = gihon(root, &args);
        assert!(!result.status.success());
        assert_eq!(calls(root), ["a", "c", "d"]);
        let log = fs::read_to_string(root.join("log")).unwrap();
        let events: Vec<Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            events
                .iter()
                .map(|e| e["product"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["c", "d"]
        );
        assert!(!root.join(".gihon/manifests").exists());
        fs::remove_file(root.join("fail_a")).unwrap();
        args.truncate(args.len() - 3);
        args.extend(["--resume", events[1]["digest"].as_str().unwrap()]);
        let resumed = success(gihon(root, &args));
        assert_eq!(resumed["built"], json!(["a", "b", "e"]));
    }
}

#[test]
fn priority_only_orders_ready_work_and_does_not_change_reuse() {
    let dir = fixture(&[("a", &[]), ("b", &[]), ("c", &["b"]), ("d", &[])]);
    let root = dir.path();
    let path = root.join("Gihon.toml");
    let original = fs::read_to_string(&path).unwrap();
    let config = original
        .replace("[products.b]", "[products.b]\npriority = 1")
        .replace("[products.c]", "[products.c]\npriority = 10");
    fs::write(&path, config).unwrap();
    let first = success(gihon(root, &["build"]));
    assert_eq!(
        fs::read_to_string(root.join("calls")).unwrap(),
        "b\nc\na\nd\n"
    );
    assert_eq!(first["built"], json!(["a", "b", "c", "d"]));
    fs::write(path, original).unwrap();
    let next = success(gihon(
        root,
        &["build", "--base", first["digest"].as_str().unwrap()],
    ));
    assert_eq!(next["built"], json!([]));
}

#[test]
fn resume_reuses_completed_work_only_while_it_is_still_exact() {
    let dir = fixture(&[("lib", &[]), ("app", &["lib"])]);
    let root = dir.path();
    let marker = root.join("fail_app");
    fs::write(&marker, "").unwrap();
    let logged = ["build", "--checkpoint-log", "pins.jsonl"];
    assert!(!gihon(root, &logged).status.success());
    assert_eq!(calls(root), ["app", "lib"]);
    // Only the resume checks may be able to fail from here on.
    fs::remove_file(marker).unwrap();

    // The caller's record, not a listing of the store, names the trusted pin.
    // Parsing the whole log as one value requires that only `lib` was recorded.
    let log = fs::read_to_string(root.join("pins.jsonl")).unwrap();
    let event: Value = serde_json::from_str(&log).unwrap();
    assert_eq!(event["product"], "lib");
    let pin = event["digest"].as_str().unwrap();
    let checkpoint = root.join(format!(".gihon/checkpoints/{pin}.json"));
    let saved = fs::read(&checkpoint).unwrap();
    assert_eq!(pin, hex::encode(Sha256::digest(&saved)));
    let partial: Value = serde_json::from_slice(&saved).unwrap();
    assert_eq!(keys(&partial["artifacts"]), ["lib"]);
    let resume = ["build", "--resume", pin];
    let rejected = |why: &str| {
        assert!(!gihon(root, &resume).status.success(), "resumed with {why}");
        assert_eq!(calls(root), ["app", "lib"], "producer ran with {why}");
    };

    let input = root.join("lib.in");
    let original = fs::read(&input).unwrap();
    fs::write(&input, "changed\n").unwrap();
    rejected("a stale input");
    fs::write(input, original).unwrap();

    // Still a valid manifest, but no longer the pinned bytes.
    fs::write(&checkpoint, [saved.as_slice(), b"\n"].concat()).unwrap();
    rejected("a tampered checkpoint");
    fs::write(checkpoint, &saved).unwrap();

    let digest = partial["artifacts"]["lib"]["digest"].as_str().unwrap();
    let object = root.join(".gihon/objects").join(digest);
    let bytes = fs::read(&object).unwrap();
    fs::write(&object, "corrupt").unwrap();
    rejected("a tampered artifact");
    fs::write(object, bytes).unwrap();

    let resumed = success(gihon(root, &resume));
    assert_eq!(resumed["built"], json!(["app"]));
    assert_eq!(calls(root), ["app", "app", "lib"]);
    let clean = success(gihon(root, &["build", "--store", "clean"]));
    assert_eq!(resumed["manifest"], clean["manifest"]);
}
