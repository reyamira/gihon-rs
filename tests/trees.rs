//! CLI contract for `isolated = true`: each product's producer runs in its own
//! store-owned directory that holds exactly its declared inputs.

#![cfg(unix)]

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, SystemTime};

use tempfile::TempDir;

const GIHON: &str = env!("CARGO_BIN_EXE_gihon");
/// Bounds the wait for an event that a correct build always delivers.
const DEADLINE: Duration = Duration::from_secs(20);

/// Records where it started and what it found there, then runs the test's hook.
const PRODUCER: &str = r#"
set -eu
log=$1
name=$2
pwd -P > "$log/$name.pwd"
find . -mindepth 1 | LC_ALL=C sort > "$log/$name.list"
if [ -f "$log/hook" ]; then . "$log/hook"; fi
printf %s "$name" > "$GIHON_OUTPUT"
"#;

/// A project, the producers' log and anything else, all in one disposable directory.
struct Fixture {
    _dir: TempDir,
    root: PathBuf,
}

impl Fixture {
    /// Every `(product, inputs)` also declares the producer script. Each input
    /// starts out containing its own path.
    fn new(products: &[(&str, &[&str])]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let fixture = Self {
            root: dir.path().canonicalize().unwrap(),
            _dir: dir,
        };
        fs::create_dir(fixture.path("log")).unwrap();
        fixture.write("project/produce.sh", PRODUCER);
        for input in products.iter().flat_map(|(_, inputs)| *inputs) {
            fixture.write(&format!("project/{input}"), input);
        }
        fixture.declare(products);
        fixture
    }

    fn declare(&self, products: &[(&str, &[&str])]) {
        let log = self.path("log");
        let log = log.to_str().unwrap();
        let mut config = String::from("project = \"demo\"\n");
        for &(name, inputs) in products {
            let mut generated = vec!["produce.sh"];
            generated.extend_from_slice(inputs);
            let command = ["timeout", "30", "sh", "produce.sh", log, name];
            config.push_str(&format!(
                "[products.{name}]\nisolated = true\ngenerated = {generated:?}\n\
                 command = {command:?}\ntoolchain = \"sh\"\ntarget = \"host\"\n"
            ));
        }
        self.write("project/Gihon.toml", &config);
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    fn write(&self, relative: &str, content: &str) {
        let path = self.path(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn read(&self, relative: &str) -> String {
        fs::read_to_string(self.path(relative)).unwrap()
    }

    /// The directory `product`'s latest producer ran in.
    fn tree(&self, product: &str) -> PathBuf {
        PathBuf::from(self.read(&format!("log/{product}.pwd")).trim_end())
    }

    /// Everything `product`'s latest producer found when it started.
    fn listing(&self, product: &str) -> Vec<String> {
        let list = self.read(&format!("log/{product}.list"));
        list.lines().map(str::to_owned).collect()
    }

    fn build(&self) {
        success(command(&self.path("project"), &["build"]).output().unwrap());
    }

    /// Starts a build without waiting for it.
    fn spawn(&self, args: &[&str]) -> Child {
        command(&self.path("project"), args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }
}

/// Every invocation has its own deadline, so that a stuck lock fails.
fn command(cwd: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("timeout");
    command.arg("60").arg(GIHON).args(args).current_dir(cwd);
    command
}

fn success(output: Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Holds a producer: its hook reports on one FIFO and waits on another.
struct Gate {
    events: mpsc::Receiver<String>,
    release: File,
    _events_writer: File,
}

impl Gate {
    /// Only `product` is held. It leaves a `scratch` file that must survive the wait.
    fn install(fixture: &Fixture, product: &str) -> Self {
        let fifo = |name: &str| {
            let path = fixture.path("log").join(name);
            let made = Command::new("mkfifo").arg(&path).status().unwrap();
            assert!(made.success());
            // Opening both ends never blocks, and keeps readers from seeing end of file.
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .unwrap()
        };
        let events_writer = fifo("events");
        let pipe = File::open(fixture.path("log/events")).unwrap();
        let release = fifo("gate");
        fixture.write(
            "log/hook",
            &format!(
                r#"
if [ "$name" = {product} ]; then
    : > scratch
    echo start > "$log/events"
    head -n 1 "$log/gate" > /dev/null
    test -f scratch
    echo end > "$log/events"
fi
"#
            ),
        );
        let (sender, events) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(pipe).lines() {
                if sender.send(line.unwrap()).is_err() {
                    break;
                }
            }
        });
        Self {
            events,
            release,
            _events_writer: events_writer,
        }
    }

    fn expect(&self, event: &str) {
        let next = self.events.recv_timeout(DEADLINE);
        assert_eq!(next.as_deref(), Ok(event));
    }

    fn release(&self) {
        writeln!(&self.release, "go").unwrap();
    }
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn modified(path: &Path) -> SystemTime {
    fs::metadata(path).unwrap().modified().unwrap()
}

fn set_modified(path: &Path, seconds: u64) {
    let file = OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
        .unwrap();
}

#[test]
fn each_product_keeps_its_own_stable_absolute_tree_in_the_store() {
    let fixture = Fixture::new(&[("a", &["a.in"]), ("b", &["b.in"])]);
    fixture.build();
    let (a, b) = (fixture.tree("a"), fixture.tree("b"));
    assert_ne!(a, b);
    for tree in [&a, &b] {
        assert!(
            tree.starts_with(fixture.path("project/.gihon/trees")),
            "{}",
            tree.display()
        );
    }
    assert_eq!(fixture.listing("a"), ["./a.in", "./produce.sh"]);
    assert_eq!(fixture.listing("b"), ["./b.in", "./produce.sh"]);

    // The same store and configuration, spelled relative to another directory.
    let args = [
        "--config",
        "../project/Gihon.toml",
        "--store",
        "../project/.gihon",
        "build",
    ];
    success(command(&fixture.path("log"), &args).output().unwrap());
    assert_eq!((fixture.tree("a"), fixture.tree("b")), (a, b));
    let config = fixture
        .read("project/Gihon.toml")
        .replace("\"demo\"", "\"other\"");
    fixture.write("project/Gihon.toml", &config);
    let previous = fixture.tree("a");
    fixture.build();
    assert_ne!(previous, fixture.tree("a"));
}

#[test]
fn a_producer_starts_with_declared_files_only() {
    let fixture = Fixture::new(&[("a", &["src/keep", "src/old"])]);
    fixture.write("project/src/undeclared", "secret");
    fixture.write("victim/precious", "precious");
    let victim = fixture.path("victim");
    // Leftovers, including links that pruning must remove without following.
    fixture.write(
        "log/hook",
        &format!(
            r#"
echo stale > stale
echo stale > src/stale
mkdir -p junk/deeper
echo stale > junk/deeper/file
ln -sfn "{victim}" escape
ln -sfn "{victim}/precious" src/link
"#,
            victim = victim.display()
        ),
    );
    fixture.build();
    assert_eq!(
        fixture.listing("a"),
        ["./produce.sh", "./src", "./src/keep", "./src/old"]
    );

    fs::remove_file(fixture.path("project/src/old")).unwrap();
    fixture.declare(&[("a", &["src/keep"])]);
    fixture.build();
    assert_eq!(
        fixture.listing("a"),
        ["./produce.sh", "./src", "./src/keep"]
    );
    assert_eq!(fixture.read("victim/precious"), "precious");
}

#[test]
fn unchanged_files_keep_their_mtime_and_changed_files_get_a_newer_one() {
    let inputs = ["kept", "edited", "tool", "script"];
    let fixture = Fixture::new(&[("a", &inputs)]);
    let source = |name: &str| fixture.path("project").join(name);
    for name in inputs {
        chmod(&source(name), 0o600);
        set_modified(&source(name), 1_000_000_000);
    }
    chmod(&source("tool"), 0o700);
    fixture.build();
    let tree = fixture.tree("a");
    let copy = |name: &str| tree.join(name);
    assert_eq!(mode(&copy("kept")), 0o644);
    assert_eq!(mode(&copy("tool")), 0o755);
    assert_eq!(mode(&copy("script")), 0o644);
    // Use a known old timestamp even on a filesystem with coarse resolution.
    for file in ["kept", "edited", "tool"] {
        set_modified(&copy(file), 1_000_000_000);
    }
    let before = ["kept", "edited", "tool"].map(|name| modified(&copy(name)));

    // Only the timestamp of `kept` changes. `edited` changes content while its
    // source timestamp goes backwards, which must still look new to a producer.
    set_modified(&source("kept"), 1_100_000_000);
    fs::write(source("edited"), "second").unwrap();
    set_modified(&source("edited"), 900_000_000);
    chmod(&source("script"), 0o700);
    fixture.build();
    assert_eq!(fixture.tree("a"), tree);
    assert_eq!(modified(&copy("kept")), before[0]);
    assert_eq!(modified(&copy("tool")), before[2]);
    assert_eq!(fs::read_to_string(copy("edited")).unwrap(), "second");
    assert!(modified(&copy("edited")) > before[1]);
    assert_eq!(mode(&copy("script")), 0o755);
}

#[test]
fn a_producer_cannot_change_the_sources_through_its_tree() {
    let fixture = Fixture::new(&[("a", &["data"])]);
    let source = fixture.path("project/data");
    chmod(&source, 0o644);
    // Writes in place, which would reach the source through any kind of link.
    fixture.write("log/hook", "echo changed >> data\nchmod 777 data\n");
    fixture.build();
    assert_eq!(fixture.read("project/data"), "data");
    assert_eq!(mode(&source), 0o644);
    // A previous producer could have linked a matching source into its tree.
    let copy = fixture.tree("a").join("data");
    fs::remove_file(&copy).unwrap();
    fs::hard_link(&source, &copy).unwrap();
    fixture.build();
    assert_eq!(fixture.read("project/data"), "data");
    assert_eq!(mode(&source), 0o644);

    // The next producer gets the declared bytes again, not the leftovers.
    fs::remove_file(fixture.path("log/hook")).unwrap();
    fixture.build();
    assert_eq!(fs::read_to_string(&copy).unwrap(), "data");
    assert_eq!(mode(&copy), 0o644);
}

#[test]
fn builds_of_one_tree_take_turns() {
    let fixture = Fixture::new(&[("a", &["a.in"])]);
    let gate = Gate::install(&fixture, "a");
    let first = fixture.spawn(&["build"]);
    gate.expect("start");
    let slot = fixture.tree("a").parent().unwrap().to_owned();
    let probe = File::open(slot).unwrap().try_lock_shared();
    assert!(
        matches!(probe, Err(TryLockError::WouldBlock)),
        "a running producer's tree is not locked: {probe:?}"
    );
    let second = fixture.spawn(&["build"]);
    gate.release();
    gate.expect("end");
    success(first.wait_with_output().unwrap());

    gate.expect("start");
    assert_eq!(fixture.listing("a"), ["./a.in", "./produce.sh"]);
    gate.release();
    gate.expect("end");
    success(second.wait_with_output().unwrap());
}

#[test]
fn a_held_tree_does_not_block_another_product() {
    let fixture = Fixture::new(&[("a", &["a.in"]), ("b", &["b.in"])]);
    let gate = Gate::install(&fixture, "a");
    let first = fixture.spawn(&["build", "--product", "a"]);
    gate.expect("start");
    success(
        fixture
            .spawn(&["build", "--product", "b"])
            .wait_with_output()
            .unwrap(),
    );
    gate.release();
    gate.expect("end");
    success(first.wait_with_output().unwrap());
}

#[test]
fn a_tree_gihon_does_not_own_fails_the_build_and_is_left_alone() {
    /// Makes the tree foreign and returns the file that must survive.
    type Tamper = fn(&Fixture, &Path) -> PathBuf;
    let cases: [(&str, Tamper); 4] = [
        ("missing owner record", |_, tree| {
            fs::remove_file(tree.parent().unwrap().join("owner")).unwrap();
            let precious = tree.join("precious");
            fs::write(&precious, "precious").unwrap();
            precious
        }),
        ("replaced directory", |fixture, tree| {
            // Moved rather than removed, so that its inode cannot be reused.
            fs::rename(tree, fixture.path("moved")).unwrap();
            fs::create_dir(tree).unwrap();
            let precious = tree.join("precious");
            fs::write(&precious, "precious").unwrap();
            precious
        }),
        ("directory replaced by a link", |fixture, tree| {
            fixture.write("victim/precious", "precious");
            fs::rename(tree, fixture.path("moved")).unwrap();
            symlink(fixture.path("victim"), tree).unwrap();
            fixture.path("victim/precious")
        }),
        ("slot replaced by a link", |fixture, tree| {
            let slot = tree.parent().unwrap();
            fs::rename(slot, fixture.path("moved")).unwrap();
            symlink(fixture.path("moved"), slot).unwrap();
            fixture.write("moved/inputs/precious", "precious");
            fixture.path("moved/inputs/precious")
        }),
    ];
    for (case, tamper) in cases {
        let fixture = Fixture::new(&[("a", &["a.in"])]);
        fixture.build();
        let precious = tamper(&fixture, &fixture.tree("a"));
        fs::remove_file(fixture.path("log/a.pwd")).unwrap();

        let output = command(&fixture.path("project"), &["build"])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{case}: build succeeded");
        assert!(
            stderr.contains("not a Gihon-owned input tree"),
            "{case}: {stderr}"
        );
        assert!(!fixture.path("log/a.pwd").exists(), "{case}: producer ran");
        assert_eq!(
            fs::read_to_string(precious).ok().as_deref(),
            Some("precious"),
            "{case}"
        );
    }
}

#[test]
fn input_root_supplies_the_tree_while_the_store_stays_beside_the_config() {
    let fixture = Fixture::new(&[("a", &["data"])]);
    fixture.write("checkout/produce.sh", PRODUCER);
    fixture.write("checkout/data", "from checkout");
    let args = [
        "--config",
        "project/Gihon.toml",
        "--input-root",
        "checkout",
        "build",
    ];
    success(command(&fixture.root, &args).output().unwrap());
    let tree = fixture.tree("a");
    assert!(
        tree.starts_with(fixture.path("project/.gihon/trees")),
        "{}",
        tree.display()
    );
    assert_eq!(fixture.listing("a"), ["./data", "./produce.sh"]);
    assert_eq!(
        fs::read_to_string(tree.join("data")).unwrap(),
        "from checkout"
    );
}
