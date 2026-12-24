//! A runner may execute only the work its caller assigns. A pinned upstream
//! result can cross this boundary; the upstream executable need not be installed.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, anyhow, ensure};

use crate::{
    Action, BuildOptions, Checkpoint, Decision, DiagnosedBuild, ExecutionPlan, Manifest, Project,
    Reason,
};

pub(crate) struct Assignment<'a> {
    pub plan: &'a ExecutionPlan,
    capabilities: BTreeSet<&'a str>,
}

impl Project {
    /// Execute a selected dependency closure of a caller-authenticated plan.
    /// Capabilities are assertions by the coordinator, not remote attestation.
    /// Use `ExecutionPlan::load` with a pin from an independent trusted channel.
    pub fn run(
        &self,
        plan: &ExecutionPlan,
        products: &[String],
        capabilities: &[String],
        options: BuildOptions<'_>,
        on_checkpoint: impl FnMut(&Checkpoint) -> Result<()>,
    ) -> Result<DiagnosedBuild> {
        let started = std::time::Instant::now();
        let (selected, assignment) = self.assign(plan, products, capabilities)?;
        selected.diagnosed(options, on_checkpoint, Some(&assignment), started)
    }

    /// Plan the same assignment as [`Project::run`] without dispatching producers
    /// or publishing evidence. Declared probes run and isolated trees may change.
    pub fn preflight(
        &self,
        plan: &ExecutionPlan,
        products: &[String],
        capabilities: &[String],
        options: BuildOptions<'_>,
    ) -> Result<crate::Plan> {
        let (selected, assignment) = self.assign(plan, products, capabilities)?;
        selected.preflight_assignment(&options, &assignment)
    }

    fn assign<'a>(
        &self,
        plan: &'a ExecutionPlan,
        products: &[String],
        capabilities: &'a [String],
    ) -> Result<(Self, Assignment<'a>)> {
        self.validate_execution_plan(plan)
            .context("validating execution plan before production")?;
        let scheduled = self.selected(&plan.order)?;
        let selected = if products.is_empty() {
            scheduled
        } else {
            scheduled.selected(products)?
        };
        let mut labels = BTreeSet::new();
        for label in capabilities {
            crate::check_capability(label)?;
            labels.insert(label.as_str());
        }
        let assignment = Assignment {
            plan,
            capabilities: labels,
        };
        Ok((selected, assignment))
    }

    /// The planned products that a runner could take from these trusted
    /// manifests or checkpoints without producers or probes, in plan order.
    /// Selection is the same as for a foreign prerequisite in [`Project::run`].
    pub fn reusable(&self, plan: &ExecutionPlan, pins: &[String]) -> Result<Vec<String>> {
        ensure!(
            plan.project == self.name,
            "execution plan is for another project"
        );
        if pins.is_empty() {
            return Ok(Vec::new());
        }
        let bases = self.load_bases(pins)?;
        let mut chosen: BTreeMap<&str, usize> = BTreeMap::new();
        let mut reusable = Vec::new();
        for name in &plan.order {
            let pinned = select(plan, name, &bases, |dep| {
                chosen
                    .get(dep)
                    .map(|&base| bases[base].artifacts[dep].id.as_str())
            })?;
            if let Pinned::Found(base) = pinned
                && self
                    .store
                    .available(&bases[base].artifacts[name])
                    .with_context(|| format!("{name}: corrupt prerequisite"))?
            {
                chosen.insert(name, base);
                reusable.push(name.clone());
            }
        }
        Ok(reusable)
    }
}

/// What the trusted bases offer in place of one product's producer.
enum Pinned {
    Absent,
    /// Why the last recorded artifact does not match the plan.
    Outdated(anyhow::Error),
    /// This dependency has no reused artifact.
    NeedsRebuild(String),
    /// Every current artifact consumed another build of a dependency.
    Unlinked,
    /// The index of the base that holds the artifact.
    Found(usize),
}

/// `reused` names the artifact ID selected for a dependency, if it is reused.
/// Availability of the selected bytes is left to the caller.
fn select<'a>(
    plan: &ExecutionPlan,
    name: &str,
    bases: &[Manifest],
    reused: impl Fn(&str) -> Option<&'a str>,
) -> Result<Pinned> {
    let mut current = Vec::new();
    let mut outdated = None;
    for (index, base) in bases.iter().enumerate() {
        let Some(artifact) = base.artifacts.get(name) else {
            continue;
        };
        match plan.validate_artifact(name, artifact) {
            Ok(()) => current.push((index, artifact)),
            Err(error) => outdated = Some(error),
        }
    }
    if current.is_empty() {
        return Ok(outdated.map_or(Pinned::Absent, Pinned::Outdated));
    }
    // Validation held every current artifact to exactly these dependencies.
    if let Some(dep) = plan.products[name]
        .dependencies
        .iter()
        .find(|dep| reused(dep).is_none())
    {
        return Ok(Pinned::NeedsRebuild(dep.clone()));
    }
    let mut linked = current.into_iter().filter(|(_, artifact)| {
        artifact
            .dependencies
            .iter()
            .all(|(dep, id)| reused(dep) == Some(id.as_str()))
    });
    let Some((index, artifact)) = linked.next() else {
        return Ok(Pinned::Unlinked);
    };
    ensure!(
        linked.all(|(_, other)| other.id == artifact.id),
        "{name}: conflicting pinned prerequisites"
    );
    Ok(Pinned::Found(index))
}

impl Assignment<'_> {
    /// A runner lacking a capability may consume an exact, complete result
    /// but must not probe or execute the producer. Every edge into that result
    /// must refer to the selected artifact of a reused dependency. Also returns
    /// the index of the base that holds the result.
    pub fn prerequisite(
        &self,
        project: &Project,
        name: &str,
        bases: &[Manifest],
        chosen: &BTreeMap<&str, usize>,
        decisions: &BTreeMap<String, Decision>,
    ) -> Result<Option<(Decision, usize)>> {
        let Some(missing) = project.products[name]
            .requires
            .iter()
            .find(|label| !self.capabilities.contains(label.as_str()))
        else {
            return Ok(None);
        };
        let pinned = select(self.plan, name, bases, |dep| {
            (decisions.get(dep)?.action == Action::Reuse)
                .then(|| bases[chosen[dep]].artifacts[dep].id.as_str())
        })?;
        let base = match pinned {
            Pinned::Found(base) => base,
            Pinned::Absent => {
                return Err(anyhow!(
                    "{name}: missing runner capability {missing} and no pinned prerequisite"
                ));
            }
            Pinned::Outdated(error) => {
                return Err(error.context(format!(
                    "{name}: pinned prerequisite does not match the plan"
                )));
            }
            Pinned::NeedsRebuild(dep) => {
                return Err(anyhow!(
                    "{name}: prerequisite {dep} needs rebuilding; rerun on a runner with capability {missing}"
                ));
            }
            Pinned::Unlinked => {
                return Err(anyhow!(
                    "{name}: pinned prerequisite consumed another build of a dependency; rerun on a runner with capability {missing}"
                ));
            }
        };
        let prior = &bases[base].artifacts[name];
        ensure!(
            project
                .store
                .available(prior)
                .with_context(|| format!("{name}: corrupt prerequisite"))?,
            "{name}: missing prerequisite bytes; receive the pinned closure or supply capability {missing}"
        );
        let dependencies = prior
            .dependencies
            .keys()
            .map(|dep| (dep.clone(), decisions[dep].key.clone()))
            .collect();
        let decision = Decision {
            key: prior.key.clone(),
            fingerprint: prior.fingerprint.clone(),
            dependencies,
            affected: false,
            action: Action::Reuse,
            reasons: vec![Reason::PinnedPrerequisite],
        };
        Ok(Some((decision, base)))
    }
}
