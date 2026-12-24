//! Stable private copies of a product's inputs, used as its producer's working directory.
//!
//! A slot `trees/<identity>` is owned scratch. Its `owner` record names the filesystem and the
//! inodes Gihon created; anything else at these paths is refused, never adopted. Only `inputs`
//! and `staged` inside an owned slot ever change. The tree is walked by directory descriptor
//! without following links, and a file is replaced by rename, never written in place.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fmt::Debug;
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
#[cfg(target_os = "macos")]
use rustix::fs::fstatfs;
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Mode, OFlags, RenameFlags, Stat, fchmod, fstat, mkdirat, openat,
    renameat, renameat_with, statat, unlinkat,
};
#[cfg(not(target_os = "macos"))]
use rustix::fs::{ResolveFlags, fstatvfs, openat2};
use rustix::io::Errno;
use rustix::path::Arg;

use super::{Store, sync_dir, transfer};
use crate::{Input, identity};

const INPUTS: &str = "inputs";
const OWNER: &str = "owner";
const STAGED: &str = "staged";

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
/// Non-blocking, so that a FIFO put in place of a file cannot stall the build.
const FILE: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);
const DIRECTORY_MODE: Mode = Mode::from_raw_mode(0o755);
const EMPTY_MODE: Mode = Mode::from_raw_mode(0o644);

// Reject bind mounts too, even when the device number stays the same.
#[cfg(not(target_os = "macos"))]
fn open_owned(dir: impl AsFd, name: impl Arg, flags: OFlags) -> rustix::io::Result<OwnedFd> {
    openat2(dir, name, flags, Mode::empty(), ResolveFlags::NO_XDEV)
}

/// macOS has no `openat2`, but every mount there has its own device number, so the opened
/// descriptor shows whether `name` crossed one. `name` must be a single component: `flags`
/// refuse a link only at the end of a path.
#[cfg(target_os = "macos")]
fn open_owned(dir: impl AsFd, name: impl Arg, flags: OFlags) -> rustix::io::Result<OwnedFd> {
    let dir = dir.as_fd();
    let opened = openat(dir, name, flags, Mode::empty())?;
    if fstat(&opened)?.st_dev != fstat(dir)?.st_dev {
        return Err(Errno::XDEV);
    }
    Ok(opened)
}

/// A product's input tree, locked until dropped.
pub(crate) struct InputTree {
    path: PathBuf,
    lock: File,
}

impl InputTree {
    /// Absolute, and the same for every build of this product.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for InputTree {
    fn drop(&mut self) {
        // A concurrent fork can retain a duplicate descriptor until exec.
        let _ = self.lock.unlock();
    }
}

impl Store {
    /// Validate structural paths once when opening the declaration.
    pub(crate) fn validate_empty_files(empty_files: &[String]) -> Result<()> {
        layout(&[], empty_files).map(drop)
    }

    /// Make the stable tree of `product` hold exactly `files` of the project at `root`,
    /// verified against their digests, and `empty_files`, then lock it. Waits while another
    /// build of the same product holds it.
    pub(crate) fn input_tree(
        &self,
        root: &Path,
        project: &str,
        product: &str,
        files: &[Input],
        empty_files: &[String],
    ) -> Result<InputTree> {
        let layout = layout(files, empty_files)?;
        let root = fs::canonicalize(root)?;
        self.directory("trees")?;
        let trees = fs::canonicalize(&self.root)?.join("trees");
        // Reading from any slot could overlap with it being pruned and rewritten.
        let overlaps = root.starts_with(&trees)
            || trees.strip_prefix(&root).is_ok_and(|inside| {
                files
                    .iter()
                    .any(|file| Path::new(&file.path).starts_with(inside))
            });
        ensure!(
            !overlaps,
            "inputs must not lie inside the input trees at {}",
            trees.display()
        );

        let id = identity((root.as_os_str().as_encoded_bytes(), project, product))?;
        let trees_fd = openat(CWD, &trees, DIRECTORY, Mode::empty())?;
        if lstat(trees_fd.as_fd(), &id)?.is_none() {
            create_slot(&trees, &id)?;
        }
        let slot = trees.join(&id);
        let foreign = || format!("{} is not a Gihon-owned input tree", slot.display());
        let opened = open_owned(&trees_fd, &id, DIRECTORY).with_context(foreign)?;
        // Constructed before locking so that every return unlocks.
        let tree = InputTree {
            path: slot.join(INPUTS),
            lock: File::from(opened),
        };
        tree.lock
            .lock()
            .with_context(|| format!("locking {}", slot.display()))?;

        let inputs = open_owned(&tree.lock, INPUTS, DIRECTORY).with_context(foreign)?;
        let stat = fstat(&inputs)?;
        let mut record = Vec::new();
        File::from(open_owned(&tree.lock, OWNER, FILE).with_context(foreign)?)
            .take(256)
            .read_to_end(&mut record)?;
        ensure!(
            record == ownership(&id, &tree.lock, &stat)?.as_bytes(),
            foreign()
        );
        set_mode(&inputs, &stat, DIRECTORY_MODE)?;

        let source = openat(CWD, &root, DIRECTORY, Mode::empty())?;
        let owned = Slot {
            dir: tree.lock.as_fd(),
        };
        owned.sync(&source, &inputs, &layout)?;

        // The producer receives a path: it must still name the directory verified above.
        let named = statat(CWD, &tree.path, AtFlags::SYMLINK_NOFOLLOW).with_context(foreign)?;
        ensure!(
            named.st_dev == stat.st_dev && named.st_ino == stat.st_ino,
            foreign()
        );
        Ok(tree)
    }
}

enum Node<'a> {
    File(&'a Input),
    /// A zero-length file that exists only in the tree.
    Empty,
    Directory {
        children: Layout<'a>,
        /// Whether an input lies below, so that the source has this directory.
        sourced: bool,
    },
}

type Layout<'a> = BTreeMap<&'a str, Node<'a>>;

/// Refuses anything but plain relative paths that name distinct files.
fn layout<'a>(files: &'a [Input], empty_files: &'a [String]) -> Result<Layout<'a>> {
    let mut top = Layout::new();
    for file in files {
        insert(&mut top, &file.path, Node::File(file))?;
    }
    for path in empty_files {
        insert(&mut top, path, Node::Empty)?;
    }
    Ok(top)
}

fn insert<'a>(top: &mut Layout<'a>, path: &'a str, node: Node<'a>) -> Result<()> {
    let input = matches!(node, Node::File(_));
    let mut dir = top;
    let mut name = "";
    for part in path.split('/') {
        ensure!(
            !matches!(part, "" | "." | ".."),
            "unsafe input path {path:?}"
        );
        if !name.is_empty() {
            let Node::Directory { children, sourced } =
                dir.entry(name).or_insert_with(|| Node::Directory {
                    children: Layout::new(),
                    sourced: false,
                })
            else {
                bail!("input path {path:?} is below another input file");
            };
            *sourced |= input;
            dir = children;
        }
        name = part;
    }
    ensure!(
        dir.insert(name, node).is_none(),
        "conflicting input path {path:?}"
    );
    Ok(())
}

/// Names the filesystem across reboots.
#[cfg(not(target_os = "macos"))]
fn filesystem(dir: &File) -> Result<u64> {
    Ok(fstatvfs(dir)?.f_fsid)
}

/// macOS numbers devices, and so filesystem IDs, as volumes mount. The mount point is what
/// survives a reboot; hashed, to keep the ownership record short.
#[cfg(target_os = "macos")]
fn filesystem(dir: &File) -> Result<String> {
    let mount: Vec<u8> = fstatfs(dir)?
        .f_mntonname
        .iter()
        .map(|&byte| byte as u8)
        .take_while(|&byte| byte != 0)
        .collect();
    Ok(crate::digest(&mount))
}

/// What proves that Gihon created a slot: its filesystem and inodes, which survive reboots
/// as device numbers need not.
fn ownership(id: &str, slot: &File, inputs: &Stat) -> Result<String> {
    let stat = fstat(slot)?;
    ensure!(
        stat.st_dev == inputs.st_dev,
        "input tree {id} is a mount point"
    );
    Ok(format!(
        "gihon input tree {id}\n{} {} {}\n",
        filesystem(slot)?,
        stat.st_ino,
        inputs.st_ino
    ))
}

/// Build the slot aside and rename it into place: it never exists without its record, and
/// an existing path is never adopted.
fn create_slot(trees: &Path, id: &str) -> Result<()> {
    let staging = tempfile::Builder::new()
        .prefix(".tmp")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(trees)?;
    let inputs = staging.path().join(INPUTS);
    fs::create_dir(&inputs)?;
    let record = ownership(
        id,
        &File::open(staging.path())?,
        &statat(CWD, &inputs, AtFlags::SYMLINK_NOFOLLOW)?,
    )?;
    let mut owner = File::create_new(staging.path().join(OWNER))?;
    owner.write_all(record.as_bytes())?;
    owner.sync_all()?;
    sync_dir(staging.path())?;
    match renameat_with(
        CWD,
        staging.path(),
        CWD,
        trees.join(id),
        RenameFlags::NOREPLACE,
    ) {
        // Renamed away, so there is nothing left to clean up.
        Ok(()) => {
            let _ = staging.keep();
        }
        // Another build created it, or it is not ours: verification decides.
        Err(Errno::EXIST) => {}
        Err(e) => return Err(e.into()),
    }
    Ok(())
}

/// A locked and verified slot whose `inputs` are being brought up to date.
struct Slot<'a> {
    dir: BorrowedFd<'a>,
}

impl Slot<'_> {
    /// Make `tree` hold exactly `layout`, copying from `source` what differs.
    fn sync(&self, source: &OwnedFd, tree: &OwnedFd, layout: &Layout<'_>) -> Result<()> {
        for name in entries(tree)? {
            if !name.to_str().is_ok_and(|name| layout.contains_key(name)) {
                self.remove(tree.as_fd(), name.as_c_str())?;
            }
        }
        for (&name, node) in layout {
            match node {
                Node::File(input) => {
                    if !verified(tree, name, Some(input))? {
                        self.copy(source, tree, name, input)?;
                    }
                }
                Node::Empty => {
                    if !verified(tree, name, None)? {
                        self.create_empty(tree, name)?;
                    }
                }
                Node::Directory { children, sourced } => {
                    // Without an input below, nothing reads the source, which may lack it.
                    let from = sourced
                        .then(|| {
                            openat(source, name, DIRECTORY, Mode::empty())
                                .with_context(|| format!("opening input directory {name:?}"))
                        })
                        .transpose()?;
                    match lstat(tree.as_fd(), name)? {
                        Some(stat) if file_type(&stat) == FileType::Directory => {}
                        found => {
                            if found.is_some() {
                                unlinkat(tree, name, AtFlags::empty())?;
                            }
                            mkdirat(tree, name, DIRECTORY_MODE)?;
                        }
                    }
                    self.sync(
                        from.as_ref().unwrap_or(source),
                        &self.open_dir(tree.as_fd(), name)?,
                        children,
                    )?;
                }
            }
        }
        // Default APFS ignores case and Unicode form: two names of the layout can share
        // one entry, where the later silently replaces the earlier.
        #[cfg(target_os = "macos")]
        ensure!(
            entries(tree)?.len() >= layout.len(),
            "input names differ only in case or Unicode form"
        );
        Ok(())
    }

    /// Open a directory of the tree, restoring its permissions. Another filesystem mounted
    /// there is not ours to change.
    fn open_dir(&self, parent: BorrowedFd<'_>, name: impl Arg) -> Result<OwnedFd> {
        let dir = open_owned(parent, name, DIRECTORY)?;
        let stat = fstat(&dir)?;
        set_mode(&dir, &stat, DIRECTORY_MODE)?;
        Ok(dir)
    }

    /// Remove an entry of the tree. Links are unlinked, never followed.
    fn remove<N: Arg + Copy + Debug>(&self, parent: BorrowedFd<'_>, name: N) -> Result<()> {
        let stat = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if file_type(&stat) != FileType::Directory {
            return Ok(unlinkat(parent, name, AtFlags::empty())?);
        }
        let dir = self.open_dir(parent, name)?;
        for child in entries(&dir)? {
            self.remove(dir.as_fd(), child.as_c_str())?;
        }
        Ok(unlinkat(parent, name, AtFlags::REMOVEDIR)?)
    }

    /// Copy `input` to a new inode, check what arrived and rename it over `name`, so that
    /// nothing outside the tree shares or receives the bytes.
    fn copy(&self, source: &OwnedFd, tree: &OwnedFd, name: &str, input: &Input) -> Result<()> {
        let from = File::from(
            openat(source, name, FILE, Mode::empty())
                .with_context(|| format!("opening input {:?}", input.path))?,
        );
        ensure!(
            from.metadata()?.is_file(),
            "input {:?} is not a regular file",
            input.path
        );
        let to = self.stage()?;
        ensure!(
            transfer(from, &to)? == input.digest,
            "input {:?} changed after it was inventoried",
            input.path
        );
        fchmod(&to, file_mode(input))?;
        self.install(tree, name)
    }

    /// Put a new empty inode at `name`.
    fn create_empty(&self, tree: &OwnedFd, name: &str) -> Result<()> {
        fchmod(self.stage()?, EMPTY_MODE)?;
        self.install(tree, name)
    }

    /// A new private file, to be renamed into the tree by `install`.
    fn stage(&self) -> Result<File> {
        // Left by an interrupted build.
        match unlinkat(self.dir, STAGED, AtFlags::empty()) {
            Err(Errno::NOENT) => {}
            removed => removed?,
        }
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        let mode = Mode::RUSR | Mode::WUSR;
        Ok(File::from(openat(self.dir, STAGED, flags, mode)?))
    }

    /// Rename the staged file over `name`, whatever is there.
    fn install(&self, tree: &OwnedFd, name: &str) -> Result<()> {
        if lstat(tree.as_fd(), name)?.is_some_and(|stat| file_type(&stat) == FileType::Directory) {
            self.remove(tree.as_fd(), name)?;
        }
        renameat(self.dir, STAGED, tree, name)?;
        Ok(())
    }
}

/// Whether `name` already is a private copy of `input`, or a private empty file without one.
/// Repairs its mode, which leaves the modification time alone.
fn verified(dir: &OwnedFd, name: &str, input: Option<&Input>) -> Result<bool> {
    let file = match open_owned(dir, name, FILE) {
        // Absent, a link, unreadable or a socket.
        Err(Errno::NOENT | Errno::LOOP | Errno::ACCESS | Errno::NXIO) => return Ok(false),
        // What macOS reports for a socket.
        #[cfg(target_os = "macos")]
        Err(Errno::OPNOTSUPP) => return Ok(false),
        opened => File::from(opened?),
    };
    let stat = fstat(&file)?;
    // A hard link shares its bytes and mode with a path outside this copy.
    if file_type(&stat) != FileType::RegularFile || stat.st_nlink != 1 {
        return Ok(false);
    }
    let (same, mode) = match input {
        Some(input) => (
            transfer(&file, io::sink())? == input.digest,
            file_mode(input),
        ),
        None => (stat.st_size == 0, EMPTY_MODE),
    };
    if same {
        set_mode(&file, &stat, mode)?;
    }
    Ok(same)
}

fn file_mode(input: &Input) -> Mode {
    Mode::from_raw_mode(if input.executable { 0o755 } else { 0o644 })
}

fn set_mode(file: impl AsFd, stat: &Stat, mode: Mode) -> Result<()> {
    if Mode::from_raw_mode(stat.st_mode) != mode {
        fchmod(file, mode)?;
    }
    Ok(())
}

fn file_type(stat: &Stat) -> FileType {
    FileType::from_raw_mode(stat.st_mode)
}

/// The entry itself rather than what it links to, or `None` if absent.
fn lstat(dir: BorrowedFd<'_>, name: &str) -> Result<Option<Stat>> {
    match statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => Ok(None),
        stat => Ok(Some(stat?)),
    }
}

/// The names in a directory, all read before any of them changes.
fn entries(dir: &OwnedFd) -> Result<Vec<CString>> {
    let mut names = Vec::new();
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if !matches!(name.to_bytes(), b"." | b"..") {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}
