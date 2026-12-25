use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use crate::{Action, Input, Inventory, Manifest, Plan, Project, Reason, identity};

/// Additional evidence for a decision. It is never used to authorize reuse.
#[derive(Debug, Serialize)]
pub struct ExplainedPlan {
    #[serde(flatten)]
    pub plan: Plan,
    pub explanations: BTreeMap<String, Explanation>,
}

#[derive(Debug, Serialize)]
pub struct Explanation {
    pub guidance: Vec<&'static str>,
    pub changed_dependencies: BTreeSet<String>,
    pub rebuilding_dependencies: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<FileChanges>,
}

#[derive(Debug, Default, Serialize)]
pub struct FileChanges {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub modified: Vec<String>,
}

impl FileChanges {
    fn between(before: &[Input], after: &[Input]) -> Self {
        let mut old: BTreeMap<_, _> = before.iter().map(|file| (&file.path, file)).collect();
        let mut changes = Self::default();
        for file in after {
            match old.remove(&file.path) {
                None => changes.added.push(file.path.clone()),
                Some(previous) if previous != file => changes.modified.push(file.path.clone()),
                _ => (),
            }
        }
        changes.removed.extend(old.into_keys().cloned());
        changes
    }
}

pub(crate) fn guidance(reason: &Reason, has_files: bool) -> &'static str {
    match reason {
        Reason::NoBase => "Supply a trusted base manifest to check for reuse.",
        Reason::NewProduct => {
            "The base has no record for this product. Build it or select another base."
        }
        Reason::InputsChanged if has_files => {
            "Review the listed file, permission and input source changes."
        }
        Reason::InputsChanged => {
            "Compare inventory with a saved base inventory using --prior-inventory."
        }
        Reason::CommandChanged => "Check the producer command and declared output names.",
        Reason::ToolchainChanged => {
            "Check the declared toolchain and the executable and version probes."
        }
        Reason::TargetChanged => "Check the target against the original build.",
        Reason::SettingsChanged => "Compare declared settings and selected environment variables.",
        Reason::VerificationChanged => {
            "The product changed between verification and artifact production."
        }
        Reason::PolicyChanged => "The required verification policy changed. Run the check again.",
        Reason::BaselineChanged => "The verification baseline changed. Check the new comparison.",
        Reason::PlatformChanged => "The verification host platform changed.",
        Reason::CommitChanged => "The package must be produced for the requested revision.",
        Reason::RecipeChanged => "The pinned recipe or runner requirements changed.",
        Reason::PinnedPrerequisite => {
            "The caller pinned upstream evidence. Its dependency IDs and bytes passed verification."
        }
        Reason::DependenciesChanged => "Inspect the changed dependencies and their input keys.",
        Reason::ArtifactMissing => "Restore the missing objects from a verified bundle or rebuild.",
        Reason::UnverifiedImport => {
            "Rebuild or import with independently recorded input key and dependency IDs."
        }
        Reason::DependencyRebuilt => {
            "A prerequisite must run again or differs from the build this product consumed."
        }
        Reason::Unchanged => {
            "The input key matches and all required local objects passed verification."
        }
    }
}

impl Project {
    /// Explain a normal plan. A separately saved inventory enables file-level
    /// explanations without putting private file names in portable manifests.
    pub fn explain(&self, pin: Option<&str>, prior: Option<&Inventory>) -> Result<ExplainedPlan> {
        let base = pin
            .map(|pin| self.store.manifest_or_checkpoint(&self.name, pin))
            .transpose()?;
        self.explain_manifests(base.into_iter().collect(), prior)
    }

    /// [`Project::explain`] with the bases of [`Project::plan_bases`]. A prior
    /// inventory describes one build, so it allows at most one pin.
    pub fn explain_bases(
        &self,
        pins: &[String],
        prior: Option<&Inventory>,
    ) -> Result<ExplainedPlan> {
        ensure!(
            prior.is_none() || pins.len() <= 1,
            "a prior inventory requires exactly one trusted base"
        );
        self.explain_manifests(self.load_bases(pins)?, prior)
    }

    /// `prior` requires at most one base.
    fn explain_manifests(
        &self,
        bases: Vec<Manifest>,
        prior: Option<&Inventory>,
    ) -> Result<ExplainedPlan> {
        if let Some(snapshot) = prior {
            let manifest = bases
                .first()
                .context("a prior inventory requires a trusted base")?;
            ensure!(snapshot.project == self.name, "foreign inventory");
            for name in &self.order {
                if let Some(old) = manifest.artifacts.get(name) {
                    let entry = snapshot
                        .products
                        .get(name)
                        .with_context(|| format!("prior inventory missing {name}"))?;
                    ensure!(
                        identity(&entry.files)? == old.fingerprint.inputs,
                        "inventory does not match the base for {name}"
                    );
                }
            }
        }
        // An artifact ID binds its input key, so this resolves the dependencies
        // of a stale record even when another base supplied the dependency.
        let keys: BTreeMap<String, String> = bases
            .iter()
            .flat_map(|base| base.artifacts.values())
            .map(|artifact| (artifact.id.clone(), artifact.key.clone()))
            .collect();
        let mut differences = BTreeMap::new();
        let (plan, base) = self.compare_on(bases, None, |name, files| {
            if let Some(old) = prior.and_then(|inventory| inventory.products.get(name))
                && old.files != files
            {
                differences.insert(name.to_owned(), FileChanges::between(&old.files, &files));
            }
        })?;
        let mut explanations = BTreeMap::new();
        for (name, decision) in &plan.products {
            let mut changed_dependencies = BTreeSet::new();
            // Local records match the exact input key or are absent. Only
            // explicit bases can supply a prior set of dependency keys.
            if !keys.is_empty()
                && let Some(manifest) = &base
                && let Some(old) = manifest.artifacts.get(name)
            {
                for dep in old.dependencies.keys().chain(decision.dependencies.keys()) {
                    let previous = old.dependencies.get(dep).map(|id| &keys[id]);
                    if previous != decision.dependencies.get(dep) {
                        changed_dependencies.insert(dep.clone());
                    }
                }
            }
            let rebuilding_dependencies = decision
                .dependencies
                .keys()
                .filter(|dep| plan.products[*dep].action == Action::Build)
                .cloned()
                .collect();
            let files = differences
                .remove(name)
                .filter(|_| decision.reasons.contains(&Reason::InputsChanged));
            let guidance = decision
                .reasons
                .iter()
                .map(|reason| guidance(reason, files.is_some()))
                .collect();
            explanations.insert(
                name.clone(),
                Explanation {
                    guidance,
                    changed_dependencies,
                    rebuilding_dependencies,
                    files,
                },
            );
        }
        Ok(ExplainedPlan { plan, explanations })
    }
}
