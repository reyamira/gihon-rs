//! `empty_files`: zero-length files that an isolated product's input tree holds in
//! addition to its real inputs, without reading anything from the sources.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use anyhow::Result;
use gihon::{Inventory, Project};
use tempfile::TempDir;

/// Records where it started and the type and size of everything it found there.
const PRODUCER: &str = r#"pwd -P > "$1/pwd"
find . -mindepth 1 \( -type d -printf 'd %P\n' -o -printf '%y %s %P\n' \) | LC_ALL=C sort > "$1/list"
: > "$GIHON_OUTPUT""#;

/// A project with one product, beside a producer log and files that are none of
/// its business, all in one disposable directory.
struct Fixture {
    _dir: TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let fixture = Self {
            root: dir.path().canonicalize().unwrap(),
            _dir: dir,
        };
        fs::create_dir(fixture.path("log")).unwrap();
        fixture.write("project/data", "data");
        fixture.write("project/dir/real", "real");
        fixture.write("victim/precious", "precious");
        fixture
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

    /// `keys` are further lines of the product's table.
    fn configure(&self, generated: &[&str], keys: &str) {
        let log = self.path("log");
        let command = ["sh", "-c", PRODUCER, "sh", log.to_str().unwrap()];
        self.write(
            "project/Gihon.toml",
            &format!(
                "project = \"demo\"\n[products.a]\ngenerated = {generated:?}\n\
                 command = {command:?}\ntoolchain = \"sh\"\ntarget = \"host\"\n{keys}\n"
            ),
        );
    }

    fn declare(&self, generated: &[&str], empty_files: &[&str]) {
        self.configure(
            generated,
            &format!("isolated = true\nempty_files = {empty_files:?}"),
        );
    }

    fn open(&self) -> Result<Project> {
        Project::open(self.path("project/Gihon.toml"))
    }

    fn inventory(&self) -> Result<Inventory> {
        self.open()?.inventory()
    }

    fn key(&self) -> String {
        let plan = self.open().unwrap().plan(None).unwrap();
        plan.products["a"].key.clone()
    }

    /// Runs the producer and returns the tree it ran in and what it found there.
    fn build(&self) -> (PathBuf, Vec<String>) {
        self.open().unwrap().build(None).unwrap();
        let tree = PathBuf::from(self.read("log/pwd").trim_end());
        let listing = self.read("log/list").lines().map(str::to_owned).collect();
        (tree, listing)
    }

    /// The configuration fails by the time of the inventory, and nothing runs.
    fn assert_rejected(&self, case: &str) {
        assert!(self.inventory().is_err(), "inventory accepted {case}");
        let built = self.open().and_then(|project| project.build(None));
        assert!(built.is_err(), "build accepted {case}");
        assert!(!self.path("log/pwd").exists(), "{case}: producer ran");
    }
}

fn assert_blank(path: &Path) {
    let metadata = fs::symlink_metadata(path).unwrap();
    assert!(metadata.is_file(), "{} is not a file", path.display());
    assert_eq!(metadata.len(), 0, "{}", path.display());
    assert_eq!(
        metadata.permissions().mode() & 0o7777,
        0o644,
        "{}",
        path.display()
    );
}

#[test]
fn preflight_checks_isolation_without_a_tool_probe_or_producer() {
    let fixture = Fixture::new();
    fixture.configure(
        &["data"],
        r#"
isolated = true
empty_files = ["blank"]
dependencies = ["first"]
[products.first]
generated = ["data"]
command = ["sh", "-ec", 'touch started; echo result > "$GIHON_OUTPUT"']
toolchain = "sh"
target = "host"
"#,
    );
    let project = fixture.open().unwrap();
    let plan = project.execution_plan().unwrap();
    let check = || project.preflight(&plan, &[], &[], Default::default());
    let trees = fixture.path("project/.gihon/trees");
    fs::create_dir_all(trees.parent().unwrap()).unwrap();
    fs::write(&trees, "not a directory").unwrap();
    assert!(format!("{:#}", check().unwrap_err()).contains("preparing isolated inputs for a"));
    let error = project
        .run(&plan, &[], &[], Default::default(), |_| {
            panic!("unexpected checkpoint")
        })
        .unwrap_err();
    assert!(format!("{error:#}").contains("preparing isolated inputs for a"));
    assert!(!fixture.path("project/started").exists());
    fs::remove_file(&trees).unwrap();
    assert_eq!(check().unwrap().products["a"].action, gihon::Action::Build);
    let slot = fs::read_dir(trees).unwrap().next().unwrap().unwrap().path();
    assert_blank(&slot.join("inputs/blank"));
    assert!(!fixture.path("log/pwd").exists());
}

#[test]
fn producer_gets_zero_length_files_that_are_not_source_inputs() {
    let fixture = Fixture::new();
    // None of these, nor their parents, exist in the sources, except `dir`.
    // `a.b` sorts between `a` and `a/`, and prefixes are not ancestors.
    let empty = ["blank", "deep/er/est", "dir/blank", "a.b", "a/b", "dat"];
    fixture.declare(&["data", "dir/real"], &empty);
    let (tree, listing) = fixture.build();
    assert_eq!(
        listing,
        [
            "d a",
            "d deep",
            "d deep/er",
            "d dir",
            "f 0 a.b",
            "f 0 a/b",
            "f 0 blank",
            "f 0 dat",
            "f 0 deep/er/est",
            "f 0 dir/blank",
            "f 4 data",
            "f 4 dir/real",
        ]
    );
    for path in empty {
        assert_blank(&tree.join(path));
        assert!(!fixture.path("project").join(path).exists(), "{path}");
    }

    let inventory = fixture.inventory().unwrap();
    let files: Vec<_> = inventory.products["a"]
        .files
        .iter()
        .map(|file| file.path.as_str())
        .collect();
    assert_eq!(files, ["data", "dir/real"]);
}

#[test]
fn whatever_the_sources_hold_at_those_paths_stays_out_and_untouched() {
    let fixture = Fixture::new();
    fixture.write("project/undeclared", "secret");
    let project = fixture.path("project");
    let victim = fixture.path("victim/precious");
    symlink(&victim, project.join("link")).unwrap();
    symlink(fixture.path("victim"), project.join("linked")).unwrap();
    fs::hard_link(&victim, project.join("hard")).unwrap();
    let empty = ["undeclared", "link", "linked/precious", "hard"];
    fixture.declare(&["data"], &empty);

    let key = fixture.key();
    let (tree, _) = fixture.build();
    for path in empty {
        assert_blank(&tree.join(path));
        // As a producer would: in place, which reaches anything linked to the file.
        fs::write(tree.join(path), "scribble").unwrap();
    }
    assert_eq!(fixture.read("project/undeclared"), "secret");
    assert_eq!(fixture.read("victim/precious"), "precious");
    assert!(project.join("link").is_symlink());

    // Source content at an empty path is no input.
    fixture.write("project/undeclared", "changed");
    assert_eq!(fixture.key(), key);
    let (tree, _) = fixture.build();
    for path in empty {
        assert_blank(&tree.join(path));
    }
    assert_eq!(fixture.read("victim/precious"), "precious");
}

#[test]
fn tampered_files_are_blank_again_without_writing_through_links() {
    /// Damages the file at the given path of the tree.
    type Tamper = fn(&Fixture, &Path);
    let cases: [(&str, Tamper); 7] = [
        ("content", |_, file| fs::write(file, "stale").unwrap()),
        ("mode", |_, file| {
            fs::set_permissions(file, fs::Permissions::from_mode(0o000)).unwrap();
        }),
        ("removed", |_, file| fs::remove_file(file).unwrap()),
        ("directory", |_, file| {
            fs::remove_file(file).unwrap();
            fs::create_dir(file).unwrap();
            fs::write(file.join("junk"), "junk").unwrap();
        }),
        ("symlink", |fixture, file| {
            fs::remove_file(file).unwrap();
            symlink(fixture.path("victim/precious"), file).unwrap();
        }),
        ("hard link", |fixture, file| {
            fs::remove_file(file).unwrap();
            fs::hard_link(fixture.path("victim/precious"), file).unwrap();
        }),
        ("parent replaced by a link", |fixture, file| {
            let parent = file.parent().unwrap();
            fs::remove_dir_all(parent).unwrap();
            symlink(fixture.path("victim"), parent).unwrap();
        }),
    ];
    for (case, tamper) in cases {
        let fixture = Fixture::new();
        fixture.declare(&["data"], &["nested/precious"]);
        let (tree, expected) = fixture.build();
        let file = tree.join("nested/precious");
        tamper(&fixture, &file);

        let (again, listing) = fixture.build();
        assert_eq!(again, tree, "{case}");
        assert_eq!(listing, expected, "{case}");
        assert_blank(&file);
        assert_eq!(fixture.read("victim/precious"), "precious", "{case}");
    }
}

#[test]
fn the_tree_follows_the_declaration_between_builds() {
    let fixture = Fixture::new();
    fixture.declare(&["data"], &["x/y/z"]);
    fixture.build();

    // A directory becomes a file, and the old entries are gone.
    fixture.declare(&["data"], &["x"]);
    assert_eq!(fixture.build().1, ["f 0 x", "f 4 data"]);

    // A file becomes a directory.
    fixture.declare(&["data"], &["x/y"]);
    assert_eq!(fixture.build().1, ["d x", "f 0 x/y", "f 4 data"]);

    // An input becomes blank although the source still has content, and back.
    fixture.declare(&["dir/real"], &["data"]);
    assert_eq!(fixture.build().1, ["d dir", "f 0 data", "f 4 dir/real"]);
    assert_eq!(fixture.read("project/data"), "data");
    fixture.declare(&["data"], &[]);
    assert_eq!(fixture.build().1, ["f 4 data"]);
}

#[test]
fn keys_depend_on_the_set_of_paths_and_not_on_their_order() {
    let fixture = Fixture::new();
    fixture.configure(&["data"], "isolated = true");
    let without = fixture.key();
    fixture.declare(&["data"], &[]);
    assert_eq!(fixture.key(), without);

    fixture.declare(&["data"], &["one", "two/three"]);
    let key = fixture.key();
    assert_ne!(key, without);
    let base = fixture.open().unwrap().build(None).unwrap().digest;

    fixture.declare(&["data"], &["two/three", "one"]);
    assert_eq!(fixture.key(), key);
    let reordered = fixture.open().unwrap().build(Some(&base)).unwrap();
    assert!(reordered.built.is_empty());

    for changed in [
        &["one", "two/four"][..],
        &["one"],
        &["one", "two/three", "four"],
    ] {
        fixture.declare(&["data"], changed);
        assert_ne!(fixture.key(), key, "{changed:?}");
    }
    let renamed = fixture.open().unwrap().build(Some(&base)).unwrap();
    assert_eq!(renamed.built, ["a"]);
}

#[test]
fn colliding_and_duplicate_paths_are_rejected() {
    let cases: [(&str, &[&str], &[&str]); 7] = [
        ("an input", &["data"], &["data"]),
        ("below an input", &["data"], &["data/child"]),
        ("an ancestor of an input", &["dir/real"], &["dir"]),
        (
            "an ancestor of an input, not adjacent in order",
            &["dir/real"],
            &["dir", "dir.b"],
        ),
        ("a duplicate", &["data"], &["a/b", "c", "a/b"]),
        ("an ancestor of another", &["data"], &["a/b", "a"]),
        (
            "an ancestor of another, not adjacent in order",
            &["data"],
            &["a", "a.b", "a/b"],
        ),
    ];
    for (case, generated, empty_files) in cases {
        let fixture = Fixture::new();
        fixture.declare(generated, &[]);
        fixture.inventory().unwrap();
        fixture.declare(generated, empty_files);
        fixture.assert_rejected(case);
    }
}

#[test]
fn unsafe_paths_are_rejected() {
    let fixture = Fixture::new();
    fixture.declare(&["data"], &["safe"]);
    fixture.inventory().unwrap();
    let absolute = fixture.path("victim/precious");
    for path in [
        "",
        ".",
        "..",
        "../victim/precious",
        "a/../../victim/precious",
        absolute.to_str().unwrap(),
        "./a",
        "a/./b",
        "a//b",
        "a/",
        ".git",
        "a/.git/config",
        "a\\b",
    ] {
        fixture.declare(&["data"], &["safe", path]);
        fixture.assert_rejected(&format!("{path:?}"));
    }
    assert_eq!(fixture.read("victim/precious"), "precious");
}

#[test]
fn a_product_that_is_not_isolated_cannot_declare_them() {
    let fixture = Fixture::new();
    fixture.declare(&["data"], &["blank"]);
    fixture.inventory().unwrap();
    for isolation in ["", "isolated = false"] {
        fixture.configure(
            &["data"],
            &format!("{isolation}\nempty_files = [\"blank\"]"),
        );
        fixture.assert_rejected(isolation);
    }
    assert!(!fixture.path("project/blank").exists());
}
