//! Product boundaries, affected plans and content-addressed delivery.
//!
//! Declare compilation and packaging as separate products when their inputs
//! differ. For example, only a package should read a per-commit BUILD.json.
//! Producers and their environment are trusted; this is not a sandbox.
//! A manifest pin must come from the caller, not from the artifact store.

mod actions;
mod build;
#[cfg_attr(windows, path = "cancel_windows.rs")]
mod cancel;
mod config;
mod evidence;
mod explain;
mod import;
mod inventory;
mod plan;
mod portable;
mod runner;
mod store;
mod tools;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub use actions::{ActionsArgs, ActionsReport};
pub use build::{Build, BuildOptions, Checkpoint, DiagnosedBuild, Diagnostics, ProductDiagnostics};
pub use cancel::Cancellation;
pub use evidence::{Verification, VerificationIdentity};
pub use explain::{ExplainedPlan, Explanation, FileChanges};
pub use inventory::{Input, Source};
pub use plan::{Action, Artifact, Decision, Fingerprint, Manifest, Plan, Reason};
pub use portable::{ExecutionPlan, PlannedCheck, PlannedProduct};
pub use store::{Delivery, Store, Transfer, Usage};

const SCHEMA: u32 = 1;

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn identity(value: impl Serialize) -> Result<String> {
    Ok(digest(&serde_json::to_vec(&value)?))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Product {
    /// Local scheduling hint, not a build input or portable recipe change.
    #[serde(default, skip_serializing)]
    priority: i32,
    /// Delivery metadata only. Renaming a file does not change its producer.
    #[serde(skip_serializing)]
    filename: Option<String>,
    verify: Option<Verification>,
    #[serde(default)]
    commit_bound: bool,
    #[serde(default)]
    requires: Vec<String>,
    #[serde(default)]
    tracked: Vec<String>,
    #[serde(default)]
    generated: Vec<String>,
    cargo: Option<String>,
    cargo_inputs: Option<Vec<String>>,
    #[serde(default)]
    outputs: Vec<String>,
    #[serde(default)]
    isolated: bool,
    #[serde(default)]
    empty_files: Vec<String>,
    #[serde(default)]
    dependencies: Vec<String>,
    toolchain: String,
    #[serde(default)]
    tools: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    environment: Vec<String>,
    target: String,
    #[serde(default)]
    settings: BTreeMap<String, String>,
    command: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Inventory {
    pub project: String,
    pub products: BTreeMap<String, Inputs>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Inputs {
    /// Tracked sources and unmanaged generated files, never producer outputs.
    pub files: Vec<Input>,
    /// Paths excluded by `cargo_inputs`. Audit these for assets, scripts and
    /// other files read indirectly by the compiler or build scripts.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub omitted: BTreeSet<String>,
    /// Each entry binds one product's output to GIHON_DEP_<name>.
    pub dependencies: Vec<String>,
}

/// A validated product graph. Inputs default to the configuration directory.
pub struct Project {
    root: PathBuf,
    name: String,
    products: BTreeMap<String, Product>,
    order: Vec<String>,
    store: Store,
    commit: Option<String>,
    local_reuse: bool,
}

impl Project {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let file =
            inventory::canonicalize(path).with_context(|| format!("opening {}", path.display()))?;
        let root = file.parent().context("expected a project file")?.to_owned();
        let mut config = config::parse(&fs::read_to_string(&file)?)?;
        ensure!(!config.project.trim().is_empty(), "empty project ID");
        ensure!(!config.products.is_empty(), "no products declared");
        for (name, product) in &mut config.products {
            product.validate(name)?;
        }
        let mut order = Vec::new();
        let mut visited = BTreeSet::new();
        let mut visiting = BTreeSet::new();
        for name in config.products.keys() {
            visit(
                name,
                &config.products,
                &mut visiting,
                &mut visited,
                &mut order,
            )?;
        }
        Ok(Self {
            store: Store::new(root.join(".gihon")),
            commit: None,
            local_reuse: false,
            root,
            name: config.project,
            products: config.products,
            order,
        })
    }

    /// Bind only products marked `commit_bound` to this caller-verified revision.
    /// This does not inspect Git or attest to the state of a checkout.
    pub fn with_commit(mut self, commit: impl Into<String>) -> Result<Self> {
        let commit = commit.into();
        check_commit(&commit)?;
        self.commit = Some(commit);
        Ok(self)
    }

    /// Resolve product inputs and run local commands relative to this directory.
    /// The default store stays beside the configuration.
    pub fn with_input_root(mut self, root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref();
        let directory: PathBuf = root.components().collect();
        ensure!(
            directory
                .symlink_metadata()
                .with_context(|| format!("opening input root {}", root.display()))?
                .is_dir(),
            "input root must be a real directory"
        );
        self.root = inventory::canonicalize(directory)?;
        Ok(self)
    }

    pub fn with_store(mut self, store: Store) -> Self {
        self.store = store;
        self
    }

    /// Trust this store's own producer records for unpinned plans and builds.
    /// Only enable this for a store whose writers you trust.
    pub fn with_local_reuse(mut self) -> Self {
        self.local_reuse = true;
        self
    }

    /// Limit all discovery and execution to these products and their prerequisites.
    pub fn selected(&self, names: &[String]) -> Result<Self> {
        ensure!(!names.is_empty(), "select at least one product");
        let mut selected = BTreeSet::new();
        let mut pending: Vec<_> = names.iter().collect();
        while let Some(name) = pending.pop() {
            if selected.insert(name) {
                let product = self
                    .products
                    .get(name)
                    .with_context(|| format!("unknown product {name}"))?;
                pending.extend(&product.dependencies);
            }
        }
        Ok(Self {
            root: self.root.clone(),
            commit: self.commit.clone(),
            local_reuse: self.local_reuse,
            name: self.name.clone(),
            order: self
                .order
                .iter()
                .filter(|name| selected.contains(name))
                .cloned()
                .collect(),
            products: selected
                .into_iter()
                .map(|name| (name.clone(), self.products[name].clone()))
                .collect(),
            store: self.store.clone(),
        })
    }

    pub fn inventory(&self) -> Result<Inventory> {
        let mut products = BTreeMap::new();
        for (name, product) in &self.products {
            let mut omitted = BTreeSet::new();
            let files = inventory::collect(&self.root, product, Some(&mut omitted))
                .with_context(|| format!("inventory for {name}"))?;
            products.insert(
                name.clone(),
                Inputs {
                    files,
                    omitted,
                    dependencies: product.dependencies.clone(),
                },
            );
        }
        Ok(Inventory {
            project: self.name.clone(),
            products,
        })
    }

    /// Extract one exact artifact. Does not discover inputs or run commands.
    pub fn recover(&self, pin: &str, product: &str, output: impl AsRef<Path>) -> Result<Artifact> {
        ensure!(
            self.products.contains_key(product),
            "unknown product {product}"
        );
        self.store.recover(&self.name, pin, product, output)
    }

    /// Publish all requested products under one new directory or publish none.
    pub fn recover_many(
        &self,
        pin: &str,
        products: &[String],
        output: impl AsRef<Path>,
    ) -> Result<BTreeMap<String, Artifact>> {
        for product in products {
            ensure!(
                self.products.contains_key(product),
                "unknown product {product}"
            );
        }
        self.store.recover_many(&self.name, pin, products, output)
    }
}

fn identifier(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

fn check_commit(value: &str) -> Result<()> {
    ensure!(
        matches!(value.len(), 40 | 64)
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
            && value.bytes().any(|b| b != b'0'),
        "expected a full nonzero lowercase Git commit ID"
    );
    Ok(())
}

fn check_capability(label: &str) -> Result<()> {
    ensure!(
        !label.is_empty()
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')),
        "invalid runner capability"
    );
    Ok(())
}

impl Product {
    fn validate(&mut self, name: &str) -> Result<()> {
        ensure!(identifier(name), "invalid product name {name:?}");
        tools::validate(self)?;
        evidence::validate(self)?;
        self.requires.sort();
        for label in &self.requires {
            check_capability(label)?;
        }
        ensure!(
            !self.requires.windows(2).any(|p| p[0] == p[1]),
            "duplicate runner capability for {name}"
        );
        if !self.empty_files.is_empty() {
            ensure!(
                self.isolated,
                "empty_files requires isolated = true for {name}"
            );
            for path in &self.empty_files {
                inventory::check_relative(path)?;
            }
            self.empty_files.sort();
            #[cfg(unix)]
            Store::validate_empty_files(&self.empty_files)?;
        }
        if let Some(inputs) = &self.cargo_inputs {
            ensure!(
                self.cargo.is_some() && !inputs.is_empty(),
                "cargo_inputs requires cargo and at least one path for {name}"
            );
        }
        self.outputs.sort();
        store::validate_outputs(&self.outputs)?;
        ensure!(
            self.settings.keys().all(|key| identifier(key)),
            "invalid setting name for {name}"
        );
        ensure!(
            !self.toolchain.trim().is_empty() && !self.target.trim().is_empty(),
            "missing toolchain or target for {name}"
        );
        ensure!(
            self.command.first().is_some_and(|s| !s.trim().is_empty()),
            "missing command for {name}"
        );
        self.dependencies.sort();
        ensure!(
            !self.dependencies.windows(2).any(|pair| pair[0] == pair[1]),
            "duplicate dependency for {name}"
        );
        ensure!(
            self.cargo.is_some()
                || !self.tracked.is_empty()
                || !self.generated.is_empty()
                || !self.dependencies.is_empty(),
            "no inputs declared for {name}"
        );
        Ok(())
    }
}

fn visit<'a>(
    name: &'a str,
    products: &'a BTreeMap<String, Product>,
    visiting: &mut BTreeSet<&'a str>,
    visited: &mut BTreeSet<&'a str>,
    order: &mut Vec<String>,
) -> Result<()> {
    if visited.contains(name) {
        return Ok(());
    }
    ensure!(visiting.insert(name), "dependency cycle at {name}");
    let product = products
        .get(name)
        .with_context(|| format!("unknown dependency {name}"))?;
    for dep in &product.dependencies {
        visit(dep, products, visiting, visited, order)?;
    }
    visiting.remove(name);
    visited.insert(name);
    order.push(name.to_owned());
    Ok(())
}
