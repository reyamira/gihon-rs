//! CLI cancellation: fail-fast and signals send SIGTERM to every active
//! producer's process group, kill it after a grace period, keep earlier
//! checkpoints and never report success.

#![cfg(unix)]

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

const GIHON: &str = env!("CARGO_BIN_EXE_gihon");
/// How long a process group may take to exit after SIGTERM before SIGKILL.
const GRACE: Duration = Duration::from_secs(15);
/// Bounds waits for events that correct cancellation always delivers. It has to
/// outlast the grace period.
const DEADLINE: Duration = Duration::from_secs(60);

/// While `gate/` exists, `boom` fails on request and `hold` never finishes. The
/// `hold` tree shares descriptor 9, so the test reads end of file from
/// `gate/alive` only once all of it is gone. Every blocked read ends when the
/// test closes its end, so nothing is orphaned.
const PRODUCER: &str = r#"
set -eu
name=$1
echo "$name" >> calls
if [ -d gate ]; then
    case $name in
    boom)
        exec 8< gate/fail
        echo boom > gate/ready
        read -r _ <&8
        exit 1
        ;;
    hold)
        exec 7< gate/release 8< gate/block 9> gate/alive
        trap 'echo producer >> cleaned; exit 1' TERM
        sh child.sh &
        wait
        ;;
    esac
fi
echo "$name" > "$GIHON_OUTPUT"
"#;

const CHILD: &str = r#"
trap 'echo child >> cleaned; exit 0' TERM
sh grandchild.sh &
wait
"#;

/// Reports SIGTERM to the test. A cooperative one then holds its cleanup until
/// released. A stubborn one leaves a process that ignores SIGTERM.
const GRANDCHILD: &str = r#"
if [ -e stubborn ]; then
    trap '' TERM
    cat <&8 > gate/ready &
    trap 'echo term > gate/ready' TERM
else
    trap 'echo term > gate/ready; read -r _ <&7; echo grandchild >> cleaned; exit 0' TERM
    cat <&8 > gate/ready &
fi
echo hold > gate/ready
wait
wait
"#;

#[derive(Clone, Copy)]
enum Tree {
    Cooperative,
    Stubborn,
}

/// `base` completes first and unlocks the rest. With two jobs, `boom` and `hold`
/// run together while `later` is ready and waiting for a slot.
fn fixture() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let mut config = String::from("project = \"demo\"\n");
    for (name, dependencies) in [
        ("base", ""),
        ("boom", "\"base\""),
        ("hold", "\"base\""),
        ("later", "\"base\""),
    ] {
        config.push_str(&format!(
            "[products.{name}]\ndependencies = [{dependencies}]\ngenerated = [\"{name}.in\"]\n\
             command = [\"sh\", \"producer.sh\", \"{name}\"]\ntoolchain = \"sh\"\ntarget = \"host\"\n"
        ));
        fs::write(dir.path().join(format!("{name}.in")), name).unwrap();
    }
    fs::write(dir.path().join("Gihon.toml"), config).unwrap();
    fs::write(dir.path().join("producer.sh"), PRODUCER).unwrap();
    fs::write(dir.path().join("child.sh"), CHILD).unwrap();
    fs::write(dir.path().join("grandchild.sh"), GRANDCHILD).unwrap();
    dir
}

/// A command that cannot block on the gates, with its own deadline.
fn gihon(root: &Path, args: &[&str]) -> Output {
    Command::new("timeout")
        .arg("60")
        .arg(GIHON)
        .args(args)
        .current_dir(root)
        .output()
        .unwrap()
}

fn success(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

/// Lines appended by producers, sorted.
fn sorted_lines(path: &Path) -> Vec<String> {
    let text = fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    lines.sort();
    lines
}

fn mkfifo(path: &Path) {
    assert!(Command::new("mkfifo").arg(path).status().unwrap().success());
}

/// Opening both ends never blocks and keeps readers from seeing end of file.
fn held_fifo(path: &Path) -> File {
    mkfifo(path);
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap()
}

enum Event {
    /// A line a producer wrote to `gate/ready`.
    Said(String),
    Exit(ExitStatus),
}

/// A CLI attempt with `base` checkpointed and both `boom` and `hold` running.
struct Attempt {
    dir: TempDir,
    tree: Tree,
    pid: libc::pid_t,
    events: mpsc::Receiver<Event>,
    /// Signals that no process of the `hold` tree remains.
    dead: mpsc::Receiver<()>,
    fail: File,
    release: File,
    _block: File,
}

impl Attempt {
    fn start(dir: TempDir, tree: Tree, operation: &[&str], flags: &[&str]) -> Self {
        let root = dir.path();
        if matches!(tree, Tree::Stubborn) {
            fs::write(root.join("stubborn"), "").unwrap();
        }
        let gate = root.join("gate");
        fs::create_dir(&gate).unwrap();
        let ready = held_fifo(&gate.join("ready"));
        let fail = held_fifo(&gate.join("fail"));
        let release = held_fifo(&gate.join("release"));
        let mut block = held_fifo(&gate.join("block"));
        let alive = gate.join("alive");
        mkfifo(&alive);

        let (ended, dead) = mpsc::channel();
        thread::spawn(move || {
            // Opening waits for the producer; reading waits for its whole tree.
            io::copy(&mut File::open(alive).unwrap(), &mut io::sink()).unwrap();
            let _ = ended.send(());
        });
        let (sender, events) = mpsc::channel();
        let lines = sender.clone();
        thread::spawn(move || {
            for line in BufReader::new(ready).lines() {
                if lines.send(Event::Said(line.unwrap())).is_err() {
                    break;
                }
            }
        });
        // Spawned directly so signals reach the CLI itself. Files rather than
        // pipes, which a surviving descendant could hold open.
        let mut child = Command::new(GIHON)
            .args(operation)
            .args(["--jobs", "2", "--checkpoint-log", "pins"])
            .args(flags)
            .current_dir(root)
            // An outer gihon sets this for its producers, shortening the grace.
            .env_remove("GIHON_GRACE_MS")
            .stdin(Stdio::null())
            .stdout(File::create(root.join("stdout")).unwrap())
            .stderr(File::create(root.join("stderr")).unwrap())
            .spawn()
            .unwrap();
        let pid = child.id() as libc::pid_t;
        thread::spawn(move || {
            let _ = sender.send(Event::Exit(child.wait().unwrap()));
        });

        // Do not signal a shell between fork and exec. Wait for the leaf
        // to acknowledge readiness with its final signal disposition.
        writeln!(block, "leaf").unwrap();
        let attempt = Self {
            dir,
            tree,
            pid,
            events,
            dead,
            fail,
            release,
            _block: block,
        };
        let mut running = [attempt.said(), attempt.said(), attempt.said()];
        running.sort();
        assert_eq!(running, ["boom", "hold", "leaf"]);
        attempt
    }

    fn stderr(&self) -> String {
        fs::read_to_string(self.dir.path().join("stderr")).unwrap()
    }

    fn next(&self) -> Event {
        self.events.recv_timeout(DEADLINE).unwrap_or_else(|_| {
            self.signal(libc::SIGKILL);
            panic!("no event before the deadline: {}", self.stderr())
        })
    }

    /// The next producer line; the CLI must not have exited first.
    fn said(&self) -> String {
        match self.next() {
            Event::Said(line) => line,
            Event::Exit(status) => panic!("exited early with {status}: {}", self.stderr()),
        }
    }

    fn signal(&self, signal: libc::c_int) {
        // SAFETY: `kill` has no memory effects, and `pid` is this test's child,
        // which is only signalled while it has not reported its exit.
        assert_eq!(unsafe { libc::kill(self.pid, signal) }, 0);
    }

    /// After a cancellation `requested` by the caller: the groups get SIGTERM
    /// and time to clean up, the attempt fails without a manifest or survivors,
    /// and `operation` can finish the remaining work from its checkpoint.
    /// Returns what the CLI wrote to standard error.
    fn assert_cancelled(mut self, operation: &[&str], requested: Instant) -> String {
        assert_eq!(self.said(), "term");
        if matches!(self.tree, Tree::Cooperative) {
            // The CLI cannot exit before this unless it abandons the descendant.
            writeln!(self.release, "go").unwrap();
        }
        let status = loop {
            match self.next() {
                Event::Exit(status) => break status,
                Event::Said(line) => assert_eq!(line, "term"),
            }
        };
        let elapsed = requested.elapsed();
        let stderr = self.stderr();
        assert!(!status.success(), "reported success: {stderr}");
        self.dead
            .recv_timeout(DEADLINE)
            .expect("a producer descendant survived");

        let root = self.dir.path();
        let cleaned = sorted_lines(&root.join("cleaned"));
        match self.tree {
            Tree::Cooperative => {
                assert_eq!(cleaned, ["child", "grandchild", "producer"]);
                assert!(elapsed < GRACE, "waited out the grace period: {elapsed:?}");
            }
            Tree::Stubborn => {
                assert_eq!(cleaned, ["child", "producer"]);
                assert!(
                    elapsed >= GRACE,
                    "killed within the grace period: {elapsed:?}"
                );
            }
        }
        assert_eq!(fs::read_to_string(root.join("stdout")).unwrap(), "");
        let manifests = fs::read_dir(root.join(".gihon/manifests")).map_or(0, Iterator::count);
        assert_eq!(manifests, 0, "published a manifest for a cancelled attempt");
        assert_eq!(
            sorted_lines(&root.join("calls")),
            ["base", "boom", "hold"],
            "admitted work during cancellation"
        );

        // Parsing the whole log as one value requires that only `base` was recorded.
        let log = fs::read(root.join("pins")).unwrap();
        let event: Value = serde_json::from_slice(&log).unwrap();
        assert_eq!(event["product"], "base");
        fs::remove_dir_all(root.join("gate")).unwrap();
        let mut resume = operation.to_vec();
        resume.extend(["--resume", event["digest"].as_str().unwrap()]);
        let resumed = success(gihon(root, &resume));
        assert_eq!(resumed["built"], json!(["boom", "hold", "later"]));
        stderr
    }
}

/// Lets `boom` fail while `hold` is still running.
fn assert_fails_fast(dir: TempDir, tree: Tree, operation: &[&str]) {
    let mut attempt = Attempt::start(dir, tree, operation, &["--fail-fast"]);
    let requested = Instant::now();
    writeln!(attempt.fail, "go").unwrap();
    let stderr = attempt.assert_cancelled(operation, requested);
    assert!(
        stderr.contains("building boom"),
        "the original failure was not reported: {stderr}"
    );
}

/// Signals the CLI, without `--fail-fast`, while both producers are running.
fn assert_signal_cancels(signal: libc::c_int, dir: TempDir, operation: &[&str]) {
    let attempt = Attempt::start(dir, Tree::Cooperative, operation, &[]);
    let requested = Instant::now();
    attempt.signal(signal);
    attempt.assert_cancelled(operation, requested);
}

/// Schedules the fixture and returns the pinned `run` arguments.
fn scheduled(root: &Path) -> [String; 5] {
    let plan = success(gihon(root, &["schedule", "--output", "plan.json"]));
    let pin = plan["digest"].as_str().unwrap();
    ["run", "--plan", "plan.json", "--pin", pin].map(String::from)
}

#[test]
fn build_fail_fast_terminates_running_producers_and_keeps_completed_work() {
    assert_fails_fast(fixture(), Tree::Cooperative, &["build"]);
}

#[test]
fn run_fail_fast_kills_a_group_that_outlives_the_grace_period() {
    let dir = fixture();
    let run = scheduled(dir.path());
    assert_fails_fast(dir, Tree::Stubborn, &run.each_ref().map(String::as_str));
}

#[test]
fn sigint_cleans_up_a_build_without_fail_fast() {
    assert_signal_cancels(libc::SIGINT, fixture(), &["build"]);
}

#[test]
fn sigterm_cleans_up_a_run_without_fail_fast() {
    let dir = fixture();
    let run = scheduled(dir.path());
    assert_signal_cancels(libc::SIGTERM, dir, &run.each_ref().map(String::as_str));
}

#[test]
fn sighup_cleans_up_a_build_without_fail_fast() {
    assert_signal_cancels(libc::SIGHUP, fixture(), &["build"]);
}
