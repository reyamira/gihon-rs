use std::collections::BTreeMap;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{Input, Product, Project, SCHEMA, identity};

#[derive(Debug, Serialize)]
pub struct Plan {
    pub schema: u32,
    pub project: String,
    pub order: Vec<String>,
    pub products: BTreeMap<String, Decision>,
}

#[derive(Debug, Serialize)]
pub struct Decision {
    pub key: String,
    pub fingerprint: Fingerprint,
    /// Named input keys. These are known even before producers run.
    pub dependencies: BTreeMap<String, String>,
    /// A changed input closure, independent of local artifact availability.
    pub affected: bool,
    pub action: Action,
    pub reasons: Vec<Reason>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Build,
    Reuse,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    NoBase,
    NewProduct,
    InputsChanged,
    CommandChanged,
    ToolchainChanged,
    TargetChanged,
    SettingsChanged,
    VerificationChanged,
    PolicyChanged,
    BaselineChanged,
    PlatformChanged,
    CommitChanged,
    RecipeChanged,
    PinnedPrerequisite,
    DependenciesChanged,
    ArtifactMissing,
    UnverifiedImport,
    DependencyRebuilt,
    Unchanged,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fingerprint {
    pub inputs: String,
    pub command: String,
    pub toolchain: String,
    pub target: String,
    pub settings: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify: Option<crate::VerificationIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Digest of the complete declaration for a runner-assigned product.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipe: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema: u32,
    pub project: String,
    pub artifacts: BTreeMap<String, Artifact>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub key: String,
    pub fingerprint: Fingerprint,
    /// The exact dependency artifact IDs actually consumed, not run IDs.
    pub dependencies: BTreeMap<String, String>,
    pub digest: String,
    pub id: String,
    /// Empty for a single file. Group members are bound by the aggregate digest.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub outputs: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub imported: bool,
    /// Only imports with independently supplied input evidence may be reused.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub key_verified: bool,
}

impl Fingerprint {
    fn new(
        project: &Project,
        name: &str,
        product: &Product,
        files: &[Input],
        portable: bool,
    ) -> Result<Self> {
        let commit = if product.commit_bound {
            Some(
                project
                    .commit
                    .clone()
                    .with_context(|| format!("commit-bound product {name} requires --commit"))?,
            )
        } else {
            None
        };
        // A probe can read a version file in this directory or any ancestor.
        // Only these probes need a locked tree when deciding whether to reuse.
        #[cfg(windows)]
        let (toolchain, settings) = {
            ensure!(
                !product.isolated,
                "isolated product {name} cannot run on Windows"
            );
            crate::tools::discover(&project.root, product)?
        };
        #[cfg(unix)]
        let (toolchain, settings) = if product.isolated && !product.tools.is_empty() {
            let tree = project.store.input_tree(
                &project.root,
                &project.name,
                name,
                files,
                &product.empty_files,
            )?;
            crate::tools::discover(tree.path(), product)?
        } else {
            crate::tools::discover(&project.root, product)?
        };
        Ok(Self {
            inputs: identity(files)?,
            command: if !product.empty_files.is_empty() {
                identity((
                    "gihon.isolated",
                    &product.command,
                    &product.outputs,
                    &product.empty_files,
                ))?
            } else if product.isolated {
                identity(("gihon.isolated", &product.command, &product.outputs))?
            } else if product.outputs.is_empty() {
                identity(&product.command)?
            } else {
                identity((&product.command, &product.outputs))?
            },
            toolchain,
            target: product.target.clone(),
            settings,
            verify: product
                .verify
                .as_ref()
                .map(crate::Verification::identity)
                .transpose()?,
            commit,
            recipe: (portable || !product.requires.is_empty())
                .then(|| identity(product))
                .transpose()?,
        })
    }

    fn key(
        &self,
        project: &str,
        name: &str,
        dependencies: &BTreeMap<String, String>,
    ) -> Result<String> {
        identity(("gihon.input", SCHEMA, project, name, self, dependencies))
    }

    fn changes(&self, old: &Self) -> Vec<Reason> {
        let mut changes: Vec<_> = [
            (self.inputs != old.inputs, Reason::InputsChanged),
            (self.command != old.command, Reason::CommandChanged),
            (self.toolchain != old.toolchain, Reason::ToolchainChanged),
            (self.target != old.target, Reason::TargetChanged),
            (self.settings != old.settings, Reason::SettingsChanged),
            (self.commit != old.commit, Reason::CommitChanged),
        ]
        .into_iter()
        .filter_map(|(changed, reason)| changed.then_some(reason))
        .collect();
        match (&self.verify, &old.verify) {
            (Some(current), Some(previous)) => {
                if current.policy != previous.policy {
                    changes.push(Reason::PolicyChanged);
                }
                if current.baseline != previous.baseline {
                    changes.push(Reason::BaselineChanged);
                }
                if current.platform != previous.platform {
                    changes.push(Reason::PlatformChanged);
                }
            }
            (None, None) => {}
            _ => changes.push(Reason::VerificationChanged),
        }
        if changes.is_empty() && self.recipe != old.recipe {
            changes.push(Reason::RecipeChanged);
        }
        changes
    }
}

impl Artifact {
    pub(crate) fn new(
        decision: Decision,
        dependencies: BTreeMap<String, String>,
        digest: String,
        outputs: BTreeMap<String, String>,
        imported: bool,
    ) -> Result<Self> {
        let id = artifact_id(
            &decision.key,
            &dependencies,
            &digest,
            imported,
            false,
            !outputs.is_empty(),
        )?;
        Ok(Self {
            key: decision.key,
            fingerprint: decision.fingerprint,
            dependencies,
            digest,
            id,
            outputs,
            imported,
            key_verified: false,
        })
    }

    pub(crate) fn verify_import_key(&mut self) -> Result<()> {
        self.id = artifact_id(
            &self.key,
            &self.dependencies,
            &self.digest,
            self.imported,
            true,
            !self.outputs.is_empty(),
        )?;
        self.key_verified = true;
        Ok(())
    }
}

fn artifact_id(
    key: &str,
    dependencies: &BTreeMap<String, String>,
    digest: &str,
    imported: bool,
    key_verified: bool,
    grouped: bool,
) -> Result<String> {
    if key_verified {
        ensure!(imported, "unexpected import evidence on produced artifact");
        return identity((
            if dependencies.is_empty() {
                "gihon.verified-import"
            } else {
                "gihon.dependency-verified-import"
            },
            SCHEMA,
            key,
            dependencies,
            digest,
            grouped,
        ));
    }
    if imported || grouped {
        return identity((
            "gihon.artifact",
            SCHEMA,
            key,
            dependencies,
            digest,
            imported,
            grouped,
        ));
    }
    identity(("gihon.artifact", SCHEMA, key, dependencies, digest))
}

impl Manifest {
    fn dependency_keys(&self, artifact: &Artifact) -> Result<BTreeMap<String, String>> {
        let mut keys = BTreeMap::new();
        for (name, id) in &artifact.dependencies {
            let dep = self
                .artifacts
                .get(name)
                .context("missing dependency record")?;
            ensure!(&dep.id == id, "wrong dependency artifact for {name}");
            keys.insert(name.clone(), dep.key.clone());
        }
        Ok(keys)
    }

    pub(crate) fn validate(&self, expected_project: &str) -> Result<()> {
        ensure!(self.schema == SCHEMA, "unsupported manifest schema");
        ensure!(self.project == expected_project, "foreign project manifest");
        ensure!(!self.artifacts.is_empty(), "empty manifest");
        for (name, artifact) in &self.artifacts {
            self.validate_entry(name, artifact)?;
        }
        Ok(())
    }

    fn validate_entry(&self, name: &str, artifact: &Artifact) -> Result<()> {
        ensure!(crate::identifier(name), "invalid product name");
        crate::store::check_digest(&artifact.digest)?;
        crate::evidence::validate_metadata(artifact)
            .with_context(|| format!("invalid evidence for {name}"))?;
        if let Some(commit) = &artifact.fingerprint.commit {
            crate::check_commit(commit)?;
            ensure!(!artifact.imported, "imported commit provenance for {name}");
        }
        if let Some(recipe) = &artifact.fingerprint.recipe {
            crate::store::check_digest(recipe)?;
        }
        let deps = self.dependency_keys(artifact)?;
        let key = artifact.fingerprint.key(&self.project, name, &deps)?;
        ensure!(artifact.key == key, "invalid input key for {name}");
        if !artifact.outputs.is_empty() {
            crate::store::validate_outputs(&artifact.outputs.keys().cloned().collect::<Vec<_>>())?;
            for value in artifact.outputs.values() {
                crate::store::check_digest(value)?;
            }
            ensure!(
                identity(&artifact.outputs)? == artifact.digest,
                "invalid group digest for {name}"
            );
        }
        let id = artifact_id(
            &key,
            &artifact.dependencies,
            &artifact.digest,
            artifact.imported,
            artifact.key_verified,
            !artifact.outputs.is_empty(),
        )?;
        ensure!(artifact.id == id, "invalid artifact ID for {name}");
        Ok(())
    }
}

impl Project {
    /// Compare against one trusted manifest or checkpoint without running producers.
    pub fn plan(&self, base: Option<&str>) -> Result<Plan> {
        let prior = base
            .map(|pin| self.store.manifest_or_checkpoint(&self.name, pin))
            .transpose()?;
        self.compare_on(prior.into_iter().collect(), None, |_, _| {})
            .map(|(plan, _)| plan)
    }

    /// [`Project::plan`] against several caller-trusted manifests or
    /// checkpoints. A product is reused only from a current artifact that
    /// consumed exactly the selected dependency artifacts. Different such
    /// artifacts for one product are rejected; stale ones are skipped.
    pub fn plan_bases(&self, pins: &[String]) -> Result<Plan> {
        self.compare_on(self.load_bases(pins)?, None, |_, _| {})
            .map(|(plan, _)| plan)
    }

    pub(crate) fn load_bases(&self, pins: &[String]) -> Result<Vec<Manifest>> {
        pins.iter()
            .map(|pin| self.store.manifest_or_checkpoint(&self.name, pin))
            .collect()
    }

    pub(crate) fn prepare(&self, pin: Option<&str>) -> Result<(Plan, Option<Manifest>)> {
        let base = pin
            .map(|pin| self.store.manifest(&self.name, pin))
            .transpose()?;
        self.compare_on(base.into_iter().collect(), None, |_, _| {})
    }

    /// The returned manifest holds, for each product recorded in any base, the
    /// reused artifact or else the closest stale one. Its entries may come from
    /// different bases, so a stale one need not link to its neighbours.
    pub(crate) fn compare_on(
        &self,
        mut bases: Vec<Manifest>,
        runner: Option<&crate::runner::Assignment<'_>>,
        mut observe: impl FnMut(&str, Vec<Input>),
    ) -> Result<(Plan, Option<Manifest>)> {
        // Assemble one base incrementally. Only a producer's own record can
        // supply its artifact, never a dependency bundled with another result.
        let local = self.local_reuse && runner.is_none() && bases.is_empty();
        if local {
            bases.push(Manifest {
                schema: SCHEMA,
                project: self.name.clone(),
                artifacts: BTreeMap::new(),
            });
        }
        // Only the public inventory report needs the list of omitted paths.
        let mut products: BTreeMap<String, Decision> = BTreeMap::new();
        // The base that holds each product's prior artifact.
        let mut chosen: BTreeMap<&str, usize> = BTreeMap::new();
        for name in &self.order {
            let product = &self.products[name];
            if let Some(runner) = runner
                && let Some((pinned, base)) =
                    runner.prerequisite(self, name, &bases, &chosen, &products)?
            {
                chosen.insert(name, base);
                products.insert(name.clone(), pinned);
                continue;
            }
            let files = crate::inventory::collect(&self.root, product, None)
                .with_context(|| format!("inventory for {name}"))?;
            let fingerprint = Fingerprint::new(self, name, product, &files, runner.is_some())
                .with_context(|| format!("fingerprinting {name}"))?;
            if let Some(runner) = runner {
                ensure!(
                    runner.plan.products[name].inputs == fingerprint.inputs,
                    "planned inputs changed for {name}"
                );
            }
            let dependencies = product
                .dependencies
                .iter()
                .map(|dep| (dep.clone(), products[dep].key.clone()))
                .collect();
            let key = fingerprint.key(&self.name, name, &dependencies)?;
            if local
                && product
                    .dependencies
                    .iter()
                    .all(|dep| products[dep].action == Action::Reuse)
                && let Some(old) = self.store.local_artifact(
                    &key,
                    &product
                        .dependencies
                        .iter()
                        .map(|dep| (dep, &bases[0].artifacts[dep].id))
                        .collect(),
                )?
            {
                bases[0].validate_entry(name, &old)?;
                bases[0].artifacts.insert(name.clone(), old);
            }
            // Base index, affected and reasons. No reasons means reusable,
            // which ranks before an unchanged key, then the fewest changes.
            let mut best: Option<(usize, bool, Vec<Reason>)> = None;
            for (index, base) in bases.iter().enumerate() {
                let Some(old) = base.artifacts.get(name) else {
                    continue;
                };
                ensure!(
                    product.outputs.iter().eq(old.outputs.keys())
                        || fingerprint.command != old.fingerprint.command,
                    "invalid output declaration for {name}"
                );
                let mut reasons = fingerprint.changes(&old.fingerprint);
                if dependencies != base.dependency_keys(old)? {
                    reasons.push(Reason::DependenciesChanged);
                }
                let affected = !reasons.is_empty();
                if !affected {
                    if old.imported && !old.key_verified {
                        reasons.push(Reason::UnverifiedImport);
                    } else if !old.dependencies.iter().all(|(dep, id)| {
                        // A rebuilt dependency may produce different bytes for
                        // the same input key. Never carry an old consumer
                        // across that gap.
                        products[dep].action == Action::Reuse
                            && bases[chosen[dep.as_str()]].artifacts[dep].id == *id
                    }) {
                        reasons.push(Reason::DependencyRebuilt);
                    }
                }
                if let Some((other, other_affected, other_reasons)) = &best {
                    ensure!(
                        !reasons.is_empty()
                            || !other_reasons.is_empty()
                            || bases[*other].artifacts[name].id == old.id,
                        "{name}: conflicting current artifacts in the trusted bases"
                    );
                    if (affected, reasons.len()) >= (*other_affected, other_reasons.len()) {
                        continue;
                    }
                }
                best = Some((index, affected, reasons));
            }
            let (affected, mut reasons) = match best {
                Some((index, affected, mut reasons)) => {
                    chosen.insert(name, index);
                    if reasons.is_empty() && !self.store.available(&bases[index].artifacts[name])? {
                        reasons.push(Reason::ArtifactMissing);
                    }
                    (affected, reasons)
                }
                None if bases.is_empty() => (true, vec![Reason::NoBase]),
                None => (true, vec![Reason::NewProduct]),
            };
            let action = if reasons.is_empty() {
                reasons.push(Reason::Unchanged);
                Action::Reuse
            } else {
                Action::Build
            };
            if action == Action::Build {
                observe(name, files);
            }
            products.insert(
                name.clone(),
                Decision {
                    key,
                    fingerprint,
                    dependencies,
                    affected,
                    action,
                    reasons,
                },
            );
        }
        let previous = (!bases.is_empty()).then(|| Manifest {
            schema: SCHEMA,
            project: self.name.clone(),
            artifacts: chosen
                .into_iter()
                .filter_map(|(name, base)| bases[base].artifacts.remove_entry(name))
                .collect(),
        });
        Ok((
            Plan {
                schema: SCHEMA,
                project: self.name.clone(),
                order: self.order.clone(),
                products,
            },
            previous,
        ))
    }
}
