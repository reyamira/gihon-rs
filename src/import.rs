//! Adopt bytes made elsewhere as one product's artifact, without producers.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, ensure};

use crate::{Action, Artifact, Build, Manifest, Project, SCHEMA};

impl Project {
    /// Record verified bytes for recovery only. This does not establish that
    /// the current sources produced them, so a build will not reuse them.
    /// `expected` is the caller's digest of those bytes. Every dependency must
    /// be reusable from the trusted `base`. No producer runs, and the manifest
    /// holds only the product and its transitive dependencies.
    pub fn import(
        &self,
        product: &str,
        input: &Path,
        expected: &str,
        base: Option<&str>,
    ) -> Result<Build> {
        self.import_with_key(product, input, expected, None, &BTreeMap::new(), base)
    }

    /// For reuse, pass the key recorded independently at original build time.
    /// Include the exact direct dependency IDs recorded with that key.
    /// Never derive it from the checkout receiving an unknown artifact.
    pub fn import_with_key(
        &self,
        product: &str,
        input: &Path,
        expected: &str,
        expected_key: Option<&str>,
        expected_dependencies: &BTreeMap<String, String>,
        base: Option<&str>,
    ) -> Result<Build> {
        let _guard = self.store.writer_guard()?;
        let mut selected = self.selected(&[product.to_owned()])?;
        // Import dependencies always need explicit caller evidence.
        selected.local_reuse = false;
        let declared = &selected.products[product];
        ensure!(
            declared.verify.is_none() && !declared.commit_bound,
            "cannot import verification or commit-bound evidence for {product}"
        );
        let (mut plan, mut previous) = selected.prepare(base)?;
        let decision = plan
            .products
            .remove(product)
            .with_context(|| format!("unknown product {product}"))?;
        if let Some(key) = expected_key {
            ensure!(decision.key == key, "input key mismatch for {product}");
        }

        // Settle every dependency before any imported byte reaches the store.
        let mut artifacts = BTreeMap::new();
        for (name, dependency) in plan.products {
            ensure!(
                dependency.action == Action::Reuse,
                "cannot import {product}: dependency {name} is not reusable from the base ({:?})",
                dependency.reasons
            );
            let artifact = previous
                .as_mut()
                .and_then(|manifest| manifest.artifacts.remove(&name))
                .with_context(|| format!("base has no artifact for {name}"))?;
            artifacts.insert(name, artifact);
        }

        let dependencies = declared
            .dependencies
            .iter()
            .map(|name| (name.clone(), artifacts[name].id.clone()))
            .collect();
        if expected_key.is_some() || !expected_dependencies.is_empty() {
            ensure!(
                expected_key.is_some() && &dependencies == expected_dependencies,
                "expected original dependency artifact IDs for {product}"
            );
        }
        let (digest, outputs) =
            selected
                .store
                .save_outputs(input, &declared.outputs, Some(expected))?;
        let mut artifact = Artifact::new(decision, dependencies, digest, outputs, true)?;
        if expected_key.is_some() {
            artifact.verify_import_key()?;
        }
        artifacts.insert(product.to_owned(), artifact);

        let manifest = Manifest {
            schema: SCHEMA,
            project: selected.name.clone(),
            artifacts,
        };
        let digest = selected.store.save_manifest(&manifest)?;
        Ok(Build {
            digest,
            manifest,
            built: Vec::new(),
        })
    }
}
