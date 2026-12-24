//! Trusted verification receipts and the environment of checks and packages.
//!
//! A check is a product with `[products.<name>.verify]`. Its producer only
//! decides success; Gihon then writes the artifact, a canonical receipt that is
//! fully determined by the check's recorded metadata. A receipt is therefore
//! not a signature: trust comes from the caller's pin of the manifest that
//! holds it, never from the bytes alone.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{Artifact, Decision, Product, digest};

/// Caller-chosen labels naming what a check enforces and compares against.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Verification {
    pub policy: String,
    pub baseline: String,
}

/// The part of a check's fingerprint that its inputs and command do not cover.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerificationIdentity {
    /// SHA-256 of the policy label.
    pub policy: String,
    /// SHA-256 of the baseline label.
    pub baseline: String,
    /// `<os>-<arch>` of the machine that ran the check, such as
    /// `linux-x86_64`. A pass on one platform says nothing about another.
    pub platform: String,
}

impl Verification {
    fn validate(&self) -> Result<()> {
        for (field, label) in [("policy", &self.policy), ("baseline", &self.baseline)] {
            ensure!(
                !label.trim().is_empty() && !label.contains('\0'),
                "invalid verification {field}"
            );
        }
        Ok(())
    }

    /// Digests of the labels and the platform of this process. Compute it only
    /// for work this machine runs; verify others' work from their artifacts.
    pub fn identity(&self) -> Result<VerificationIdentity> {
        self.validate()?;
        Ok(VerificationIdentity {
            policy: digest(self.policy.as_bytes()),
            baseline: digest(self.baseline.as_bytes()),
            platform: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
        })
    }
}

pub(crate) fn validate(product: &Product) -> Result<()> {
    if let Some(verify) = &product.verify {
        verify.validate()?;
        ensure!(
            product.outputs.is_empty(),
            "a check produces only its receipt and cannot declare outputs"
        );
    }
    Ok(())
}

/// Apply after inherited `GIHON_` variables have been removed. The commit is
/// visible only to products whose identity includes it.
pub(crate) fn configure(command: &mut Command, product: &Product, commit: Option<&str>) {
    if product.commit_bound
        && let Some(commit) = commit
    {
        command.env("GIHON_COMMIT", commit);
    }
    if let Some(verify) = &product.verify {
        command
            .env("GIHON_POLICY", &verify.policy)
            .env("GIHON_BASELINE", &verify.baseline);
    }
}

fn receipt(
    key: &str,
    verification: &VerificationIdentity,
    dependencies: &BTreeMap<String, String>,
) -> Result<Vec<u8>> {
    #[derive(Serialize)]
    struct Receipt<'a> {
        kind: &'static str,
        schema: u32,
        key: &'a str,
        verification: &'a VerificationIdentity,
        /// The exact dependency artifact IDs the check consumed.
        dependencies: &'a BTreeMap<String, String>,
    }
    Ok(serde_json::to_vec(&Receipt {
        kind: "gihon.verification",
        schema: crate::SCHEMA,
        key,
        verification,
        dependencies,
    })?)
}

/// Write a check's receipt to its `GIHON_OUTPUT`. Call only after its producer
/// succeeded and its inputs were confirmed unchanged.
pub(crate) fn complete(
    output: &Path,
    decision: &Decision,
    dependencies: &BTreeMap<String, String>,
) -> Result<()> {
    let verification = decision
        .fingerprint
        .verify
        .as_ref()
        .context("not a check")?;
    let bytes = receipt(&decision.key, verification, dependencies)?;
    File::create_new(output)
        .context("a check must not write GIHON_OUTPUT")?
        .write_all(&bytes)?;
    Ok(())
}

/// Require a check's artifact to be exactly the receipt its metadata implies.
/// Other artifacts pass. This reads no bytes.
pub(crate) fn validate_metadata(artifact: &Artifact) -> Result<()> {
    let Some(verification) = &artifact.fingerprint.verify else {
        return Ok(());
    };
    crate::store::check_digest(&verification.policy)?;
    crate::store::check_digest(&verification.baseline)?;
    crate::check_capability(&verification.platform)?;
    ensure!(
        !artifact.imported && !artifact.key_verified,
        "a check cannot be imported"
    );
    ensure!(
        artifact.outputs.is_empty()
            && artifact.digest
                == digest(&receipt(
                    &artifact.key,
                    verification,
                    &artifact.dependencies
                )?),
        "invalid verification receipt"
    );
    Ok(())
}
