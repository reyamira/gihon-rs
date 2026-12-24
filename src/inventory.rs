//! Content inventory of the files a product's build reads.
//!
//! Every input is a regular, symlink-free file below the project root, identified by its
//! root-relative path, content digest and executable bit. Ignored files are only seen when
//! declared as `generated` or listed by Cargo. Untracked, unignored files inside a declared
//! directory or a local Cargo package are an error rather than a silent omission.
//!
//! A local Cargo package's tracked files are all inputs. `cargo_inputs` (root-relative tracked
//! files and directories) narrows that for the selected root package only, never for path
//! dependencies, e.g. when the package directory is a whole mixed-language repository. Still
//! automatic: `src/`, the directory of every target and build script (only the file itself when
//! it sits directly in the package directory), every `.rs` file and `Cargo.toml`, the declared
//! readme and license, lockfile, workspace manifests, toolchain and Cargo config.
//!
//! The tradeoff: what `include_str!`, `#[path]`, build scripts and procedural macros read is
//! not knowable here. Such a non-Rust file outside those directories must be listed, or its
//! changes go unnoticed. The inventory shows exactly which files were kept.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

/// Why a file is an input. A file with several reasons reports the first one declared here.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Generated,
    Tracked,
    Cargo,
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct Input {
    /// Relative to the project root, `/`-separated.
    pub path: String,
    pub digest: String,
    pub source: Source,
    /// The only permission bit that is part of an input's identity.
    pub executable: bool,
}

/// Returns the product's inputs sorted by path. `root` must come from [`canonicalize`].
pub(crate) fn collect(
    root: &Path,
    product: &crate::Product,
    omitted: Option<&mut BTreeSet<String>>,
) -> Result<Vec<Input>> {
    let mut inventory = Inventory {
        root,
        inputs: BTreeMap::new(),
        scanned: BTreeSet::new(),
        narrowed: None,
        omitted,
        #[cfg(not(unix))]
        executables: BTreeSet::new(),
    };
    #[cfg(not(unix))]
    {
        inventory.executables = inventory.index_executables()?;
    }
    // Insertion order is `Source` precedence: the first reason for a path wins.
    for path in &product.generated {
        inventory.add(path, Source::Generated)?;
    }
    for path in &product.tracked {
        check_relative(path)?;
        inventory.add_tracked(path, Source::Tracked)?;
    }
    let target_dir = match &product.cargo {
        Some(manifest) => inventory.add_cargo(manifest, product.cargo_inputs.as_deref())?,
        None => None,
    };
    inventory.reject_untracked(target_dir.as_deref())?;
    if let Some(omitted) = inventory.omitted {
        omitted.retain(|path| !inventory.inputs.contains_key(path));
    }
    // Check only structural paths against the sorted inventory. Planning a
    // hit should not construct the entire directory layout just to discard it.
    for path in &product.empty_files {
        let mut ancestor = path.as_str();
        loop {
            ensure!(
                !inventory.inputs.contains_key(ancestor),
                "empty file {path:?} conflicts with input {ancestor:?}"
            );
            let Some((parent, _)) = ancestor.rsplit_once('/') else {
                break;
            };
            ancestor = parent;
        }
        let prefix = format!("{path}/");
        if let Some((file, _)) = inventory.inputs.range::<String, _>(&prefix..).next() {
            ensure!(
                !file.starts_with(&prefix),
                "empty file {path:?} conflicts with input {file:?}"
            );
        }
    }
    Ok(inventory.inputs.into_values().collect())
}

/// Files that change how Cargo builds, looked up from the root down to each package.
const CARGO_SETTINGS: [&str; 4] = [
    ".cargo/config.toml",
    ".cargo/config",
    "rust-toolchain.toml",
    "rust-toolchain",
];

struct Inventory<'a> {
    root: &'a Path,
    inputs: BTreeMap<String, Input>,
    omitted: Option<&'a mut BTreeSet<String>>,
    /// Git pathspecs whose whole contents must be accounted for.
    scanned: BTreeSet<String>,
    narrowed: Option<Boundary>,
    /// Files the Git index marks executable.
    #[cfg(not(unix))]
    executables: BTreeSet<String>,
}

/// Membership of a root package narrowed by `cargo_inputs`.
struct Boundary {
    /// The package directory as a Git pathspec.
    package: String,
    /// Root-relative members besides Rust sources and manifests, which are always members.
    paths: Vec<PathBuf>,
}

impl Boundary {
    fn contains(&self, path: &str) -> bool {
        let path = Path::new(path);
        path.extension().is_some_and(|extension| extension == "rs")
            || path.file_name().is_some_and(|name| name == "Cargo.toml")
            || self.paths.iter().any(|member| path.starts_with(member))
    }
}

impl Inventory<'_> {
    fn add(&mut self, path: &str, source: Source) -> Result<()> {
        if self.inputs.contains_key(path) {
            return Ok(());
        }
        check_relative(path)?;
        let full = self.root.join(path);
        let resolved = canonicalize(&full).with_context(|| format!("missing input {path:?}"))?;
        // The root is canonical and the path has no `..`, so any difference is a symlink.
        ensure!(resolved == full, "input {path:?} goes through a symlink");
        let metadata = fs::metadata(&full)?;
        ensure!(metadata.is_file(), "input {path:?} is not a regular file");
        let mut file =
            fs::File::open(&full).with_context(|| format!("cannot read input {path:?}"))?;
        let mut hash = sha2::Sha256::default();
        std::io::copy(&mut file, &mut hash)?;
        self.inputs.insert(
            path.to_owned(),
            Input {
                path: path.to_owned(),
                digest: hex::encode(sha2::Digest::finalize(hash)),
                source,
                #[cfg(unix)]
                executable: metadata.permissions().mode() & 0o111 != 0,
                #[cfg(not(unix))]
                executable: self.executables.contains(path),
            },
        );
        Ok(())
    }

    /// Adds every file in the Git index at or below `path`; a deleted one fails in `add`.
    fn add_tracked(&mut self, path: &str, source: Source) -> Result<()> {
        self.add_index(path, source, |_| true)?;
        self.scanned.insert(path.to_owned());
        Ok(())
    }

    /// Adds the Git index entries at or below `path` that `keep` accepts.
    fn add_index(&mut self, path: &str, source: Source, keep: impl Fn(&str) -> bool) -> Result<()> {
        let listing = self.git_ls_files(&["--stage"], [path])?;
        ensure!(!listing.is_empty(), "no Git-tracked files at {path:?}");
        for record in listing.split_terminator('\0') {
            let (stage, file) = record
                .split_once('\t')
                .context("unexpected `git ls-files --stage` output")?;
            if !keep(file) {
                if let Some(omitted) = &mut self.omitted {
                    omitted.insert(file.to_owned());
                }
                continue;
            }
            // Regular blob (not a symlink or submodule) without a merge conflict.
            ensure!(
                stage.starts_with("100") && stage.ends_with(" 0"),
                "tracked input {file:?} is a symlink, submodule or unmerged entry"
            );
            self.add(file, source)?;
        }
        Ok(())
    }

    fn reject_untracked(&self, target_dir: Option<&Path>) -> Result<()> {
        if !self.scanned.is_empty() {
            let scanned = self.scanned.iter().map(String::as_str);
            self.reject_untracked_in(scanned, target_dir, |_| true)?;
        }
        if let Some(boundary) = &self.narrowed {
            let package = [boundary.package.as_str()];
            self.reject_untracked_in(package, target_dir, |path| boundary.contains(path))?;
        }
        Ok(())
    }

    fn reject_untracked_in<'p>(
        &self,
        pathspecs: impl IntoIterator<Item = &'p str>,
        target_dir: Option<&Path>,
        is_member: impl Fn(&str) -> bool,
    ) -> Result<()> {
        let listing = self.git_ls_files(&["--others", "--exclude-standard"], pathspecs)?;
        for path in listing.split_terminator('\0') {
            let is_build_output = target_dir.is_some_and(|dir| Path::new(path).starts_with(dir));
            if !is_build_output && is_member(path) && !self.inputs.contains_key(path) {
                bail!(
                    "untracked file {path:?} is inside an input directory: \
                     track it, ignore it or declare it as generated"
                );
            }
        }
        Ok(())
    }

    fn git_ls_files<'p>(
        &self,
        options: &[&str],
        paths: impl IntoIterator<Item = &'p str>,
    ) -> Result<String> {
        let output = run(Command::new("git")
            .arg("-C")
            .arg(self.root)
            .args(["--literal-pathspecs", "ls-files", "-z"])
            .args(options)
            .arg("--")
            .args(paths)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE"))?;
        String::from_utf8(output).context("Git reported a non-UTF-8 path")
    }

    /// Windows has no executable bit, so take the one a Linux checkout gets from
    /// the index. Files outside the index are not executable.
    #[cfg(not(unix))]
    fn index_executables(&self) -> Result<BTreeSet<String>> {
        // A project with only generated inputs needs no repository.
        if !self.root.ancestors().any(|dir| dir.join(".git").exists()) {
            return Ok(BTreeSet::new());
        }
        Ok(self
            .git_ls_files(&["--stage"], [])?
            .split_terminator('\0')
            .filter_map(|record| record.strip_prefix("100755 ")?.split_once('\t'))
            .map(|(_, file)| file.to_owned())
            .collect())
    }

    /// Adds the manifest's local package closure, lockfile and Cargo settings.
    /// Returns the target directory if it is inside the project.
    fn add_cargo(
        &mut self,
        manifest: &str,
        cargo_inputs: Option<&[String]>,
    ) -> Result<Option<PathBuf>> {
        self.add(manifest, Source::Cargo)?;
        let output = run(self.cargo("metadata", &self.root.join(manifest)).args([
            "--format-version",
            "1",
            "--all-features",
            "--offline",
            "--locked",
        ])).context("offline Cargo metadata unavailable; check the lockfile, local toolchain and cached dependencies")?;
        let metadata: Metadata =
            serde_json::from_slice(&output).context("invalid `cargo metadata` output")?;

        ensure!(
            cargo_inputs.is_none() || metadata.resolve.root.is_some(),
            "`cargo_inputs` narrows one package, but {manifest:?} is a virtual workspace"
        );

        let workspace = relative(self.root, &metadata.workspace_root)?;
        self.add(&join(&workspace, "Cargo.lock"), Source::Cargo)?;

        let mut package_dirs = vec![workspace];
        for package in local_packages(&metadata) {
            let narrowing =
                cargo_inputs.filter(|_| metadata.resolve.root.as_ref() == Some(&package.id));
            package_dirs.push(self.add_package(package, narrowing)?);
        }

        let mut settings_dirs = BTreeSet::from([""]);
        for dir in &package_dirs {
            settings_dirs.extend(Path::new(dir).ancestors().filter_map(Path::to_str));
        }
        for dir in settings_dirs {
            for name in CARGO_SETTINGS {
                let path = join(dir, name);
                let full = self.root.join(&path);
                if !full.try_exists()? {
                    continue;
                }
                self.add(&path, Source::Cargo)?;
                if name.starts_with(".cargo/") {
                    let config: toml::Table = toml::from_str(&fs::read_to_string(&full)?)
                        .with_context(|| format!("invalid Cargo config {path:?}"))?;
                    ensure!(
                        !config.contains_key("include"),
                        "Cargo config {path:?} uses `include`, which is not inventoried"
                    );
                }
            }
        }

        Ok(metadata
            .target_directory
            .strip_prefix(self.root)
            .ok()
            .filter(|dir| !dir.as_os_str().is_empty())
            .map(Path::to_path_buf))
    }

    /// Adds one local package and returns its root-relative directory.
    fn add_package(&mut self, package: &Package, narrowing: Option<&[String]>) -> Result<String> {
        self.add(&relative(self.root, &package.manifest_path)?, Source::Cargo)?;
        let package_dir = package
            .manifest_path
            .parent()
            .context("package manifest has no parent directory")?;
        let dir = relative(self.root, package_dir)?;

        // Its workspace root supplies inherited fields, profiles and patches.
        let located = run(self.cargo("locate-project", &package.manifest_path).args([
            "--workspace",
            "--message-format",
            "plain",
        ]))?;
        let workspace_manifest = Path::new(std::str::from_utf8(&located)?.trim_end());
        self.add(&relative(self.root, workspace_manifest)?, Source::Cargo)?;

        // A readme or license outside the package is listed under its bare file name.
        let mut relocated = Vec::new();
        for file in [&package.readme, &package.license_file]
            .into_iter()
            .flatten()
        {
            let file = normalize(&package_dir.join(file));
            if !file.starts_with(package_dir) {
                self.add(&relative(self.root, &file)?, Source::Cargo)?;
                relocated.extend(file.file_name().map(ToOwned::to_owned));
            }
        }

        // Cargo's publication filters do not constrain rustc or build scripts.
        // Track the package directory as well as Cargo's distribution files.
        let tree = if dir.is_empty() { "." } else { &dir };
        let boundary = match narrowing {
            Some(declared) => {
                Some(self.add_narrowed(package, package_dir, &dir, tree, declared)?)
            }
            None => {
                self.add_tracked(tree, Source::Cargo)?;
                None
            }
        };

        let listed = run(self
            .cargo("package", &package.manifest_path)
            .args([
                "--list",
                "--allow-dirty",
                "--offline",
                "--locked",
                "--package",
            ])
            .arg(&package.name))?;
        for file in std::str::from_utf8(&listed)?.lines() {
            // Synthesized by Cargo; the workspace lockfile is already an input.
            if matches!(
                file,
                "Cargo.toml.orig" | "Cargo.lock" | ".cargo_vcs_info.json"
            ) {
                continue;
            }
            if relocated.iter().any(|name| name == file) && !package_dir.join(file).try_exists()? {
                continue;
            }
            // Cargo lists native separators.
            #[cfg(windows)]
            let file = &file.replace('\\', "/");
            let file = join(&dir, file);
            if boundary.as_ref().is_some_and(|b| !b.contains(&file)) {
                if let Some(omitted) = &mut self.omitted {
                    omitted.insert(file);
                }
                continue;
            }
            self.add(&file, Source::Cargo)?;
        }

        for target in &package.targets {
            let source_path = normalize(&target.src_path);
            let source = relative(self.root, &source_path)?;
            ensure!(
                source_path.starts_with(package_dir) && self.inputs.contains_key(&source),
                "Cargo target source {source:?} is not among its package's files"
            );
        }
        if boundary.is_some() {
            self.narrowed = boundary;
        }
        Ok(dir)
    }

    /// Adds the declared entries and whatever else of the package is always a member.
    fn add_narrowed(
        &mut self,
        package: &Package,
        package_dir: &Path,
        dir: &str,
        tree: &str,
        declared: &[String],
    ) -> Result<Boundary> {
        let mut paths = vec![PathBuf::from(join(dir, "src"))];
        for path in declared {
            check_relative(path)?;
            self.add_tracked(path, Source::Cargo)
                .context("invalid `cargo_inputs` entry")?;
            paths.push(PathBuf::from(path));
        }
        // Cargo detects these itself, and crate docs often `include_str!` them.
        let documents = [&package.readme, &package.license_file]
            .into_iter()
            .flatten()
            .map(|file| normalize(&package_dir.join(file)));
        let targets = package.targets.iter().map(|target| {
            let source = normalize(&target.src_path);
            match source.parent() {
                Some(parent) if parent != package_dir => parent.to_owned(),
                _ => source,
            }
        });
        for path in documents.chain(targets) {
            paths.push(relative(self.root, &path)?.into());
        }
        let boundary = Boundary {
            package: tree.to_owned(),
            paths,
        };
        self.add_index(tree, Source::Cargo, |file| boundary.contains(file))?;
        Ok(boundary)
    }

    fn cargo(&self, subcommand: &str, manifest: &Path) -> Command {
        let mut command = Command::new("cargo");
        command
            .current_dir(self.root)
            // `--offline` does not stop the rustup proxy from downloading a toolchain.
            .env("RUSTUP_AUTO_INSTALL", "0")
            .arg(subcommand)
            .arg("--manifest-path")
            .arg(manifest);
        command
    }
}

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
    workspace_members: Vec<String>,
    workspace_root: PathBuf,
    target_directory: PathBuf,
    resolve: Resolve,
}

#[derive(Deserialize)]
struct Resolve {
    root: Option<String>,
    nodes: Vec<Node>,
}

#[derive(Deserialize)]
struct Node {
    id: String,
    dependencies: Vec<String>,
}

#[derive(Deserialize)]
struct Package {
    id: String,
    name: String,
    source: Option<String>,
    manifest_path: PathBuf,
    readme: Option<PathBuf>,
    license_file: Option<PathBuf>,
    targets: Vec<Target>,
}

#[derive(Deserialize)]
struct Target {
    src_path: PathBuf,
}

/// Path packages reachable from the manifest's package, or from every member of a virtual
/// workspace. Registry and Git dependencies are pinned by the lockfile.
fn local_packages(metadata: &Metadata) -> impl Iterator<Item = &Package> {
    let nodes: HashMap<&str, &Node> = metadata
        .resolve
        .nodes
        .iter()
        .map(|node| (node.id.as_str(), node))
        .collect();
    let mut pending: Vec<&str> = match &metadata.resolve.root {
        Some(root) => vec![root],
        None => metadata
            .workspace_members
            .iter()
            .map(String::as_str)
            .collect(),
    };
    let mut reachable = BTreeSet::new();
    while let Some(id) = pending.pop() {
        if reachable.insert(id)
            && let Some(node) = nodes.get(id)
        {
            pending.extend(node.dependencies.iter().map(String::as_str));
        }
    }
    metadata
        .packages
        .iter()
        .filter(move |package| package.source.is_none() && reachable.contains(package.id.as_str()))
}

/// Rejects anything but a plain relative path: no absolute, `.`, `..`, empty or `.git` parts.
pub(crate) fn check_relative(path: &str) -> Result<()> {
    #[cfg(windows)]
    crate::store::check_path(Path::new(path))?;
    ensure!(
        !path.contains(['\\', '\0'])
            // On Windows, `C:x` is drive-relative and `file:x` is a data stream.
            && !(cfg!(windows) && path.contains(':'))
            && !Path::new(path).is_absolute()
            && path.split('/').all(|part| {
                !matches!(part, "" | "." | ".." | ".git")
                    && !(cfg!(windows) && part.eq_ignore_ascii_case(".git"))
            }),
        "unsafe input path {path:?}"
    );
    Ok(())
}

/// `fs::canonicalize` without the Windows `\\?\` disk prefix, which Git, Cargo
/// and MSYS tools do not accept. Roots passed to `collect` must come from here.
pub(crate) fn canonicalize(path: impl AsRef<Path>) -> std::io::Result<PathBuf> {
    let path = fs::canonicalize(path)?;
    #[cfg(windows)]
    if let Some(plain) = path.to_str().and_then(|path| path.strip_prefix(r"\\?\"))
        && plain.as_bytes().get(1) == Some(&b':')
    {
        return Ok(plain.into());
    }
    Ok(path)
}

/// The root-relative, `/`-separated form of an absolute path.
fn relative(root: &Path, path: &Path) -> Result<String> {
    let relative = path
        .strip_prefix(root)
        .with_context(|| format!("Cargo input {} is outside the project root", path.display()))?
        .to_str()
        .context("Cargo input path is not UTF-8")?;
    Ok(if cfg!(windows) {
        relative.replace('\\', "/")
    } else {
        relative.to_owned()
    })
}

fn join(dir: &str, file: &str) -> String {
    if dir.is_empty() {
        file.to_owned()
    } else {
        format!("{dir}/{file}")
    }
}

/// Lexically resolves `.` and `..`; the result is still symlink-checked by `add`.
fn normalize(path: &Path) -> PathBuf {
    let mut normal = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normal.pop();
            }
            other => normal.push(other),
        }
    }
    normal
}

fn run(command: &mut Command) -> Result<Vec<u8>> {
    let output = command
        .output()
        .context("cannot start input discovery command")?;
    ensure!(
        output.status.success(),
        "input discovery command failed: {}",
        output.status
    );
    Ok(output.stdout)
}
