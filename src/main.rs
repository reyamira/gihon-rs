use std::io::{self, Write};
use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use gihon::{BuildOptions, ExecutionPlan, Project, Store};
use serde::Serialize;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Product declarations.
    #[arg(long, global = true, default_value = "Gihon.toml")]
    config: PathBuf,
    /// Root for declared inputs and commands (default: configuration directory).
    #[arg(long, global = true)]
    input_root: Option<PathBuf>,
    /// Local artifact store (default: .gihon beside the declarations).
    #[arg(long, global = true)]
    store: Option<PathBuf>,
    /// Caller-verified full Git ID for commit-bound products only.
    #[arg(long, global = true)]
    commit: Option<String>,
    #[command(subcommand)]
    command: Operation,
}

#[derive(Args)]
struct Selection {
    /// Expected project identity. No checkout is read.
    #[arg(long)]
    project: String,
    /// Trusted source pin for export; independently trusted subset pin for receive.
    #[arg(
        long,
        required_unless_present = "checkpoint",
        conflicts_with = "checkpoint"
    )]
    manifest: Option<String>,
    /// Transfer completed work into the checkpoint namespace.
    #[arg(long)]
    checkpoint: Option<String>,
    /// Include each named product and all its dependencies.
    #[arg(long = "product", required = true)]
    products: Vec<String>,
}

#[derive(Args)]
struct PinnedPlan {
    /// Portable plan document from schedule.
    #[arg(long)]
    plan: PathBuf,
    /// Independently trusted SHA-256 of the plan.
    #[arg(long)]
    pin: String,
}

impl PinnedPlan {
    fn load(&self) -> Result<ExecutionPlan> {
        ExecutionPlan::load(&self.plan, &self.pin)
    }
}

#[derive(Args)]
struct Execution {
    /// Independently trusted manifest or checkpoint SHA-256. Repeat to combine.
    #[arg(long)]
    base: Vec<String>,
    /// Cancel active producer groups on the first failure.
    #[arg(long)]
    fail_fast: bool,
    /// Finish independent branches after producer failure, then exit with an error.
    #[arg(long, conflicts_with = "fail_fast")]
    keep_going: bool,
    #[arg(long = "product")]
    products: Vec<String>,
    #[arg(long, default_value_t = 1)]
    jobs: usize,
    /// Independently trusted partial checkpoint SHA-256. Reject stale inputs.
    #[arg(long, conflicts_with = "base")]
    resume: Option<String>,
    /// Create a new JSON Lines log of durable checkpoint pins.
    #[arg(long)]
    checkpoint_log: Option<PathBuf>,
}

impl Execution {
    fn options<'a>(&'a self, cancellation: &'a gihon::Cancellation) -> BuildOptions<'a> {
        BuildOptions {
            jobs: self.jobs,
            bases: &self.base,
            fail_fast: self.fail_fast,
            keep_going: self.keep_going,
            cancellation: Some(cancellation),
            resume: self.resume.as_deref(),
        }
    }

    fn execute(
        self,
        project: Project,
        diagnostics: bool,
        output: Option<PathBuf>,
        runner: Option<(ExecutionPlan, Vec<String>)>,
    ) -> Result<()> {
        let cancellation = gihon::Cancellation::for_signals()?;
        let delivery = output
            .as_deref()
            .map(|path| project.prepare_delivery(&self.products, path))
            .transpose()?;
        let options = self.options(&cancellation);
        let mut log = self
            .checkpoint_log
            .as_ref()
            .map(std::fs::File::create_new)
            .transpose()?;
        let record = |event: &gihon::Checkpoint| -> Result<()> {
            if let Some(file) = &mut log {
                serde_json::to_writer(&mut *file, event)?;
                writeln!(file)?;
                file.sync_all()?;
            }
            Ok(())
        };
        if let Some((plan, labels)) = runner {
            print_json(project.run(&plan, &self.products, &labels, options, record)?)
        } else if diagnostics {
            let result = project.build_diagnosed(options, record)?;
            if let Some(delivery) = delivery {
                delivery.write(&result.build.digest)?;
            }
            print_json(result)
        } else {
            let result = project.build_with(options, record)?;
            if let Some(delivery) = delivery {
                delivery.write(&result.digest)?;
            }
            print_json(result)
        }
    }
}

#[derive(Subcommand)]
enum Operation {
    /// Inspect a local store. Requires an explicit --store directory.
    Usage,
    /// Preview orphan removal. Requires an explicit --store directory.
    Cleanup {
        /// Remove only verified unreferenced objects.
        #[arg(long)]
        apply: bool,
        /// Require this trusted manifest to exist before treating any object as orphaned.
        #[arg(long = "manifest")]
        manifests: Vec<String>,
        /// Require this trusted checkpoint to exist as well.
        #[arg(long = "checkpoint")]
        checkpoints: Vec<String>,
    },
    /// Write only the selected closure. Send its returned digest separately.
    Export {
        #[command(flatten)]
        selection: Selection,
        #[arg(long)]
        output: PathBuf,
    },
    /// Verify the exact selected closure against the caller's trusted export digest.
    Receive {
        #[command(flatten)]
        selection: Selection,
        #[arg(long)]
        input: PathBuf,
    },
    /// List input files, digests and dependency edges.
    Inventory {
        /// Limit discovery to these products and their dependencies.
        #[arg(long = "product")]
        products: Vec<String>,
    },
    /// Explain affected products and local reuse without running producers.
    /// Tool probes can refresh isolated input trees, including for reuse.
    Plan {
        /// Trust earlier local producers in this store, including partial builds.
        #[arg(long, conflicts_with = "base")]
        local: bool,
        /// Include actionable explanations and dependency changes.
        #[arg(long)]
        explain: bool,
        /// Compare file paths with a saved inventory from the trusted base.
        #[arg(long, requires_all = ["base", "explain"])]
        prior_inventory: Option<PathBuf>,
        /// Independently trusted manifest or checkpoint SHA-256. Repeat to combine.
        #[arg(long)]
        base: Vec<String>,
        #[arg(long = "product")]
        products: Vec<String>,
    },
    /// Run declared local producers and record a successful manifest.
    Build {
        /// Trust earlier local producers in this store, including partial builds.
        #[arg(long, conflicts_with_all = ["base", "resume"])]
        local: bool,
        /// Write the requested single-file products by filename into a new directory.
        #[arg(long)]
        output: Option<PathBuf>,
        /// Include measured durations and reuse decisions outside the manifest.
        #[arg(long)]
        diagnostics: bool,
        #[command(flatten)]
        execution: Execution,
    },
    /// Pin a portable input graph without running any producer or version probe.
    Schedule {
        /// Report reusable results from each trusted manifest or checkpoint.
        #[arg(long)]
        base: Vec<String>,
        #[arg(long = "product")]
        products: Vec<String>,
        #[arg(long)]
        output: PathBuf,
    },
    /// Execute a pinned plan on this runner with measured decisions.
    Run {
        /// Check assignment, inputs, probes and isolation without running producers.
        #[arg(long, conflicts_with = "checkpoint_log")]
        preflight: bool,
        #[command(flatten)]
        plan: PinnedPlan,
        #[arg(long = "capability")]
        capabilities: Vec<String>,
        #[command(flatten)]
        execution: Execution,
    },
    /// Verify and merge the exact requested closure of pinned result manifests.
    FanIn {
        #[command(flatten)]
        plan: PinnedPlan,
        #[arg(long = "manifest", required = true)]
        manifests: Vec<String>,
        #[arg(long = "product")]
        products: Vec<String>,
    },
    /// Inspect a pinned Actions artifact, or receive it after trusted origin checks.
    ActionsReceive(Box<gihon::ActionsArgs>),
    /// Record caller-verified bytes without executing the declared producer.
    Import {
        #[arg(long)]
        product: String,
        #[arg(long)]
        input: PathBuf,
        /// SHA-256 of the file, or of compact sorted member-to-digest JSON.
        #[arg(long)]
        expected: String,
        /// Trusted input key recorded at original build time. Omit for recovery only.
        #[arg(long)]
        expected_key: Option<String>,
        /// Original NAME=ARTIFACT_ID for each direct dependency.
        #[arg(long = "expected-dependency", requires = "expected_key")]
        expected_dependencies: Vec<String>,
        #[arg(long)]
        base: Option<String>,
    },
    /// Extract verified bytes only. This does not authorize a release.
    Recover {
        /// Supply the expected project instead of reading a checkout.
        #[arg(long)]
        project: Option<String>,
        /// Independently trusted manifest SHA-256, not a run or attempt ID.
        #[arg(long)]
        manifest: String,
        /// Repeat to recover a directory of named products atomically.
        #[arg(long = "product", required = true)]
        products: Vec<String>,
        /// Create a new file or directory, never overwriting a path.
        #[arg(long)]
        output: PathBuf,
    },
}

fn print_json(value: impl Serialize) -> Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer(&mut out, &value)?;
    writeln!(out)?;
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let checkout = |products: &[String]| -> Result<Project> {
        let mut project = Project::open(&cli.config)?;
        if let Some(commit) = &cli.commit {
            project = project.with_commit(commit)?;
        }
        if let Some(root) = &cli.input_root {
            project = project.with_input_root(root)?;
        }
        if let Some(root) = &cli.store {
            project = project.with_store(Store::new(root));
        }
        if !products.is_empty() {
            project = project.selected(products)?;
        }
        Ok(project)
    };
    let offline = || {
        Store::new(
            cli.store
                .as_deref()
                .unwrap_or_else(|| std::path::Path::new(".gihon")),
        )
    };
    match cli.command {
        Operation::Usage | Operation::Cleanup { .. } => {
            anyhow::ensure!(
                cli.store.is_some(),
                "specify --store DIR for store maintenance"
            );
            let store = offline();
            if let Operation::Cleanup {
                apply,
                manifests,
                checkpoints,
            } = cli.command
            {
                print_json(store.cleanup_protected(apply, &manifests, &checkpoints)?)
            } else {
                print_json(store.usage()?)
            }
        }
        Operation::Export {
            selection: s,
            output,
        } => match s.checkpoint {
            Some(pin) => {
                print_json(offline().export_checkpoint(&s.project, &pin, &s.products, &output)?)
            }
            None => print_json(offline().export(
                &s.project,
                &s.manifest.unwrap(),
                &s.products,
                &output,
            )?),
        },
        Operation::Receive {
            selection: s,
            input,
        } => match s.checkpoint {
            Some(pin) => {
                print_json(offline().receive_checkpoint(&s.project, &pin, &s.products, &input)?)
            }
            None => print_json(offline().receive(
                &s.project,
                &s.manifest.unwrap(),
                &s.products,
                &input,
            )?),
        },
        Operation::Inventory { products } => print_json(checkout(&products)?.inventory()?),
        Operation::Plan {
            local,
            base,
            products,
            explain,
            prior_inventory,
        } => {
            let mut project = checkout(&products)?;
            if local {
                project = project.with_local_reuse();
            }
            if explain {
                let prior = prior_inventory
                    .map(|path| -> Result<_> { Ok(serde_json::from_slice(&std::fs::read(path)?)?) })
                    .transpose()?;
                print_json(project.explain_bases(&base, prior.as_ref())?)
            } else {
                print_json(project.plan_bases(&base)?)
            }
        }
        Operation::Build {
            local,
            output,
            diagnostics,
            execution,
        } => {
            let mut project = checkout(&execution.products)?;
            if local {
                project = project.with_local_reuse();
            }
            execution.execute(project, diagnostics, output, None)
        }
        Operation::Schedule {
            products,
            output,
            base,
        } => {
            let project = checkout(&products)?;
            let plan = project.execution_plan()?;
            let reusable = project.reusable(&plan, &base)?;
            let digest = plan.save(&output)?;
            print_json(
                serde_json::json!({"digest": digest, "order": plan.order, "reusable": reusable}),
            )
        }
        Operation::Run {
            preflight,
            plan,
            capabilities,
            execution,
        } => {
            let project = checkout(&[])?;
            let plan = plan.load()?;
            if preflight {
                let cancellation = gihon::Cancellation::for_signals()?;
                print_json(project.preflight(
                    &plan,
                    &execution.products,
                    &capabilities,
                    execution.options(&cancellation),
                )?)
            } else {
                execution.execute(project, true, None, Some((plan, capabilities)))
            }
        }
        Operation::FanIn {
            plan,
            manifests,
            products,
        } => print_json(checkout(&[])?.fan_in(&plan.load()?, &manifests, &products)?),
        Operation::ActionsReceive(args) => print_json(args.receive(&offline())?),
        Operation::Import {
            product,
            input,
            expected,
            expected_key,
            expected_dependencies,
            base,
        } => {
            let mut ids = std::collections::BTreeMap::new();
            for pair in expected_dependencies {
                let (name, id) = pair
                    .split_once('=')
                    .ok_or_else(|| anyhow::anyhow!("expected NAME=ARTIFACT_ID"))?;
                anyhow::ensure!(
                    ids.insert(name.to_owned(), id.to_owned()).is_none(),
                    "duplicate dependency {name}"
                );
            }
            print_json(checkout(&[])?.import_with_key(
                &product,
                &input,
                &expected,
                expected_key.as_deref(),
                &ids,
                base.as_deref(),
            )?)
        }
        Operation::Recover {
            project,
            manifest,
            products,
            output,
        } => match (project, products.as_slice()) {
            (Some(id), [product]) => {
                print_json(offline().recover(&id, &manifest, product, output)?)
            }
            (None, [product]) => print_json(checkout(&[])?.recover(&manifest, product, output)?),
            (Some(id), names) => print_json(offline().recover_many(&id, &manifest, names, output)?),
            (None, names) => print_json(checkout(&[])?.recover_many(&manifest, names, output)?),
        },
    }
}
