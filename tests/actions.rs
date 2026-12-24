//! `gh` is a local script serving fixed records; the zip and bundle are real.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use gihon::{ActionsArgs, Project, Store};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const CONFIG: &str = r#"
project = "demo"
[products.package]
commit_bound = true
generated = ["source"]
command = ["sh", "-c", 'cat source > "$GIHON_OUTPUT"']
toolchain = "cat-1"
target = "portable"
"#;

const GH: &str = r#"#!/bin/sh
dir=$(dirname "$0")
for endpoint; do :; done
case $endpoint in
    repos/acme/tool/actions/artifacts/7) cat "$dir/artifact.json" ;;
    repos/acme/tool/actions/artifacts/7/zip) cat "$dir/artifact.zip" ;;
    repos/acme/tool/actions/runs/9)
        if [ -f "$dir/latest.json" ]; then cat "$dir/latest.json"; else cat "$dir/run.json"; fi ;;
    repos/acme/tool/actions/runs/9/attempts/[12]) cat "$dir/run.json" ;;
    repos/acme/tool/actions/jobs/123) cat "$dir/job.json" ;;
    "repos/acme/tool/contents/.github/workflows/build.yml?ref=$(cat "$dir/head")")
        case "$*" in *vnd.github*raw*) cat "$dir/workflow.yml" ;; *) exit 1 ;; esac ;;
    *) echo "secret-token" >&2; echo "secret-body"; exit 1 ;;
esac
"#;

struct Fixture {
    dir: TempDir,
    args: ActionsArgs,
    artifact: Value,
    run: Value,
    job: Value,
}

fn run(command: &mut Command) {
    assert!(command.status().unwrap().success(), "{command:?}");
}

fn sha(path: &Path) -> String {
    hex::encode(Sha256::digest(fs::read(path).unwrap()))
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("source"), "payload").unwrap();
        fs::write(root.join("Gihon.toml"), CONFIG).unwrap();
        let project = Project::open(root.join("Gihon.toml"))
            .unwrap()
            .with_commit("a".repeat(40))
            .unwrap();
        let pin = project.build(None).unwrap().digest;
        let manifest = Store::new(root.join(".gihon"))
            .export(
                "demo",
                &pin,
                &["package".to_owned()],
                &root.join("gihon.bundle"),
            )
            .unwrap()
            .digest;
        // Let another process hold the write handle of the executable, so a
        // concurrent spawn cannot inherit it and make the script busy.
        fs::write(root.join("gh.source"), GH).unwrap();
        run(Command::new("install")
            .args(["-m", "755"])
            .arg(root.join("gh.source"))
            .arg(root.join("gh")));
        fs::write(root.join("workflow.yml"), "on: push\n").unwrap();
        let workflow_sha256 = sha(&root.join("workflow.yml"));
        let head = "a".repeat(40);
        let repository = json!({"id": 1, "full_name": "acme/tool"});
        let mut fixture = Self {
            args: ActionsArgs {
                repo: "acme/tool".into(),
                artifact_id: 7,
                run_id: 9,
                head_sha: head.clone(),
                archive_sha256: String::new(),
                project: "demo".into(),
                manifest,
                products: vec!["package".into()],
                entry: "gihon.bundle".into(),
                max_bytes: 1 << 20,
                trusted: true,
                workflow_id: Some(3),
                workflow_path: Some(".github/workflows/build.yml".into()),
                trusted_refs: vec!["main".into()],
                producer_attempt: Some(2),
                producer_job_id: Some(123),
                producer_job: Some("build (linux)".into()),
                producer_step: Some("build".into()),
                producer_slot: Some("linux".into()),
                workflow_sha256: Some(workflow_sha256),
                as_checkpoint: false,
                gh: root.join("gh"),
            },
            artifact: json!({
                "id": 7, "name": "gihon-9-2-linux", "expired": false,
                "workflow_run": {
                    "id": 9, "repository_id": 1, "head_repository_id": 1, "head_sha": head,
                },
            }),
            run: json!({
                "id": 9, "run_attempt": 2, "workflow_id": 3,
                "path": ".github/workflows/build.yml",
                "head_sha": head, "head_branch": "main", "event": "push",
                "status": "completed", "conclusion": "success",
                "repository": repository, "head_repository": repository,
            }),
            job: json!({
                "id": 123, "run_id": 9, "run_attempt": 2, "head_sha": head,
                "name": "build (linux)", "status": "completed", "conclusion": "success",
                "steps": [
                    step(1, "Set up job"), step(2, "build"),
                    step(3, "upload"), step(4, "gihon-id-7-ok"),
                ],
            }),
            dir,
        };
        fixture.zip(&["gihon.bundle"]);
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Replace the artifact and record its digest as the honest one.
    fn zip(&mut self, members: &[&str]) {
        let archive = self.path("artifact.zip");
        let _ = fs::remove_file(&archive);
        run(Command::new("zip")
            .current_dir(self.dir.path())
            .arg("-q")
            .arg(&archive)
            .args(members));
        self.args.archive_sha256 = sha(&archive);
        self.artifact["digest"] = json!(format!("sha256:{}", self.args.archive_sha256));
    }

    fn serve(&self) {
        fs::write(self.path("artifact.json"), self.artifact.to_string()).unwrap();
        fs::write(self.path("run.json"), self.run.to_string()).unwrap();
        fs::write(self.path("job.json"), self.job.to_string()).unwrap();
        fs::write(self.path("head"), self.run["head_sha"].as_str().unwrap()).unwrap();
    }

    /// Drop every pin that only promotion needs.
    fn inspect_only(&mut self) {
        let args = &mut self.args;
        args.trusted = false;
        args.workflow_id = None;
        args.workflow_path = None;
        args.trusted_refs.clear();
        args.producer_attempt = None;
        args.producer_job_id = None;
        args.producer_job = None;
        args.producer_step = None;
        args.producer_slot = None;
        args.workflow_sha256 = None;
    }

    fn steps(&mut self) -> &mut Vec<Value> {
        self.job["steps"].as_array_mut().unwrap()
    }

    fn rejects(&self, case: &str) {
        assert!(self.receive().is_err(), "accepted {case}");
        assert!(!self.path("trusted").exists(), "published: {case}");
    }

    fn receive(&self) -> anyhow::Result<gihon::ActionsReport> {
        self.serve();
        self.args.receive(&Store::new(self.path("trusted")))
    }
}

fn step(number: u64, name: &str) -> Value {
    json!({"number": number, "name": name, "status": "completed", "conclusion": "success"})
}

#[test]
fn a_trusted_artifact_is_published_and_recoverable() {
    let fixture = Fixture::new();
    let report = fixture.receive().unwrap();
    assert!(report.trusted);
    assert_eq!(report.transfer.digest, fixture.args.manifest);
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["as_checkpoint"], false);
    assert_eq!(json["run_conclusion"], "success");
    assert_eq!(json["producer_job_id"], 123);
    Store::new(fixture.path("trusted"))
        .recover(
            "demo",
            &fixture.args.manifest,
            "package",
            fixture.path("recovered"),
        )
        .unwrap();
    assert_eq!(fs::read(fixture.path("recovered")).unwrap(), b"payload");
}

#[test]
fn inspection_verifies_a_pull_request_artifact_without_touching_the_store() {
    let mut fixture = Fixture::new();
    fixture.inspect_only();
    fixture.run["event"] = json!("pull_request");
    let report = fixture.receive().unwrap();
    assert!(!report.trusted);
    assert_eq!(report.transfer.digest, fixture.args.manifest);
    assert!(!fixture.path("trusted").exists());

    fixture.args.manifest = "0".repeat(64);
    assert!(fixture.receive().is_err(), "inspection skipped the pin");
}

#[test]
fn foreign_origins_and_wrong_pins_publish_nothing() {
    type Change = fn(&mut Fixture);
    let cases: [(&str, Change); 17] = [
        ("pull request", |f| f.run["event"] = json!("pull_request")),
        ("pull request target", |f| {
            f.run["event"] = json!("pull_request_target")
        }),
        ("fork", |f| f.run["head_repository"]["id"] = json!(2)),
        ("other repository", |f| {
            f.run["repository"]["full_name"] = json!("evil/tool")
        }),
        ("failed run", |f| f.run["conclusion"] = json!("failure")),
        ("record of another attempt", |f| {
            f.run["run_attempt"] = json!(1)
        }),
        ("different package provenance", |f| {
            f.args.head_sha = "b".repeat(40);
            f.artifact["workflow_run"]["head_sha"] = json!(f.args.head_sha);
            f.run["head_sha"] = json!(f.args.head_sha);
            f.job["head_sha"] = json!(f.args.head_sha);
        }),
        ("other workflow", |f| f.run["workflow_id"] = json!(4)),
        ("other workflow path", |f| {
            f.run["path"] = json!(".github/workflows/other.yml")
        }),
        ("other ref", |f| f.run["head_branch"] = json!("feature")),
        ("other commit", |f| f.args.head_sha = "b".repeat(40)),
        ("other run", |f| {
            f.artifact["workflow_run"]["id"] = json!(10)
        }),
        ("expired", |f| f.artifact["expired"] = json!(true)),
        ("changed archive", |f| {
            let archive = f.path("artifact.zip");
            let mut bytes = fs::read(&archive).unwrap();
            bytes.push(0);
            fs::write(archive, bytes).unwrap();
        }),
        ("second entry", |f| f.zip(&["gihon.bundle", "source"])),
        ("other entry", |f| f.zip(&["source"])),
        ("oversize", |f| f.args.max_bytes = 16),
    ];
    for (case, change) in cases {
        let mut fixture = Fixture::new();
        change(&mut fixture);
        fixture.rejects(case);
    }
}

#[test]
fn an_earlier_attempt_is_received_while_the_latest_run_differs() {
    let fixture = Fixture::new();
    let mut latest = fixture.run.clone();
    latest["run_attempt"] = json!(3);
    latest["conclusion"] = json!("failure");
    fs::write(fixture.path("latest.json"), latest.to_string()).unwrap();
    let report = fixture.receive().unwrap();
    assert_eq!(report.run_attempt, 2);
    Store::new(fixture.path("trusted"))
        .manifest("demo", &fixture.args.manifest)
        .unwrap();
}

#[test]
fn mismatched_producer_pins_publish_nothing() {
    type Change = fn(&mut Fixture);
    let cases: &[(&str, Change)] = &[
        ("job from another attempt", |f| {
            f.job["run_attempt"] = json!(1)
        }),
        ("attempt pin without its job", |f| {
            f.args.producer_attempt = Some(1);
            f.run["run_attempt"] = json!(1);
            f.artifact["name"] = json!("gihon-9-1-linux");
        }),
        ("another job ID", |f| f.job["id"] = json!(124)),
        ("job of another run", |f| f.job["run_id"] = json!(10)),
        ("job of another commit", |f| {
            f.job["head_sha"] = json!("b".repeat(40))
        }),
        ("another job name", |f| {
            f.job["name"] = json!("build (macos)")
        }),
        ("failed job", |f| f.job["conclusion"] = json!("failure")),
        ("unfinished job", |f| f.job["status"] = json!("in_progress")),
        ("job without conclusion", |f| {
            f.job["conclusion"] = Value::Null
        }),
        ("artifact ID from an older upload", |f| {
            f.steps()[3]["name"] = json!("gihon-id-6-ok")
        }),
        ("truncated marker", |f| {
            f.steps()[3]["name"] = json!("gihon-id-7")
        }),
        ("artifact name of an older attempt", |f| {
            f.artifact["name"] = json!("gihon-9-1-linux")
        }),
        ("artifact name of another slot", |f| {
            f.artifact["name"] = json!("gihon-9-2-macos")
        }),
        ("stale artifact digest", |f| {
            f.artifact["digest"] = json!(format!("sha256:{}", "0".repeat(64)))
        }),
        ("missing producer step", |f| {
            f.steps().remove(1);
        }),
        ("renamed producer step", |f| {
            f.steps()[1]["name"] = json!("Build")
        }),
        ("skipped producer step", |f| {
            f.steps()[1]["conclusion"] = json!("skipped")
        }),
        ("failed producer step", |f| {
            f.steps()[1]["conclusion"] = json!("failure")
        }),
        ("unfinished producer step", |f| {
            f.steps()[1]["status"] = json!("in_progress")
        }),
        ("duplicate producer step", |f| {
            f.steps().push(step(5, "build"))
        }),
        ("missing ID step", |f| {
            f.steps().remove(3);
        }),
        ("skipped ID step", |f| {
            f.steps()[3]["conclusion"] = json!("skipped")
        }),
        ("duplicate ID step", |f| {
            f.steps().push(step(5, "gihon-id-7-ok"))
        }),
        ("reversed steps", |f| {
            f.steps()[1]["number"] = json!(4);
            f.steps()[3]["number"] = json!(2);
        }),
        ("changed workflow file", |f| {
            fs::write(f.path("workflow.yml"), "on: pull_request\n").unwrap()
        }),
    ];
    for (case, change) in cases {
        let mut fixture = Fixture::new();
        change(&mut fixture);
        fixture.rejects(case);
    }
}

#[test]
fn promotion_requires_every_pin() {
    type Change = fn(&mut ActionsArgs);
    let cases: [(&str, Change); 9] = [
        ("workflow ID", |a| a.workflow_id = None),
        ("workflow path", |a| a.workflow_path = None),
        ("trusted ref", |a| a.trusted_refs.clear()),
        ("producer attempt", |a| a.producer_attempt = None),
        ("producer job ID", |a| a.producer_job_id = None),
        ("producer job", |a| a.producer_job = None),
        ("producer step", |a| a.producer_step = None),
        ("producer slot", |a| a.producer_slot = None),
        ("workflow digest", |a| a.workflow_sha256 = None),
    ];
    for (case, change) in cases {
        let mut fixture = Fixture::new();
        change(&mut fixture.args);
        fixture.rejects(case);
    }
}

#[test]
fn a_successful_job_of_a_failed_attempt_is_only_a_checkpoint() {
    let mut fixture = Fixture::new();
    fixture.run["conclusion"] = json!("failure");
    fixture.rejects("failed run without --as-checkpoint");

    fixture.args.as_checkpoint = true;
    fixture.run["conclusion"] = json!("cancelled");
    fixture.rejects("cancelled attempt as checkpoint");
    fixture.run["conclusion"] = json!("failure");
    fixture.job["conclusion"] = json!("failure");
    fixture.rejects("failed job as checkpoint");

    fixture.job["conclusion"] = json!("success");
    let report = fixture.receive().unwrap();
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["as_checkpoint"], true);
    assert_eq!(json["run_conclusion"], "failure");
    assert_eq!(json["producer_job_id"], 123);
    let store = Store::new(fixture.path("trusted"));
    assert!(store.manifest("demo", &fixture.args.manifest).is_err());
    store
        .export_checkpoint(
            "demo",
            &report.transfer.digest,
            &fixture.args.products,
            &fixture.path("checkpoint.bundle"),
        )
        .unwrap();
}

#[test]
fn command_output_is_not_repeated_in_errors() {
    let mut fixture = Fixture::new();
    fixture.args.run_id = 8;
    let message = format!("{:?}", fixture.receive().unwrap_err());
    assert!(!message.contains("secret"), "{message}");
}

#[test]
fn cli_defaults_to_inspection_and_requires_every_pin_for_promotion() {
    let fixture = Fixture::new();
    fixture.serve();
    let args = &fixture.args;
    let command = |store: &str| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_gihon"));
        command
            .current_dir(fixture.dir.path())
            .args(["--store", store, "actions-receive"])
            .args(["--repo", &args.repo, "--artifact-id", "7", "--run-id", "9"])
            .args(["--head-sha", &args.head_sha])
            .args(["--archive-sha256", &args.archive_sha256])
            .args(["--project", "demo", "--manifest", &args.manifest])
            .args(["--product", "package", "--gh"])
            .arg(&args.gh);
        command
    };
    let report = |command: &mut Command| {
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let pins = [
        ["--workflow-id", "3"],
        ["--workflow-path", ".github/workflows/build.yml"],
        ["--trusted-ref", "main"],
        ["--producer-attempt", "2"],
        ["--producer-job-id", "123"],
        ["--producer-job", "build (linux)"],
        ["--producer-step", "build"],
        ["--producer-slot", "linux"],
        [
            "--workflow-sha256",
            args.workflow_sha256.as_deref().unwrap(),
        ],
    ];

    assert_eq!(report(&mut command("destination"))["trusted"], false);
    let checkpoint_only = command("destination")
        .arg("--as-checkpoint")
        .output()
        .unwrap();
    assert!(!checkpoint_only.status.success());
    for omitted in 0..pins.len() {
        let mut command = command("destination");
        command.arg("--trusted");
        for (index, pin) in pins.iter().enumerate() {
            if index != omitted {
                command.args(pin);
            }
        }
        let output = command.output().unwrap();
        assert!(!output.status.success(), "without {}", pins[omitted][0]);
    }
    assert!(!fixture.path("destination").exists());

    let promoted = report(
        command("destination")
            .arg("--trusted")
            .args(pins.as_flattened()),
    );
    assert_eq!(promoted["trusted"], true);
    assert_eq!(promoted["as_checkpoint"], false);
    Store::new(fixture.path("destination"))
        .manifest("demo", &args.manifest)
        .unwrap();

    let checkpoint = report(
        command("partial")
            .args(["--trusted", "--as-checkpoint"])
            .args(pins.as_flattened()),
    );
    assert_eq!(checkpoint["as_checkpoint"], true);
    assert!(
        Store::new(fixture.path("partial"))
            .manifest("demo", &args.manifest)
            .is_err()
    );
}
