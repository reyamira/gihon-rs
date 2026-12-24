//! The artifact endpoint records a run, not an attempt or a job. A reviewed
//! producer records the immutable upload ID in a short post-upload step name.
//! Do not infer this association from timestamps, latest jobs or artifact names.

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use super::{ActionsArgs, ArtifactRecord, Run};

pub(super) struct Producer<'a> {
    pub attempt: u64,
    pub job_id: u64,
    job_name: &'a str,
    step: &'a str,
    slot: &'a str,
    workflow: &'a str,
    pub workflow_digest: &'a str,
}

#[derive(Deserialize)]
struct Job {
    id: u64,
    run_id: u64,
    run_attempt: u64,
    head_sha: String,
    name: String,
    status: String,
    conclusion: Option<String>,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
struct Step {
    name: String,
    number: u64,
    status: String,
    conclusion: Option<String>,
}

impl Job {
    fn successful_step(&self, name: &str) -> Result<u64> {
        let mut matching = self.steps.iter().filter(|step| step.name == name);
        let step = matching
            .next()
            .context("required producer step is missing")?;
        ensure!(matching.next().is_none(), "ambiguous producer step");
        ensure!(
            step.status == "completed" && step.conclusion.as_deref() == Some("success"),
            "required producer step did not succeed"
        );
        Ok(step.number)
    }
}

impl<'a> Producer<'a> {
    pub fn pins(args: &'a ActionsArgs) -> Result<Option<Self>> {
        if !args.trusted {
            ensure!(
                !args.as_checkpoint
                    && args.producer_attempt.is_none()
                    && args.producer_job_id.is_none()
                    && args.producer_job.is_none()
                    && args.producer_step.is_none()
                    && args.producer_slot.is_none()
                    && args.workflow_sha256.is_none(),
                "producer pins and checkpoint receipt require trusted mode"
            );
            return Ok(None);
        }
        let producer = Self {
            attempt: args.producer_attempt.context("missing producer attempt")?,
            job_id: args.producer_job_id.context("missing producer job ID")?,
            job_name: args
                .producer_job
                .as_deref()
                .context("missing producer job name")?,
            step: args
                .producer_step
                .as_deref()
                .context("missing producer step name")?,
            slot: args
                .producer_slot
                .as_deref()
                .context("missing producer slot")?,
            workflow: args
                .workflow_path
                .as_deref()
                .context("missing workflow path")?,
            workflow_digest: args
                .workflow_sha256
                .as_deref()
                .context("missing trusted workflow digest")?,
        };
        ensure!(
            producer.attempt > 0 && producer.job_id > 0 && args.artifact_id > 0 && args.run_id > 0,
            "producer and artifact identifiers must be positive"
        );
        ensure!(
            !producer.job_name.trim().is_empty()
                && !producer.step.trim().is_empty()
                && !producer.step.starts_with("gihon-id-"),
            "invalid producer job or step"
        );
        let plain = |s: &str| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        };
        ensure!(plain(producer.slot), "invalid producer slot");
        let filename = producer
            .workflow
            .strip_prefix(".github/workflows/")
            .context("invalid workflow path")?;
        ensure!(
            plain(filename) && (filename.ends_with(".yml") || filename.ends_with(".yaml")),
            "invalid workflow filename"
        );
        crate::store::check_digest(producer.workflow_digest)?;
        Ok(Some(producer))
    }

    pub fn verify(&self, args: &ActionsArgs, artifact: &ArtifactRecord, run: &Run) -> Result<()> {
        ensure!(run.run_attempt == self.attempt, "wrong producer attempt");
        ensure!(
            artifact.name == format!("gihon-{}-{}-{}", run.id, self.attempt, self.slot),
            "wrong attempt-bound artifact name"
        );
        let path = format!(
            "repos/{}/contents/{}?ref={}",
            args.repo, self.workflow, args.head_sha
        );
        let workflow =
            args.response(&path, "workflow source", "application/vnd.github.raw+json")?;
        ensure!(
            crate::digest(&workflow) == self.workflow_digest,
            "untrusted workflow content"
        );

        let job: Job = args.query(
            &format!("repos/{}/actions/jobs/{}", args.repo, self.job_id),
            "producer job",
        )?;
        ensure!(
            job.id == self.job_id
                && job.name == self.job_name
                && job.run_id == run.id
                && job.run_attempt == self.attempt
                && job.head_sha == args.head_sha,
            "producer job does not match pinned identity, attempt or commit"
        );
        ensure!(
            job.status == "completed" && job.conclusion.as_deref() == Some("success"),
            "producer job did not succeed"
        );
        let produced = job.successful_step(self.step)?;
        let recorded = job.successful_step(&format!("gihon-id-{}-ok", artifact.id))?;
        ensure!(
            produced > 0 && recorded > produced,
            "upload receipt must follow the producer step"
        );
        Ok(())
    }
}
