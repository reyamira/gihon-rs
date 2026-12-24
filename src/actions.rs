//! Fetch one exact GitHub Actions artifact and verify the bundle it carries.
//!
//! All API access goes through `gh api`, which owns authentication. Nothing
//! that `gh` or `unzip` prints is repeated in errors or reports. Without
//! [`ActionsArgs::trusted`] the bundle is verified in a disposable store.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};

use anyhow::{Context, Result, ensure};
use clap::Args;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{Store, Transfer};

mod producer;
use producer::Producer;

/// Events whose workflow definition and source come from the repository itself.
/// Pull request and `workflow_run` events can carry foreign code.
const TRUSTED_EVENTS: [&str; 4] = ["push", "workflow_dispatch", "schedule", "release"];

/// Every value is an expectation from the caller, not from the artifact.
#[derive(Debug, Clone, Args)]
pub struct ActionsArgs {
    /// Repository that ran the workflow and holds the artifact, as OWNER/NAME.
    #[arg(long)]
    pub repo: String,
    /// Exact immutable artifact ID, for example upload-artifact's `artifact-id`.
    #[arg(long)]
    pub artifact_id: u64,
    /// Workflow run that produced the artifact.
    #[arg(long)]
    pub run_id: u64,
    /// Full lowercase commit ID that the run checked out.
    #[arg(long)]
    pub head_sha: String,
    /// SHA-256 of the downloaded zip, for example `artifact-digest`.
    #[arg(long)]
    pub archive_sha256: String,
    /// Expected Gihon project identity.
    #[arg(long)]
    pub project: String,
    /// Trusted subset manifest pin, as printed by `gihon export`.
    #[arg(long)]
    pub manifest: String,
    /// Exactly the products that were exported. Dependencies are included.
    #[arg(long = "product", required = true)]
    pub products: Vec<String>,
    /// Name of the only file in the artifact.
    #[arg(long, default_value = "gihon.bundle")]
    pub entry: String,
    /// Limit for the downloaded zip and for the extracted bundle, each.
    #[arg(long, default_value_t = 4 << 30)]
    pub max_bytes: u64,
    /// Require a trusted origin and publish into the store. Without this the
    /// bundle is only inspected and the store is not touched.
    #[arg(long, requires_all = ["workflow_id", "workflow_path", "trusted_refs", "workflow_sha256", "producer_attempt", "producer_job_id", "producer_job", "producer_step", "producer_slot"])]
    pub trusted: bool,
    /// Numeric ID of the only workflow allowed to produce the artifact.
    #[arg(long)]
    pub workflow_id: Option<u64>,
    /// Path of that workflow, such as `.github/workflows/build.yml`.
    #[arg(long)]
    pub workflow_path: Option<String>,
    /// Allowed branch or release tag name. Repeat for several.
    #[arg(long = "trusted-ref")]
    pub trusted_refs: Vec<String>,
    /// SHA-256 of independently reviewed workflow YAML at the pinned commit.
    #[arg(long, requires = "trusted")]
    pub workflow_sha256: Option<String>,
    /// Exact attempt that produced the upload, not the latest retry.
    #[arg(long, requires = "trusted")]
    pub producer_attempt: Option<u64>,
    /// Numeric GitHub Actions job ID within the producing attempt.
    #[arg(long, requires = "trusted")]
    pub producer_job_id: Option<u64>,
    /// Exact displayed job name, including matrix values.
    #[arg(long, requires = "trusted")]
    pub producer_job: Option<String>,
    /// Exact successful step name that produced the bundle before upload.
    #[arg(long, requires = "trusted")]
    pub producer_step: Option<String>,
    /// Unique job or matrix label used in the attempt-specific artifact name.
    #[arg(long, requires = "trusted")]
    pub producer_slot: Option<String>,
    /// Store only a checkpoint. Allows a successful job of a failed attempt.
    #[arg(long, requires = "trusted")]
    pub as_checkpoint: bool,
    /// GitHub CLI executable.
    #[arg(long, default_value = "gh")]
    pub gh: PathBuf,
}

/// Verified origin and contents of one artifact.
#[derive(Debug, Serialize)]
pub struct ActionsReport {
    /// Whether origin checks passed and the bundle entered the caller's store.
    pub trusted: bool,
    pub repository: String,
    pub artifact_id: u64,
    pub artifact_name: String,
    pub run_id: u64,
    pub run_attempt: u64,
    pub run_conclusion: Option<String>,
    pub producer_job_id: Option<u64>,
    pub workflow_sha256: Option<String>,
    /// Checkpoints do not certify a completed plan or authorize a release.
    pub as_checkpoint: bool,
    pub workflow_id: u64,
    pub workflow_path: String,
    pub event: String,
    pub head_ref: Option<String>,
    pub head_sha: String,
    pub archive_sha256: String,
    pub transfer: Transfer,
}

#[derive(Deserialize)]
struct ArtifactRecord {
    id: u64,
    name: String,
    expired: bool,
    digest: Option<String>,
    workflow_run: ArtifactRun,
}

#[derive(Deserialize)]
struct ArtifactRun {
    id: u64,
    repository_id: u64,
    head_repository_id: u64,
    head_sha: String,
}

#[derive(Deserialize)]
struct Run {
    id: u64,
    run_attempt: u64,
    workflow_id: u64,
    path: String,
    head_sha: String,
    head_branch: Option<String>,
    event: String,
    status: String,
    conclusion: Option<String>,
    repository: Repository,
    /// Null after a fork has been deleted.
    head_repository: Option<Repository>,
}

#[derive(Deserialize)]
struct Repository {
    id: u64,
    full_name: String,
}

impl ActionsArgs {
    /// Download, verify and, only when [`Self::trusted`], receive into `store`.
    pub fn receive(&self, store: &Store) -> Result<ActionsReport> {
        self.validate()?;
        let producer = Producer::pins(self)?;
        let base = format!("repos/{}/actions", self.repo);
        let artifact: ArtifactRecord = self.query(
            &format!("{base}/artifacts/{}", self.artifact_id),
            "artifact",
        )?;
        let endpoint = match &producer {
            Some(p) => format!("{base}/runs/{}/attempts/{}", self.run_id, p.attempt),
            None => format!("{base}/runs/{}", self.run_id),
        };
        let run: Run = self.query(&endpoint, "workflow run")?;
        self.check_origin(&artifact, &run)?;
        if let Some(producer) = &producer {
            producer.verify(self, &artifact, &run)?;
        }

        let work = tempfile::tempdir()?;
        let archive = work.path().join("artifact.zip");
        let actual = self.stream(
            self.api(
                &format!("{base}/artifacts/{}/zip", self.artifact_id),
                "application/vnd.github+json",
            ),
            &archive,
            "gh api artifact download",
        )?;
        ensure!(actual == self.archive_sha256, "archive digest mismatch");
        let bundle = work.path().join("bundle");
        self.unpack(&archive, &bundle)?;

        let inspection;
        let destination = if self.trusted {
            store
        } else {
            inspection = Store::new(work.path().join("inspection"));
            &inspection
        };
        let transfer = destination.receive_checked(
            &self.project,
            &self.manifest,
            &self.products,
            &bundle,
            self.as_checkpoint,
            |manifest| {
                for artifact in manifest.artifacts.values() {
                    if let Some(commit) = &artifact.fingerprint.commit {
                        ensure!(
                            commit == &self.head_sha,
                            "artifact provenance differs from the workflow commit"
                        );
                    }
                }
                Ok(())
            },
        )?;

        Ok(ActionsReport {
            trusted: self.trusted,
            repository: run.repository.full_name,
            artifact_id: artifact.id,
            artifact_name: artifact.name,
            run_id: run.id,
            run_attempt: run.run_attempt,
            run_conclusion: run.conclusion,
            producer_job_id: producer.as_ref().map(|p| p.job_id),
            workflow_sha256: self.workflow_sha256.clone(),
            as_checkpoint: self.as_checkpoint,
            workflow_id: run.workflow_id,
            workflow_path: run.path,
            event: run.event,
            head_ref: run.head_branch,
            head_sha: run.head_sha,
            archive_sha256: actual,
            transfer,
        })
    }

    /// Reject values that could change an endpoint or an `unzip` pattern.
    fn validate(&self) -> Result<()> {
        let plain = |name: &str| {
            !name.is_empty()
                && !name.starts_with('-')
                && name != "."
                && name != ".."
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        };
        ensure!(
            self.repo
                .split_once('/')
                .is_some_and(|(owner, name)| plain(owner) && plain(name)),
            "expected --repo OWNER/NAME"
        );
        ensure!(plain(&self.entry), "unsafe bundle entry name");
        crate::check_commit(&self.head_sha)?;
        crate::store::check_digest(&self.archive_sha256)?;
        crate::store::check_digest(&self.manifest)?;
        ensure!(
            !self.trusted
                || (self.workflow_id.is_some()
                    && self.workflow_path.is_some()
                    && !self.trusted_refs.is_empty()),
            "trusted receipt requires a workflow ID, workflow path and trusted ref"
        );
        Ok(())
    }

    fn check_origin(&self, artifact: &ArtifactRecord, run: &Run) -> Result<()> {
        ensure!(artifact.id == self.artifact_id, "wrong artifact");
        ensure!(!artifact.expired, "artifact has expired");
        ensure!(
            artifact
                .digest
                .as_deref()
                .and_then(|digest| digest.strip_prefix("sha256:"))
                == Some(self.archive_sha256.as_str()),
            "artifact record has a different digest"
        );
        ensure!(
            run.id == self.run_id && artifact.workflow_run.id == self.run_id,
            "artifact belongs to a different workflow run"
        );
        ensure!(
            run.head_sha == self.head_sha && artifact.workflow_run.head_sha == self.head_sha,
            "unexpected head commit"
        );
        ensure!(
            run.repository.full_name.eq_ignore_ascii_case(&self.repo)
                && artifact.workflow_run.repository_id == run.repository.id,
            "unexpected repository"
        );
        if let Some(id) = self.workflow_id {
            ensure!(run.workflow_id == id, "unexpected workflow ID");
        }
        if let Some(path) = &self.workflow_path {
            ensure!(&run.path == path, "unexpected workflow path");
        }
        if !self.trusted_refs.is_empty() {
            ensure!(
                run.head_branch
                    .as_ref()
                    .is_some_and(|head| self.trusted_refs.contains(head)),
                "untrusted ref"
            );
        }
        if self.trusted {
            ensure!(
                TRUSTED_EVENTS.contains(&run.event.as_str()),
                "untrusted workflow event"
            );
            ensure!(
                run.head_repository
                    .as_ref()
                    .is_some_and(|head| head.id == run.repository.id)
                    && artifact.workflow_run.head_repository_id == run.repository.id,
                "run source is a different repository"
            );
            ensure!(
                run.status == "completed"
                    && (run.conclusion.as_deref() == Some("success")
                        || (self.as_checkpoint && run.conclusion.as_deref() == Some("failure"))),
                "expected a successful attempt or explicit checkpoint recovery from a failed attempt"
            );
        }
        Ok(())
    }

    fn api(&self, endpoint: &str, accept: &str) -> Command {
        let mut command = Command::new(&self.gh);
        command
            .args(["api", "--method", "GET", "--hostname", "github.com"])
            .arg("-H")
            .arg(format!("Accept: {accept}"))
            .args(["-H", "X-GitHub-Api-Version: 2022-11-28"])
            .arg(endpoint)
            .env("GH_PROMPT_DISABLED", "1")
            .env_remove("GH_DEBUG");
        command
    }

    fn response(&self, endpoint: &str, what: &str, accept: &str) -> Result<Vec<u8>> {
        let output = self
            .api(endpoint, accept)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .context("running gh")?;
        succeeded(output.status, &format!("gh api {what} query"))?;
        Ok(output.stdout)
    }

    fn query<T: DeserializeOwned>(&self, endpoint: &str, what: &str) -> Result<T> {
        let bytes = self.response(endpoint, what, "application/vnd.github+json")?;
        // A parser message can quote the response, so it is not carried over.
        serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid {what} record"))
    }

    /// Stream a command's standard output into a new file of bounded size.
    fn stream(&self, mut command: Command, path: &Path, what: &str) -> Result<String> {
        let mut file = File::create_new(path)?;
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("starting {what}"))?;
        let digest = copy_bounded(&mut child, &mut file, self.max_bytes);
        if digest.is_err() {
            // The producer may be blocked on the pipe that is no longer read.
            let _ = child.kill();
        }
        let status = child.wait()?;
        let digest = digest.with_context(|| what.to_owned())?;
        succeeded(status, what)?;
        Ok(digest)
    }

    /// Require a single entry with the expected name and stream it to a path
    /// chosen here. No path from the archive reaches the filesystem.
    fn unpack(&self, archive: &Path, bundle: &Path) -> Result<()> {
        // Bound listing output too: a ZIP can hold many tiny files.
        let mut child = unzip()
            .arg("-Z1")
            .arg(archive)
            .stdout(Stdio::piped())
            .spawn()
            .context("running unzip")?;
        let mut listing = Vec::new();
        let limit = self.entry.len() as u64 + 2;
        let result = child
            .stdout
            .take()
            .unwrap()
            .take(limit)
            .read_to_end(&mut listing);
        if result.is_err() || listing.len() as u64 == limit {
            let _ = child.kill();
        }
        let status = child.wait()?;
        result?;
        ensure!(
            status.success() && listing.strip_suffix(b"\n") == Some(self.entry.as_bytes()),
            "artifact must contain exactly the expected bundle entry"
        );
        let mut command = unzip();
        command.arg("-p").arg(archive).arg(&self.entry);
        self.stream(command, bundle, "unzip extraction")?;
        Ok(())
    }
}

fn unzip() -> Command {
    let mut command = Command::new("unzip");
    for name in ["UNZIP", "UNZIPOPT", "ZIPINFO", "ZIPINFOOPT"] {
        command.env_remove(name);
    }
    command.stdin(Stdio::null()).stderr(Stdio::null());
    command
}

fn succeeded(status: ExitStatus, what: &str) -> Result<()> {
    ensure!(status.success(), "{what} failed ({status})");
    Ok(())
}

fn copy_bounded(child: &mut Child, file: &mut File, limit: u64) -> Result<String> {
    let source = child.stdout.take().context("missing output pipe")?;
    let mut writer = Hashing {
        file,
        hash: Sha256::new(),
    };
    let copied = io::copy(&mut source.take(limit.saturating_add(1)), &mut writer)?;
    ensure!(copied <= limit, "output exceeds --max-bytes");
    Ok(hex::encode(writer.hash.finalize()))
}

struct Hashing<'a> {
    file: &'a mut File,
    hash: Sha256,
}

impl Write for Hashing<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.file.write(bytes)?;
        self.hash.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}
