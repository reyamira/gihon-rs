//! Resolve delivery names before building. Names are not producer inputs.

use std::env;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};

use super::{parent_of, validate_outputs};
use crate::Project;

/// A validated selection of single-file products for one new directory.
pub struct Delivery<'a> {
    project: &'a Project,
    products: &'a [String],
    filenames: Vec<String>,
    output: &'a Path,
}

impl Project {
    /// Resolve filenames for the requested products, not their prerequisites.
    /// An empty request selects every product in this project.
    pub fn prepare_delivery<'a>(
        &'a self,
        products: &'a [String],
        output: &'a Path,
    ) -> Result<Delivery<'a>> {
        let products = if products.is_empty() {
            &self.order
        } else {
            products
        };
        let mut filenames = Vec::with_capacity(products.len());
        for name in products {
            let product = self
                .products
                .get(name)
                .with_context(|| format!("unknown product {name}"))?;
            let template = product
                .filename
                .as_deref()
                .with_context(|| format!("missing filename for {name}"))?;
            ensure!(product.outputs.is_empty(), "{name} is not a single file");
            filenames.push(
                expand(template, &product.environment)
                    .with_context(|| format!("filename for {name}"))?,
            );
        }
        validate_outputs(&filenames)?;
        #[cfg(windows)]
        super::windows::check_path(output)?;
        match output.symlink_metadata() {
            Ok(_) => bail!("output already exists: {}", output.display()),
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
        ensure!(
            parent_of(output).is_dir(),
            "missing output parent directory"
        );
        Ok(Delivery {
            project: self,
            products,
            filenames,
            output,
        })
    }
}

impl Delivery<'_> {
    /// Verify and write the files from the trusted build pin, or publish nothing.
    pub fn write(self, pin: &str) -> Result<()> {
        let store = &self.project.store;
        let manifest = store.manifest(&self.project.name, pin)?;
        let mut files = Vec::with_capacity(self.products.len());
        for (name, filename) in self.products.iter().zip(&self.filenames) {
            let artifact = manifest
                .artifacts
                .get(name)
                .with_context(|| format!("manifest has no product {name}"))?;
            ensure!(artifact.outputs.is_empty(), "{name} is not a single file");
            files.push((filename, &artifact.digest));
        }
        store.extract_files(files, self.output)
    }
}

fn expand(mut template: &str, environment: &[String]) -> Result<String> {
    let mut filename = String::with_capacity(template.len());
    while let Some((prefix, rest)) = template.split_once("${") {
        let (variable, suffix) = rest.split_once('}').context("unterminated variable")?;
        ensure!(
            environment.iter().any(|name| name == variable),
            "declare {variable} in environment"
        );
        filename.push_str(prefix);
        filename.push_str(&env::var(variable).with_context(|| format!("reading {variable}"))?);
        template = suffix;
    }
    filename.push_str(template);
    Ok(filename)
}
