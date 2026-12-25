//! `[defaults]` and `[files]` expand into ordinary product declarations.

#![cfg(unix)]

use std::fs;
use std::process::Command;

use gihon::Project;
use serde_json::Value;

const SHARED: &str = r#"
project = "demo"

[defaults]
toolchain = "cc-1"
target = "host"
isolated = true
environment = ["FLAVOR"]
tools = { shell = ["sh", "-c", "echo shared"], extra = ["sh", "-c", "echo extra"] }

[files]
code = ["lib", "main"]

[products.inherits]
requires = ["linux"]
tracked = ["main"]
tracked_groups = ["code"]
environment = ["MODE"]
command = ["true"]

[products.overrides]
requires = ["linux"]
tracked_groups = ["code"]
toolchain = "doc-1"
target = "portable"
isolated = false
environment = ["FLAVOR"]
tools = { shell = ["sh", "-c", "echo own"] }
command = ["true"]
"#;

const EXPLICIT: &str = r#"
project = "demo"

[products.inherits]
requires = ["linux"]
tracked = ["main", "lib"]
toolchain = "cc-1"
target = "host"
isolated = true
environment = ["FLAVOR", "MODE"]
tools = { shell = ["sh", "-c", "echo shared"], extra = ["sh", "-c", "echo extra"] }
command = ["true"]

[products.overrides]
requires = ["linux"]
tracked = ["lib", "main"]
toolchain = "doc-1"
target = "portable"
environment = ["FLAVOR"]
tools = { shell = ["sh", "-c", "echo own"], extra = ["sh", "-c", "echo extra"] }
command = ["true"]
"#;

#[test]
fn shared_declarations_keep_the_identities_of_explicit_ones() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for file in ["lib", "main"] {
        fs::write(root.join(file), file).unwrap();
    }
    for args in [["init", "--quiet"], ["add", "."]] {
        let status = Command::new("git").arg("-C").arg(root).args(args).status();
        assert!(status.unwrap().success());
    }
    // `requires` puts the whole resolved declaration into each fingerprint.
    let products = |config: &str| -> Value {
        let file = root.join("Gihon.toml");
        fs::write(&file, config).unwrap();
        let plan = Project::open(file).unwrap().plan(None).unwrap();
        serde_json::to_value(plan.products).unwrap()
    };

    let explicit = products(EXPLICIT);
    assert_eq!(products(SHARED), explicit);
    // A group's name is not part of any identity.
    assert_eq!(products(&SHARED.replace("code", "sources")), explicit);
}

#[test]
fn invalid_shared_declarations_are_named() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("Gihon.toml");
    for (from, to, expected) in [
        (
            r#"tracked_groups = ["code"]"#,
            r#"tracked_groups = ["absent"]"#,
            r#"product inherits: unknown file group "absent""#,
        ),
        (
            r#"tracked_groups = ["code"]"#,
            r#"tracked_groups = "code""#,
            "product inherits: invalid tracked_groups",
        ),
        (r#"toolchain = "cc-1""#, "", "missing field `toolchain`"),
        (
            r#"environment = ["FLAVOR"]"#,
            r#"environment = ["FLAVOR", "FLAVOR"]"#,
            "duplicate environment variable in defaults",
        ),
        (
            r#"environment = ["MODE"]"#,
            r#"environment = ["MODE", "MODE"]"#,
            "duplicate environment variable",
        ),
        (
            "[defaults]",
            "[defaults]\nsettings = {}",
            "unknown field `settings`",
        ),
        (
            r#"environment = ["MODE"]"#,
            "tracked_group = []",
            "unknown field `tracked_group`",
        ),
    ] {
        fs::write(&file, SHARED.replacen(from, to, 1)).unwrap();
        let error = format!("{:#}", Project::open(&file).err().expect(expected));
        assert!(error.contains(expected), "{expected:?} not in {error:?}");
    }
}
