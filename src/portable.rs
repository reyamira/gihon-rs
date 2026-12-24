//! Pinned execution plans for running one product graph on several machines.
//!
//! A plan records what must be produced, never how: it holds digests, product
//! names, requirement labels and output names, but no command text, paths,
//! environment values or tool probes. Every runner compares it with its own
//! checkout, and fan-in accepts only artifacts that match it product by product.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;

use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::store::{check_digest, parent_of, sync_dir};
use crate::{Artifact, Manifest, Project, SCHEMA, Transfer, digest, identity, inventory};

/// The canonical JSON of this value is the plan file; its SHA-256 is the pin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionPlan {
    pub schema: u32,
    pub project: String,
    /// The source commit, present when any product is bound to it.
    pub commit: Option<String>,
    /// Dependencies precede their consumers.
    pub order: Vec<String>,
    pub products: BTreeMap<String, PlannedProduct>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlannedProduct {
    /// Digest of the complete declaration, including requirements.
    pub recipe: String,
    /// Digest of the input inventory.
    pub inputs: String,
    pub dependencies: Vec<String>,
    /// Capabilities a runner needs, as sorted labels.
    pub requires: Vec<String>,
    /// Declared output names. Empty for a single file.
    pub outputs: Vec<String>,
    pub commit_bound: bool,
    /// Present for a check.
    pub verify: Option<PlannedCheck>,
}

/// Digests of a check's declared labels. The platform that runs it is the
/// runner's own and is only known from its receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlannedCheck {
    pub policy: String,
    pub baseline: String,
}

impl ExecutionPlan {
    pub fn digest(&self) -> Result<String> {
        identity(self)
    }

    /// Create a new plan file, never replacing one, and return its pin.
    pub fn save(&self, path: &Path) -> Result<String> {
        let bytes = serde_json::to_vec(self)?;
        #[cfg(windows)]
        crate::store::check_path(path)?;
        let parent = parent_of(path);
        let mut file = NamedTempFile::new_in(parent)?;
        file.write_all(&bytes)?;
        file.as_file().sync_all()?;
        file.persist_noclobber(path)
            .with_context(|| format!("creating {}", path.display()))?;
        sync_dir(parent)?;
        Ok(digest(&bytes))
    }

    /// `pin` must be an independently trusted digest of the exact plan file.
    pub fn load(path: &Path, pin: &str) -> Result<Self> {
        check_digest(pin)?;
        let mut bytes = Vec::new();
        File::open(path)
            .and_then(|mut file| file.read_to_end(&mut bytes))
            .with_context(|| format!("reading plan {}", path.display()))?;
        ensure!(digest(&bytes) == pin, "execution plan digest mismatch");
        let plan: Self = serde_json::from_slice(&bytes)?;
        ensure!(plan.schema == SCHEMA, "unsupported execution plan schema");
        if let Some(commit) = &plan.commit {
            crate::check_commit(commit)?;
        }
        ensure!(
            serde_json::to_vec(&plan)? == bytes,
            "noncanonical execution plan"
        );
        Ok(plan)
    }

    /// Check that an artifact was produced for this plan. Its own integrity,
    /// dependency IDs and bytes come from the trusted manifest that holds it.
    pub fn validate_artifact(&self, name: &str, artifact: &Artifact) -> Result<()> {
        let planned = self
            .products
            .get(name)
            .with_context(|| format!("product {name} is not in the execution plan"))?;
        ensure!(!artifact.imported, "imported artifact for {name}");
        let fingerprint = &artifact.fingerprint;
        ensure!(
            fingerprint.recipe.as_ref() == Some(&planned.recipe),
            "artifact for {name} is not bound to the planned declaration"
        );
        ensure!(
            fingerprint.inputs == planned.inputs,
            "artifact for {name} was built from other inputs"
        );
        let commit = self.commit.as_ref().filter(|_| planned.commit_bound);
        ensure!(
            fingerprint.commit.as_ref() == commit,
            "artifact for {name} is bound to another commit"
        );
        let checked = fingerprint
            .verify
            .as_ref()
            .map(|check| (&check.policy, &check.baseline));
        let expected = planned
            .verify
            .as_ref()
            .map(|check| (&check.policy, &check.baseline));
        ensure!(
            checked == expected,
            "artifact for {name} does not carry the planned verification"
        );
        ensure!(
            artifact.dependencies.keys().eq(&planned.dependencies),
            "wrong dependencies for {name}"
        );
        ensure!(
            artifact.outputs.keys().eq(&planned.outputs),
            "wrong outputs for {name}"
        );
        Ok(())
    }
}

impl Project {
    /// Describe the selected closure for other machines, without tool probes,
    /// which are specific to each runner.
    pub fn execution_plan(&self) -> Result<ExecutionPlan> {
        let commit = if self.products.values().any(|product| product.commit_bound) {
            Some(
                self.commit
                    .clone()
                    .context("commit-bound products require a commit")?,
            )
        } else {
            None
        };
        // The order must depend on this closure only, not on other products.
        let mut order = Vec::new();
        let mut visited = BTreeSet::new();
        let mut visiting = BTreeSet::new();
        let mut products = BTreeMap::new();
        for (name, product) in &self.products {
            crate::visit(
                name,
                &self.products,
                &mut visiting,
                &mut visited,
                &mut order,
            )?;
            let files = inventory::collect(&self.root, product, None)
                .with_context(|| format!("inventory for {name}"))?;
            let verify = product
                .verify
                .as_ref()
                .map(|verify| {
                    verify.identity().map(|identity| PlannedCheck {
                        policy: identity.policy,
                        baseline: identity.baseline,
                    })
                })
                .transpose()?;
            products.insert(
                name.clone(),
                PlannedProduct {
                    recipe: identity(product)?,
                    inputs: identity(files)?,
                    dependencies: product.dependencies.clone(),
                    requires: product.requires.clone(),
                    outputs: product.outputs.clone(),
                    commit_bound: product.commit_bound,
                    verify,
                },
            );
        }
        Ok(ExecutionPlan {
            schema: SCHEMA,
            project: self.name.clone(),
            commit,
            order,
            products,
        })
    }

    /// Require this checkout's declarations, inputs, commit and graph to match
    /// every planned product. Other products are not inspected.
    pub fn validate_execution_plan(&self, plan: &ExecutionPlan) -> Result<()> {
        ensure!(
            plan.project == self.name,
            "execution plan is for another project"
        );
        let current = self.selected(&plan.order)?.execution_plan()?;
        ensure!(
            current.commit == plan.commit,
            "execution plan is for another commit"
        );
        for (name, product) in &current.products {
            let planned = plan
                .products
                .get(name)
                .with_context(|| format!("execution plan omits dependency {name}"))?;
            ensure!(
                product.recipe == planned.recipe,
                "declaration of {name} differs from the execution plan"
            );
            ensure!(
                product.inputs == planned.inputs,
                "inputs of {name} differ from the execution plan"
            );
        }
        ensure!(current == *plan, "execution plan differs from this project");
        Ok(())
    }

    /// Combine trusted manifests from several runners into one manifest holding
    /// exactly the closure of `products`, or the whole plan if none are named.
    ///
    /// Each pin must be independently trusted, and the bytes must already be in
    /// this store. Results of an earlier plan count for the products that have
    /// not changed; outdated ones are ignored. Imports are always rejected, as
    /// are different current artifacts for one product. No producer or tool
    /// probe runs.
    pub fn fan_in(
        &self,
        plan: &ExecutionPlan,
        pins: &[String],
        products: &[String],
    ) -> Result<Transfer> {
        ensure!(!pins.is_empty(), "no manifests to combine");
        self.validate_execution_plan(plan)?;
        let mut required = BTreeSet::new();
        let mut pending: Vec<_> = if products.is_empty() {
            plan.order.iter().collect()
        } else {
            products.iter().collect()
        };
        while let Some(name) = pending.pop() {
            if required.insert(name) {
                let planned = plan
                    .products
                    .get(name)
                    .with_context(|| format!("product {name} is not in the execution plan"))?;
                pending.extend(&planned.dependencies);
            }
        }

        // Cleanup must not remove objects before the manifest names them.
        let _guard = self.store.writer_guard()?;
        let mut candidates: BTreeMap<String, Vec<Artifact>> = BTreeMap::new();
        for pin in pins {
            for (name, artifact) in self.store.manifest(&plan.project, pin)?.artifacts {
                ensure!(
                    required.contains(&name),
                    "unexpected artifact {name} outside the requested closure"
                );
                ensure!(
                    !artifact.imported,
                    "manifest {pin} holds an imported artifact for {name}"
                );
                candidates.entry(name).or_default().push(artifact);
            }
        }
        let mut artifacts: BTreeMap<String, Artifact> = BTreeMap::new();
        for name in plan.order.iter().filter(|name| required.contains(name)) {
            let mut chosen: Option<Artifact> = None;
            let mut outdated = None;
            for artifact in candidates.remove(name).into_iter().flatten() {
                let current = plan.validate_artifact(name, &artifact).and_then(|()| {
                    // Dependencies come first in the order, so all are chosen.
                    ensure!(
                        artifact
                            .dependencies
                            .iter()
                            .all(|(dependency, id)| artifacts[dependency].id == *id),
                        "{name} consumed another build of a dependency"
                    );
                    Ok(())
                });
                match (current, &chosen) {
                    (Err(reason), _) => outdated = Some(reason),
                    // The ID binds the input key, dependencies and bytes.
                    (Ok(()), Some(other)) => {
                        ensure!(other.id == artifact.id, "conflicting artifacts for {name}")
                    }
                    (Ok(()), None) => chosen = Some(artifact),
                }
            }
            let artifact = chosen.ok_or_else(|| match outdated {
                Some(reason) => reason.context(format!("no current artifact for {name}")),
                None => anyhow!("no manifest provides {name}"),
            })?;
            ensure!(
                self.store.available(&artifact)?,
                "missing artifact bytes for {name}"
            );
            artifacts.insert(name.clone(), artifact);
        }
        let manifest = Manifest {
            schema: SCHEMA,
            project: plan.project.clone(),
            artifacts,
        };
        let digest = self.store.save_manifest(&manifest)?;
        Ok(Transfer { digest, manifest })
    }
}
