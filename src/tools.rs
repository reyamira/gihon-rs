//! Opt-in identity of the tools and environment variables a producer relies on.
//!
//! Only declared commands run, and only digests of their arguments, their output
//! and the selected values leave this module. Errors name the declared tool only.

use std::collections::BTreeMap;
use std::env;
use std::fs::File;
use std::io;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
#[cfg(unix)]
use rustix::fs::{Access, access};
use sha2::{Digest, Sha256};

use crate::{Product, digest, identifier, identity};

pub(crate) fn validate(product: &mut Product) -> Result<()> {
    for (name, argv) in &product.tools {
        ensure!(identifier(name), "invalid tool name");
        ensure!(
            argv.first().is_some_and(|s| !s.trim().is_empty()),
            "missing command for tool {name}"
        );
    }
    // Producers never inherit GIHON_ variables, so selecting one is a mistake.
    ensure!(
        product.environment.iter().all(|name| !name.is_empty()
            && !reserved(name.as_bytes())
            && !name.contains(['=', '\0'])),
        "invalid environment variable name"
    );
    product.environment.sort();
    ensure!(
        !product
            .environment
            .windows(2)
            .any(|pair| pair[0] == pair[1]),
        "duplicate environment variable"
    );
    Ok(())
}

/// The fingerprint's toolchain and settings values. Without opt-ins these are
/// the declared label and the settings digest, so existing identities hold.
pub(crate) fn discover(root: &Path, product: &Product) -> Result<(String, String)> {
    let toolchain = if product.tools.is_empty() {
        product.toolchain.clone()
    } else {
        let mut tools = BTreeMap::new();
        for (name, argv) in &product.tools {
            let probed = probe(root, product, argv).with_context(|| format!("tool {name}"))?;
            tools.insert(name, probed);
        }
        // Older isolated fingerprints describe probes in the source directory.
        // Even identical output there cannot attest to the actual producer.
        let domain = if product.isolated {
            "gihon.tools.isolated"
        } else {
            "gihon.tools"
        };
        identity((domain, &product.toolchain, tools))?
    };
    let settings = if product.environment.is_empty() {
        identity(&product.settings)?
    } else {
        // An unset variable is distinct from an empty one.
        let environment: Vec<_> = product
            .environment
            .iter()
            .map(|name| (name, env::var_os(name)))
            .collect();
        identity(("gihon.environment", &product.settings, environment))?
    };
    Ok((toolchain, settings))
}

/// The prefix of the variables Gihon sets. Windows names ignore case.
fn reserved(name: &[u8]) -> bool {
    name.get(..6).is_some_and(|prefix| {
        if cfg!(windows) {
            prefix.eq_ignore_ascii_case(b"GIHON_")
        } else {
            prefix == b"GIHON_"
        }
    })
}

/// Dependency and output paths only exist during production.
pub(crate) fn configure(command: &mut Command, product: &Product) {
    for (key, _) in env::vars_os() {
        if reserved(key.as_encoded_bytes()) {
            command.env_remove(key);
        }
    }
    command
        .env("GIHON_TARGET", &product.target)
        .env("GIHON_TOOLCHAIN", &product.toolchain);
    for (key, value) in &product.settings {
        command.env(format!("GIHON_SETTING_{key}"), value);
    }
}

/// A command for the producer's `program`, run from `root`. Windows would find a
/// bare `bash` in System32 (WSL) before PATH, so it is resolved here.
pub(crate) fn producer_command(root: &Path, program: &str) -> Result<Command> {
    #[cfg(windows)]
    let program = resolve(root, program).context("producer command not found")?;
    #[cfg(not(windows))]
    let _ = root;
    Ok(Command::new(program))
}

/// The arguments, then digests of the executable, its stdout and its stderr.
fn probe<'a>(
    root: &Path,
    product: &Product,
    argv: &'a [String],
) -> Result<(&'a [String], String, String, String)> {
    let program = resolve(root, &argv[0]).context("command not found or not executable")?;
    let mut executable = Sha256::new();
    File::open(&program)
        .and_then(|mut file| io::copy(&mut file, &mut executable))
        .context("reading executable")?;
    let mut command = Command::new(&program);
    if product.isolated {
        configure(&mut command, product);
    }
    #[cfg(unix)]
    command.arg0(&argv[0]);
    let output = command
        .args(&argv[1..])
        .current_dir(root)
        .stdin(Stdio::null())
        .output()
        .context("starting command")?;
    ensure!(output.status.success(), "command failed: {}", output.status);
    Ok((
        argv,
        hex::encode(executable.finalize()),
        digest(&output.stdout),
        digest(&output.stderr),
    ))
}

/// Resolve both explicit paths and relative PATH entries from the producer's cwd.
#[cfg(unix)]
fn resolve(root: &Path, program: &str) -> Option<PathBuf> {
    let usable = |path: &PathBuf| path.is_file() && access(path, Access::EXEC_OK).is_ok();
    if program.contains('/') {
        return Some(root.join(program)).filter(usable);
    }
    env::split_paths(&env::var_os("PATH")?)
        .map(|dir| root.join(dir).join(program))
        .find(usable)
}

/// As on Unix, but from PATH alone, with `.exe` implied. Scripts need their
/// interpreter in the command, such as `["bash", "script.sh"]`.
#[cfg(windows)]
fn resolve(root: &Path, program: &str) -> Option<PathBuf> {
    let mut file = PathBuf::from(program);
    let complete = file.extension().is_some_and(|extension| {
        ["exe", "com", "bat", "cmd"]
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known))
    });
    if !complete {
        file.as_mut_os_string().push(".exe");
    }
    if program.contains(['/', '\\']) {
        return Some(root.join(file)).filter(|path| path.is_file());
    }
    env::split_paths(&env::var_os("PATH")?)
        // A stray `;` must not search the project.
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| root.join(dir).join(&file))
        .find(|path| path.is_file())
}
