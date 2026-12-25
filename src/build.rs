use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::process::Stdio;
use std::time::Instant;
use std::{sync::mpsc, thread};

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use crate::{Action, Artifact, Decision, Manifest, Project, Reason, SCHEMA, identity, inventory};

/// The attempt-specific list of producers is not part of the manifest pin.
#[derive(Debug, Serialize)]
pub struct Build {
    pub digest: String,
    pub manifest: Manifest,
    pub built: Vec<String>,
}

/// A successful build and what this attempt spent on it. Diagnostics describe
/// one run and never contribute to the manifest or any identity.
#[derive(Debug, Serialize)]
pub struct DiagnosedBuild {
    #[serde(flatten)]
    pub build: Build,
    pub diagnostics: Diagnostics,
}

#[derive(Debug, Serialize)]
pub struct Diagnostics {
    /// Elapsed time of the whole call, including planning and storing.
    pub total_ns: u64,
    /// Includes runner plan validation and decisions, before producer execution.
    pub planning_ns: u64,
    pub products: BTreeMap<String, ProductDiagnostics>,
    pub built_count: usize,
    pub reused_count: usize,
}

#[derive(Debug, Serialize)]
pub struct ProductDiagnostics {
    pub action: Action,
    /// Whether the input closure changed, as opposed to only the artifact.
    pub affected: bool,
    pub reasons: Vec<Reason>,
    pub guidance: Vec<&'static str>,
    /// Elapsed time of the producer process; null when nothing ran.
    pub producer_ns: Option<u64>,
}

impl ProductDiagnostics {
    fn decision(action: Action, affected: bool, reasons: Vec<Reason>) -> Self {
        let guidance = reasons
            .iter()
            .map(|reason| crate::explain::guidance(reason, false))
            .collect();
        Self {
            action,
            affected,
            reasons,
            guidance,
            producer_ns: None,
        }
    }
}

/// A caller may persist this event in its trusted run record. Neither the
/// store nor the most recent attempt is a source of trusted pins.
#[derive(Debug, Serialize)]
pub struct Checkpoint {
    pub product: String,
    pub digest: String,
}

#[derive(Debug)]
pub struct BuildOptions<'a> {
    pub jobs: usize,
    /// Independently trusted manifest or checkpoint pins for ordinary reuse.
    pub bases: &'a [String],
    /// Stop running producer groups on failure instead of draining them.
    pub fail_fast: bool,
    /// After a producer failure, run other branches and return an error at the end.
    pub keep_going: bool,
    /// Optional caller cancellation. The CLI binds it to signals or Windows console events.
    pub cancellation: Option<&'a crate::Cancellation>,
    /// Strict recovery: every recorded product must still match.
    pub resume: Option<&'a str>,
}

impl Default for BuildOptions<'_> {
    fn default() -> Self {
        Self {
            jobs: 1,
            bases: &[],
            fail_fast: false,
            keep_going: false,
            cancellation: None,
            resume: None,
        }
    }
}

struct Prepared {
    plan: crate::Plan,
    previous: Option<Manifest>,
    trees: BTreeMap<String, Vec<crate::Input>>,
}

impl Project {
    /// Run local producers. Without a base, reuse requires [`Project::with_local_reuse`].
    pub fn build(&self, base: Option<&str>) -> Result<Build> {
        let pin = base.map(str::to_owned);
        self.build_with(
            BuildOptions {
                bases: pin.as_slice(),
                ..Default::default()
            },
            |_| Ok(()),
        )
    }

    /// Emit a durable, dependency-closed checkpoint after each successful
    /// producer. The final result is ordered by the plan, not completion time.
    pub fn build_with(
        &self,
        options: BuildOptions<'_>,
        on_checkpoint: impl FnMut(&Checkpoint) -> Result<()>,
    ) -> Result<Build> {
        self.execute(options, on_checkpoint, None, None)
    }

    /// [`Project::build_with`], also reporting why each product was built or
    /// reused and how long this attempt and its producers took.
    pub fn build_diagnosed(
        &self,
        options: BuildOptions<'_>,
        on_checkpoint: impl FnMut(&Checkpoint) -> Result<()>,
    ) -> Result<DiagnosedBuild> {
        self.diagnosed(options, on_checkpoint, None, Instant::now())
    }

    pub(crate) fn diagnosed(
        &self,
        options: BuildOptions<'_>,
        on_checkpoint: impl FnMut(&Checkpoint) -> Result<()>,
        runner: Option<&crate::runner::Assignment<'_>>,
        start: Instant,
    ) -> Result<DiagnosedBuild> {
        let mut diagnostics = Diagnostics {
            total_ns: 0,
            planning_ns: 0,
            built_count: 0,
            reused_count: 0,
            products: BTreeMap::new(),
        };
        let build = self
            .execute(
                options,
                on_checkpoint,
                runner,
                Some((&mut diagnostics, start)),
            )
            .with_context(|| format!("attempt failed after {} ns", nanos(start)))?;
        diagnostics.total_ns = nanos(start);
        diagnostics.built_count = build.built.len();
        diagnostics.reused_count = diagnostics.products.len() - build.built.len();
        Ok(DiagnosedBuild { build, diagnostics })
    }

    pub(crate) fn preflight_assignment(
        &self,
        options: &BuildOptions<'_>,
        runner: &crate::runner::Assignment<'_>,
    ) -> Result<crate::Plan> {
        self.validate_attempt(options, Some(runner))?;
        let prepared = self.prepare_attempt(options, Some(runner))?;
        ensure!(
            !options
                .cancellation
                .is_some_and(crate::Cancellation::is_cancelled),
            "build cancelled"
        );
        Ok(prepared.plan)
    }

    fn validate_attempt(
        &self,
        options: &BuildOptions<'_>,
        runner: Option<&crate::runner::Assignment<'_>>,
    ) -> Result<()> {
        ensure!(options.jobs > 0, "jobs must be positive");
        ensure!(
            !(options.fail_fast && options.keep_going),
            "fail-fast and keep-going are mutually exclusive"
        );
        ensure!(
            !options
                .cancellation
                .is_some_and(crate::Cancellation::is_cancelled),
            "build cancelled"
        );
        if runner.is_none() {
            for (name, product) in &self.products {
                ensure!(
                    product.requires.is_empty(),
                    "{name} has runner requirements; use schedule and run with the required capabilities"
                );
            }
        }
        Ok(())
    }

    fn prepare_attempt(
        &self,
        options: &BuildOptions<'_>,
        runner: Option<&crate::runner::Assignment<'_>>,
    ) -> Result<Prepared> {
        let bases = if let Some(pin) = options.resume {
            ensure!(
                options.bases.is_empty(),
                "base and resume are mutually exclusive"
            );
            let checkpoint = self.store.checkpoint(&self.name, pin)?;
            for name in checkpoint.artifacts.keys() {
                ensure!(
                    self.products.contains_key(name),
                    "unselected checkpoint product {name}"
                );
            }
            vec![checkpoint]
        } else {
            self.load_bases(options.bases)?
        };
        let resume_count = options.resume.map(|_| bases[0].artifacts.len());
        let mut trees = BTreeMap::new();
        let (plan, previous) = self
            .compare_on(bases, runner, |name, files| {
                if self.products[name].isolated {
                    trees.insert(name.to_owned(), files);
                }
            })
            .context("planning before production")?;
        if let Some(expected) = resume_count {
            // Resume supplies exactly one checkpoint and no other reuse source.
            ensure!(
                plan.products
                    .values()
                    .filter(|d| d.action == Action::Reuse)
                    .count()
                    == expected,
                "stale or unavailable checkpoint product"
            );
        }
        // Validate every assigned build before dispatching the first one.
        // Probes already prepared their trees. Release each lock here: the
        // producer must refresh and lock its own tree again when it starts.
        #[cfg(unix)]
        if runner.is_some() {
            for (name, files) in &trees {
                let product = &self.products[name];
                if product.tools.is_empty() {
                    self.store
                        .input_tree(&self.root, &self.name, name, files, &product.empty_files)
                        .with_context(|| format!("preparing isolated inputs for {name}"))?;
                }
            }
        }
        Ok(Prepared {
            plan,
            previous,
            trees,
        })
    }

    fn execute(
        &self,
        options: BuildOptions<'_>,
        mut on_checkpoint: impl FnMut(&Checkpoint) -> Result<()>,
        runner: Option<&crate::runner::Assignment<'_>>,
        measured: Option<(&mut Diagnostics, Instant)>,
    ) -> Result<Build> {
        self.validate_attempt(&options, runner)?;
        // Windows always needs a Job Object to contain producer descendants.
        // On Unix an ordinary library build shares the caller's foreground group.
        let local = ((cfg!(windows) || options.fail_fast) && options.cancellation.is_none())
            .then(crate::Cancellation::new);
        let cancellation = options.cancellation.or(local.as_ref());
        let cancelled = || cancellation.is_some_and(crate::Cancellation::is_cancelled);
        let _guard = self.store.writer_guard()?;
        let Prepared {
            mut plan,
            mut previous,
            mut trees,
        } = self.prepare_attempt(&options, runner)?;
        let mut artifacts = BTreeMap::new();
        let mut built = Vec::new();
        let mut reports = measured.map(|(diagnostics, start)| {
            diagnostics.planning_ns = nanos(start);
            &mut diagnostics.products
        });
        let measure = reports.is_some();
        for name in plan.order {
            if plan.products[&name].action == Action::Reuse {
                artifacts.insert(
                    name.clone(),
                    previous.as_mut().unwrap().artifacts.remove(&name).unwrap(),
                );
                let decision = plan.products.remove(&name).unwrap();
                if let Some(products) = &mut reports {
                    products.insert(
                        name,
                        ProductDiagnostics::decision(
                            decision.action,
                            decision.affected,
                            decision.reasons,
                        ),
                    );
                }
            } else {
                built.push(name);
            }
        }
        let mut manifest = Manifest {
            schema: SCHEMA,
            project: self.name.clone(),
            artifacts,
        };
        let mut last = None;
        let mut failure = None;
        let mut branch_failure = None;
        let rank = |index: usize| {
            (
                std::cmp::Reverse(self.products[&built[index]].priority),
                index,
            )
        };
        let mut ready = BTreeSet::new();
        let mut consumers: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        let mut remaining = vec![0usize; built.len()];
        for (index, name) in built.iter().enumerate() {
            for dependency in &self.products[name].dependencies {
                if plan.products.contains_key(dependency) {
                    consumers.entry(dependency).or_default().push(index);
                    remaining[index] += 1;
                }
            }
            if remaining[index] == 0 {
                ready.insert(rank(index));
            }
        }

        thread::scope(|scope| {
            let (tx, rx) = mpsc::channel();
            let mut active = 0;
            loop {
                if cancelled() {
                    failure.get_or_insert_with(|| anyhow::anyhow!("build cancelled"));
                } else if options.fail_fast && failure.is_some() {
                    cancellation
                        .expect("fail-fast has a cancellation owner")
                        .cancel();
                }
                // Drain completed results before admitting more work.
                let completed = rx.try_recv().ok();
                if completed.is_none()
                    && failure.is_none()
                    && active < options.jobs
                    && let Some((_, index)) = ready.pop_first()
                {
                    let name = &built[index];
                    let mut decision = plan.products.remove(name).unwrap();
                    let dependencies = decision
                        .dependencies
                        .keys()
                        .map(|dep| (dep.clone(), manifest.artifacts[dep].clone()))
                        .collect();
                    // The artifact does not record why it was built.
                    if let Some(products) = &mut reports {
                        let report = ProductDiagnostics::decision(
                            Action::Build,
                            decision.affected,
                            std::mem::take(&mut decision.reasons),
                        );
                        products.insert(name.clone(), report);
                    }
                    let sender = tx.clone();
                    let files = trees.remove(name);
                    let worker = thread::Builder::new().spawn_scoped(scope, move || {
                        // Forward panics too: the coordinator must never wait
                        // for a completion that a failed thread cannot send.
                        let result = std::panic::catch_unwind(|| {
                            self.produce(
                                name,
                                decision,
                                &dependencies,
                                measure,
                                files.as_deref(),
                                cancellation,
                            )
                            .with_context(|| format!("building {name}"))
                        });
                        let _ = sender.send((index, result));
                    });
                    match worker {
                        Ok(_) => active += 1,
                        Err(error) => {
                            failure =
                                Some(anyhow::Error::new(error).context(format!("starting {name}")))
                        }
                    }
                    continue;
                }
                if active == 0 {
                    break;
                }
                let (index, outcome) = completed.unwrap_or_else(|| rx.recv().unwrap());
                active -= 1;
                let name = &built[index];
                let result = outcome.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
                if options.keep_going
                    && let Err(error) = result
                {
                    // Only successful producers unlock their consumers. Store and
                    // checkpoint errors still stop admission, even in this mode.
                    branch_failure.get_or_insert(error);
                    continue;
                }
                let saved = result.and_then(|(artifact, producer_ns)| {
                    if let Some(products) = &mut reports {
                        products.get_mut(name).unwrap().producer_ns = producer_ns;
                    }
                    // Record only this producer, never the reused part of a checkpoint.
                    // Commit it before reporting progress or starting dependents.
                    if runner.is_none() {
                        self.store.remember(&artifact)?;
                    }
                    manifest.artifacts.insert(name.clone(), artifact);
                    let digest = self.store.save_checkpoint(&manifest)?;
                    let event = Checkpoint {
                        product: name.clone(),
                        digest,
                    };
                    last = Some(event);
                    on_checkpoint(last.as_ref().unwrap())
                });
                match saved {
                    Err(error) => {
                        failure.get_or_insert(error);
                    }
                    Ok(()) => {
                        if let Some(children) = consumers.remove(name.as_str()) {
                            for child in children {
                                remaining[child] -= 1;
                                if remaining[child] == 0 {
                                    ready.insert(rank(child));
                                }
                            }
                        }
                    }
                }
            }
        });
        if let Some(error) = failure.or(branch_failure) {
            return match last {
                Some(event) => Err(error.context(format!("checkpoint: {}", event.digest))),
                None => Err(error),
            };
        }
        debug_assert!(plan.products.is_empty());
        ensure!(!cancelled(), "build cancelled");
        let digest = self.store.save_manifest(&manifest)?;
        Ok(Build {
            digest,
            manifest,
            built,
        })
    }

    /// The artifact and the nanoseconds its producer process ran.
    fn produce(
        &self,
        name: &str,
        decision: Decision,
        artifacts: &BTreeMap<String, Artifact>,
        measure: bool,
        inputs: Option<&[crate::Input]>,
        cancellation: Option<&crate::Cancellation>,
    ) -> Result<(Artifact, Option<u64>)> {
        let product = &self.products[name];
        #[cfg(unix)]
        let tree = inputs
            .map(|files| {
                self.store
                    .input_tree(&self.root, &self.name, name, files, &product.empty_files)
            })
            .transpose()?;
        #[cfg(unix)]
        let cwd = tree
            .as_ref()
            .map_or(self.root.as_path(), |tree| tree.path());
        #[cfg(windows)]
        let cwd = {
            ensure!(
                inputs.is_none() && !product.isolated,
                "isolated product {name} cannot run on Windows"
            );
            self.root.as_path()
        };
        let scratch = tempfile::tempdir()?;
        let dir = inventory::canonicalize(scratch.path())?;
        let output = dir.join("output");
        if !product.outputs.is_empty() {
            std::fs::create_dir(&output)?;
        }
        let mut command = crate::tools::producer_command(cwd, &product.command[0])?;
        crate::tools::configure(&mut command, product);
        crate::evidence::configure(
            &mut command,
            product,
            decision.fingerprint.commit.as_deref(),
        );
        command
            .args(&product.command[1..])
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(io::stderr())
            .env("GIHON_OUTPUT", &output);
        let mut dependencies = BTreeMap::new();
        for dep in &product.dependencies {
            let artifact = &artifacts[dep];
            let path = dir.join(format!("dep-{dep}"));
            self.store.materialize(artifact, &path)?;
            command.env(format!("GIHON_DEP_{dep}"), path);
            dependencies.insert(dep.clone(), artifact.id.clone());
        }
        let check_tools = |when: &str| -> Result<()> {
            let (toolchain, settings) = crate::tools::discover(cwd, product)?;
            ensure!(
                toolchain == decision.fingerprint.toolchain
                    && settings == decision.fingerprint.settings,
                "toolchain or settings changed {when} production"
            );
            Ok(())
        };
        // The slot lock was released after planning, possibly before a long
        // dependency build. Recheck in the restored tree before production.
        if (product.isolated || product.verify.is_some() || product.commit_bound)
            && !product.tools.is_empty()
        {
            check_tools("before")?;
        }
        let start = measure.then(Instant::now);
        let status = match cancellation {
            Some(token) => token.status(&mut command)?,
            None => command.status().context("starting producer")?,
        };
        let producer_ns = start.map(nanos);
        ensure!(status.success(), "producer failed: {status}");
        let files = inventory::collect(&self.root, product, None)?;
        ensure!(
            identity(files)? == decision.fingerprint.inputs,
            "inputs changed during production"
        );
        if !product.tools.is_empty() || !product.environment.is_empty() {
            check_tools("during")?;
        }
        if product.verify.is_some() {
            crate::evidence::complete(&output, &decision, &dependencies)?;
        }
        let (digest, outputs) = self.store.save_outputs(&output, &product.outputs, None)?;
        let artifact = Artifact::new(decision, dependencies, digest, outputs, false)?;
        Ok((artifact, producer_ns))
    }
}

fn nanos(start: Instant) -> u64 {
    // u64 nanoseconds cover more than five centuries.
    start.elapsed().as_nanos() as u64
}
