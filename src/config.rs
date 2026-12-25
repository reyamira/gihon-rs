//! `Gihon.toml` parsing. Shared defaults and file groups expand here into
//! ordinary product declarations, so no other code or identity knows of them.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::Product;

pub(crate) struct Config {
    pub(crate) project: String,
    pub(crate) products: BTreeMap<String, Product>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    project: String,
    #[serde(default)]
    defaults: Defaults,
    /// Named lists of tracked paths, selected with `tracked_groups`.
    #[serde(default)]
    files: BTreeMap<String, Vec<String>>,
    /// Decoded as `Product` only after the defaults are applied.
    products: BTreeMap<String, toml::Table>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Defaults {
    toolchain: Option<String>,
    target: Option<String>,
    isolated: Option<bool>,
    environment: Vec<String>,
    tools: BTreeMap<String, Vec<String>>,
}

pub(crate) fn parse(text: &str) -> Result<Config> {
    let declaration: Declaration = toml::from_str(text)?;
    // The union with each product would otherwise hide a repeated name.
    let mut environment = BTreeSet::new();
    ensure!(
        declaration
            .defaults
            .environment
            .iter()
            .all(|name| environment.insert(name)),
        "duplicate environment variable in defaults"
    );
    let mut products = BTreeMap::new();
    for (name, table) in declaration.products {
        let product = resolve(table, &declaration.defaults, &declaration.files)
            .with_context(|| format!("product {name}"))?;
        products.insert(name, product);
    }
    Ok(Config {
        project: declaration.project,
        products,
    })
}

/// Explicit values win. Environment names are united, tools merge by name, and
/// `tracked` gains the paths of each group in order, without repeating one.
fn resolve(
    mut table: toml::Table,
    defaults: &Defaults,
    files: &BTreeMap<String, Vec<String>>,
) -> Result<Product> {
    // Scalars are filled before decoding: afterwards an omitted `isolated`
    // cannot be told from an explicit `false`.
    if let Some(toolchain) = &defaults.toolchain {
        table
            .entry("toolchain")
            .or_insert_with(|| toolchain.as_str().into());
    }
    if let Some(target) = &defaults.target {
        table
            .entry("target")
            .or_insert_with(|| target.as_str().into());
    }
    if let Some(isolated) = defaults.isolated {
        table.entry("isolated").or_insert_with(|| isolated.into());
    }
    let groups: Vec<String> = match table.remove("tracked_groups") {
        Some(value) => value.try_into().context("invalid tracked_groups")?,
        None => Vec::new(),
    };

    let mut product: Product = table.try_into()?;
    for name in &defaults.environment {
        if !product.environment.contains(name) {
            product.environment.push(name.clone());
        }
    }
    for (name, argv) in &defaults.tools {
        if !product.tools.contains_key(name) {
            product.tools.insert(name.clone(), argv.clone());
        }
    }
    if !groups.is_empty() {
        let mut seen: BTreeSet<_> = product.tracked.iter().collect();
        let mut extra = Vec::new();
        for group in groups {
            let paths = files
                .get(&group)
                .with_context(|| format!("unknown file group {group:?}"))?;
            extra.extend(paths.iter().filter(|path| seen.insert(*path)).cloned());
        }
        product.tracked.append(&mut extra);
    }
    Ok(product)
}
