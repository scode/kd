//! Getting work done on a leased boat: shipping the working copy, project
//! setup, running commands, and copying files. The half that runs on the
//! boat is `remote.sh`.

use super::boat::{self, Ended};
use super::pool;
use super::state::{Boat, PoolDir, random_hex};
use anyhow::{Context, bail, ensure};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;
use tracing::{info, warn};
use xshell::Shell;

const REMOTE_SCRIPT: &str = include_str!("remote.sh");

/// The status `exec` ends with when kd, rather than the command, failed.
pub const KD_FAILED: i32 = 125;

/// How `remote.sh` starts the message when it fails itself.
const REMOTE_FAILURE: &str = "kd boatpool: ";

/// The status of a `remote.sh` that did not get its turn on the boat, and so
/// did nothing.
const REMOTE_NO_TURN: i32 = 75;

/// A path on the boat for one archive in transit. Never used twice, so that
/// a copy that outlived its kd cannot write into a later one's.
fn transit(direction: &str) -> anyhow::Result<String> {
    Ok(format!(
        "/home/user/.kd-boatpool/{direction}-{}.tar.gz",
        random_hex(8)?
    ))
}

/// The command line for one step on a boat. The random part names this very
/// call, and the boat runs only the step that was named last: a call of a kd
/// that died can still be waiting there.
fn script(action: &str, args: &[&str]) -> anyhow::Result<Vec<String>> {
    let call = random_hex(8)?;
    let command = ["bash", "-c", REMOTE_SCRIPT, "kd-boatpool", action, &call];
    let words = command.iter().chain(args);
    Ok(words.map(|word| (*word).to_owned()).collect())
}

/// Pass output on. Whoever reads ours may be gone (`kd ... | head`), which is
/// no reason to give up on the work.
pub fn forward(to_stderr: bool, text: &str) {
    let _ = if to_stderr {
        std::io::stderr().write_all(text.as_bytes())
    } else {
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(text.as_bytes())
            .and_then(|()| stdout.flush())
    };
}

/// Run a command on a boat through `remote.sh`'s `run`.
///
/// When its end is unknown, it is stopped, so that it does not go on using
/// the boat unseen. That is best effort: the boat may be out of reach. The
/// next step on the boat stops it first in any case, or fails.
fn run(boat: &Boat, args: &[&str], sink: impl FnMut(bool, &str)) -> anyhow::Result<Ended> {
    let _held = boat::hold_signals();
    let ended = boat::exec(&boat.id, &script("run", args)?, sink)?;
    if ended == Ended::Unknown
        && !matches!(
            boat::exec_last(&boat.id, &script("stop", &[])?),
            Ok(Ended::Exited(0))
        )
    {
        warn!("could not stop the command on {}", boat.name);
    }
    Ok(ended)
}

/// Turn the end of one of kd's own steps into a result.
fn check(boat: &Boat, action: &str, ended: Ended) -> anyhow::Result<()> {
    match ended {
        Ended::Exited(0) => Ok(()),
        Ended::Exited(status) => bail!("{}: {action} failed (status {status})", boat.name),
        Ended::Unknown => bail!("{}: lost contact during {action}", boat.name),
    }
}

/// Run one of kd's own steps on a boat and return its stdout. Its stderr
/// goes to ours.
fn step(boat: &Boat, action: &str, args: &[&str]) -> anyhow::Result<String> {
    let mut stdout = String::new();
    let ended = boat::exec(&boat.id, &script(action, args)?, |is_err, text| {
        if is_err {
            forward(true, text);
        } else {
            stdout.push_str(text);
        }
    })?;
    check(boat, action, ended)?;
    Ok(stdout)
}

/// Clear what an earlier lease left running, and say whether the boat is fit
/// for use. An error means that this is not known: the boat was not reached,
/// or an earlier step is still busy there.
pub fn prepare(boat: &Boat) -> anyhow::Result<bool> {
    let forward_all = |_: bool, text: &str| forward(true, text);
    let ended = boat::exec(&boat.id, &script("prepare", &[])?, forward_all)?;
    match ended {
        Ended::Unknown | Ended::Exited(REMOTE_NO_TURN) => check(boat, "prepare", ended)?,
        Ended::Exited(_) => {}
    }
    Ok(ended == Ended::Exited(0))
}

// ── The checkout ─────────────────────────────────────────────────────────

/// The git or jj checkout a command was started in.
#[derive(Clone, Debug)]
pub struct Checkout {
    pub root: PathBuf,
    /// The current directory below `root`; commands run in the same place.
    below: PathBuf,
    jj: bool,
}

/// Run a local command and return its stdout.
fn output(command: &mut Command) -> anyhow::Result<Vec<u8>> {
    let shown = format!("{command:?}");
    let output = command
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("failed to run {shown}"))?;
    ensure!(
        output.status.success(),
        "{shown} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output.stdout)
}

fn text(bytes: Vec<u8>) -> anyhow::Result<String> {
    Ok(String::from_utf8(bytes)?.trim().to_owned())
}

/// Whether `path` can be recreated on a boat. `remote.sh` applies the same
/// rule before it removes anything; checking here fails sooner.
fn is_supported_root(path: &Path) -> bool {
    let Some(path) = path.to_str() else {
        return false;
    };
    let plain = |part: &str| {
        !matches!(part, "" | "." | "..")
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._+@-".contains(&b))
    };
    let parts: Vec<&str> = path.split('/').skip(1).collect();
    path.starts_with('/')
        && parts.len() >= 2
        && parts.iter().all(|part| plain(part))
        && !(parts[0] == "home" && parts[1] == "user")
}

impl Checkout {
    /// Find the checkout around `cwd`: the nearest directory with a `.jj` or
    /// a `.git`. With both (a colocated repository), jj decides what the
    /// working copy is.
    pub fn find(cwd: &Path) -> anyhow::Result<Self> {
        let cwd = cwd.canonicalize()?;
        let root = cwd
            .ancestors()
            .find(|dir| dir.join(".jj").exists() || dir.join(".git").exists())
            .with_context(|| format!("{} is not in a git or jj checkout", cwd.display()))?;
        ensure!(
            is_supported_root(root),
            "cannot use a checkout at {}: the path must have at least two components, use only \
             letters, digits and ._+@-, and lie outside /home/user",
            root.display()
        );
        Ok(Self {
            root: root.to_owned(),
            below: cwd.strip_prefix(root)?.to_owned(),
            jj: root.join(".jj").exists(),
        })
    }

    fn git(&self, args: &[&str]) -> anyhow::Result<Vec<u8>> {
        output(Command::new("git").arg("-C").arg(&self.root).args(args))
    }

    /// The files to ship, relative to the root, and a name for this state of
    /// the source.
    fn files(&self, untracked: bool) -> anyhow::Result<(Vec<PathBuf>, String)> {
        let (listed, source) = if self.jj {
            ensure!(
                !untracked,
                "--untracked is for git: jj already includes every file it does not ignore"
            );
            // jj warns on stderr about files it does not track, such as large
            // ones. Those are not shipped, so the user has to see it.
            let jj = |args: &[&str]| {
                output(
                    Command::new("jj")
                        .current_dir(&self.root)
                        .args(args)
                        .stderr(Stdio::inherit()),
                )
            };
            // Only the listing snapshots the working copy, so the two agree.
            let listed = jj(&["file", "list", "-r", "@", "-T", r#"path ++ "\0""#])?;
            let commit = jj(&[
                "log",
                "--ignore-working-copy",
                "-r",
                "@",
                "--no-graph",
                "-T",
                "commit_id",
            ])?;
            (listed, text(commit)?)
        } else {
            let mut listed = self.git(&["ls-files", "-z", "--cached", "--deduplicate"])?;
            let others = self.git(&["ls-files", "-z", "--others", "--exclude-standard"])?;
            let count = others.iter().filter(|byte| **byte == 0).count();
            if untracked {
                listed.extend(others);
            } else if count > 0 {
                warn!(
                    "{count} untracked files are not shipped (add them, or pass --untracked to \
                     include them)"
                );
            }
            // A new repository has no commit yet.
            let head = self.git(&["rev-parse", "--verify", "-q", "HEAD"]);
            let head = head.map_or_else(|_| Ok("no commit".to_owned()), text)?;
            (listed, format!("{head} plus the working copy"))
        };
        let mut files = Vec::new();
        for name in listed
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
        {
            let path = PathBuf::from(OsStr::from_bytes(name));
            match fs::symlink_metadata(self.root.join(&path)) {
                // git lists a submodule as one entry, which is a directory.
                Ok(meta) if meta.is_dir() => {
                    warn!("the submodule {} is not shipped", path.display());
                }
                Ok(_) => files.push(path),
                // Tracked but deleted in the working copy.
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e).with_context(|| path.display().to_string()),
            }
        }
        Ok((files, source))
    }
}

/// Write a compressed archive to a temporary file.
fn pack(
    fill: impl FnOnce(&mut tar::Builder<GzEncoder<File>>) -> anyhow::Result<()>,
) -> anyhow::Result<tempfile::NamedTempFile> {
    let file = tempfile::NamedTempFile::new()?;
    // The fastest level: the network is rarely slower than a better one.
    let encoder = GzEncoder::new(file.reopen()?, Compression::fast());
    let mut archive = tar::Builder::new(encoder);
    archive.follow_symlinks(false);
    fill(&mut archive)?;
    archive.into_inner()?.finish()?.sync_data()?;
    Ok(file)
}

/// Upload an archive and return its path on the boat.
fn upload(boat: &Boat, archive: &tempfile::NamedTempFile) -> anyhow::Result<String> {
    // The directory exists: preparing the boat for its lease made it.
    let remote = transit("in")?;
    boat::copy(
        boat::local(archive.path())?,
        &boat::on_boat(&boat.id, &remote),
    )?;
    Ok(remote)
}

/// Make the boat's tree match the working copy, and return the source name.
///
/// `boat` is updated along with the record. When the tree is emptied, the
/// setup script counts as not run: what it built in the tree is gone.
fn sync(
    dir: &PoolDir,
    boat: &mut Boat,
    checkout: &Checkout,
    fresh: bool,
    untracked: bool,
) -> anyhow::Result<String> {
    let started = Instant::now();
    let (files, source) = checkout.files(untracked)?;
    let archive = pack(|archive| {
        for file in &files {
            archive
                .append_path_with_name(checkout.root.join(file), file)
                .with_context(|| format!("failed to pack {}", file.display()))?;
        }
        Ok(())
    })?;
    let remote = upload(boat, &archive)?;
    let root = checkout.root.to_str().context("checked by find")?;
    // Recorded before the tree changes, so the record never claims a tree
    // that is half replaced for someone else, or a setup that is gone.
    if fresh || boat.tree.as_ref() != Some(&checkout.root) {
        pool::update_boat(dir, boat, |boat| {
            boat.tree = Some(checkout.root.clone());
            boat.setup = None;
        })?;
    }
    let fresh = if fresh { "1" } else { "0" };
    let answer = step(boat, "sync", &[&remote, root, &source, fresh]);
    // The tree can also have been deleted on the boat, which only the boat
    // knows. After a failure it may have been emptied without saying so.
    if answer.as_ref().map_or(true, |a| a.trim() == "emptied") {
        pool::update_boat(dir, boat, |boat| boat.setup = None)?;
    }
    answer?;
    info!(
        "synced {} files to {} in {:.1} s",
        files.len(),
        boat.name,
        started.elapsed().as_secs_f32()
    );
    Ok(source)
}

// ── Project setup ────────────────────────────────────────────────────────

/// A project's `.kd/boatpool.toml`.
///
/// Unknown keys are errors: a misspelled `packages` would otherwise show up
/// much later, as a build failure on the boat.
#[derive(Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// Apt packages to install.
    packages: Vec<String>,
    /// Script to run from the tree's root, relative to it.
    setup: Option<String>,
    /// Refuse to start a command with less free disk than this.
    min_free_gb: u32,
}

impl Config {
    /// Read `file`, or the checkout's own configuration if it has one.
    fn load(root: &Path, file: Option<&Path>) -> anyhow::Result<Self> {
        let path = file.map_or_else(|| root.join(".kd/boatpool.toml"), Path::to_owned);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if file.is_none() && e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(e) => return Err(e).with_context(|| format!("failed to read {}", path.display())),
        };
        let config: Self =
            toml::from_str(&text).with_context(|| format!("{} is invalid", path.display()))?;
        for package in &config.packages {
            let plain = |b: u8| b.is_ascii_alphanumeric() || b"+.-:".contains(&b);
            ensure!(
                package.bytes().all(plain) && !package.starts_with('-') && !package.is_empty(),
                "{}: '{package}' is not an apt package name",
                path.display()
            );
        }
        Ok(config)
    }

    /// Changes whenever packages have to be installed. `None` without any.
    fn packages_hash(&self) -> Option<String> {
        (!self.packages.is_empty()).then(|| hash(self.packages.join("\n").as_bytes()))
    }

    /// Changes whenever the setup script has to run again: with the script,
    /// and with the packages, which it may depend on. `None` without a script.
    fn setup_hash(&self, root: &Path) -> anyhow::Result<Option<String>> {
        let Some(setup) = &self.setup else {
            return Ok(None);
        };
        let mut content = format!("{setup}\0{}\0", self.packages.join("\n")).into_bytes();
        content.extend(
            fs::read(root.join(setup))
                .with_context(|| format!("failed to read the setup script {setup}"))?,
        );
        Ok(Some(hash(&content)))
    }
}

fn hash(content: &[u8]) -> String {
    let digest = Sha256::digest(content);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Run what this boat has not had yet of the project's setup. The boat
/// remembers a part only once it succeeded, so a failed one runs again next
/// time.
fn set_up(
    dir: &PoolDir,
    boat: &mut Boat,
    checkout: &Checkout,
    config: &Config,
) -> anyhow::Result<()> {
    let packages = config.packages_hash();
    if packages.is_some() && packages != boat.packages {
        info!("installing the project's packages on {}", boat.name);
        let names: Vec<&str> = config.packages.iter().map(String::as_str).collect();
        step(boat, "packages", &names)?;
        pool::update_boat(dir, boat, |boat| boat.packages = packages)?;
    }
    let setup = config.setup_hash(&checkout.root)?;
    if let Some(script) = &config.setup
        && setup != boat.setup
    {
        info!("running the project's setup on {}", boat.name);
        // Forgotten first: a run that fails halfway may have undone what the
        // recorded one did.
        pool::update_boat(dir, boat, |boat| boat.setup = None)?;
        let root = checkout.root.to_str().context("checked by find")?;
        let script = format!("./{script}");
        let args = [root, "0", "bash", &script];
        // On stderr, because our stdout is the command's.
        let ended = run(boat, &args, |_, text| forward(true, text))?;
        check(boat, "setup", ended)?;
        pool::update_boat(dir, boat, |boat| boat.setup = setup)?;
    }
    Ok(())
}

// ── Commands ─────────────────────────────────────────────────────────────

pub struct ExecRequest<'a> {
    pub lease: &'a str,
    pub boat: Option<&'a str>,
    pub out: Option<&'a Path>,
    pub sync: bool,
    pub fresh: bool,
    pub untracked: bool,
    pub env: &'a [String],
    pub config: Option<&'a Path>,
    pub command: &'a [String],
}

/// Create `out`, which must not hold anything yet: files of two runs mixed in
/// one directory cannot be told apart.
fn claim_out(out: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(out).with_context(|| format!("failed to create {}", out.display()))?;
    ensure!(
        fs::read_dir(out)?.next().is_none(),
        "{} is not empty: give every exec its own --out",
        out.display()
    );
    Ok(())
}

/// Sync, set up, run the command, and return its status.
pub fn exec(root: &Path, cwd: &Path, request: ExecRequest) -> anyhow::Result<i32> {
    let checkout = Checkout::find(cwd)?;
    for pair in request.env {
        ensure!(
            pair.split_once('=')
                .is_some_and(|(name, _)| !name.is_empty() && !name.starts_with('-')),
            "--env takes NAME=VALUE, not '{pair}'"
        );
    }
    // Everything that can be wrong locally is checked before the boat is used.
    let config = if request.sync || request.config.is_some() {
        Config::load(&checkout.root, request.config)?
    } else {
        Config::default()
    };
    if let Some(out) = request.out {
        claim_out(out)?;
    }
    let (dir, mut boat, _boat_lock) =
        pool::use_boat(root, request.lease, request.boat, &checkout.root)?;
    pool::ensure_command_ttl(&Shell::new()?, &dir, &boat.id)?;

    let tree = checkout.root.join(&checkout.below);
    let (source, directory) = if request.sync {
        let source = sync(&dir, &mut boat, &checkout, request.fresh, request.untracked)?;
        set_up(&dir, &mut boat, &checkout, &config)?;
        (
            source,
            tree.to_str()
                .context("the current directory is not UTF-8")?,
        )
    } else {
        // Without a sync there may be no tree, so these start in the home
        // directory.
        ("not synced".to_owned(), "/home/user")
    };

    let min_free = config.min_free_gb.to_string();
    let mut args = vec![directory, &min_free];
    if !request.env.is_empty() {
        args.push("env");
        args.extend(request.env.iter().map(String::as_str));
    }
    args.extend(request.command.iter().map(String::as_str));

    let mut console = match request.out {
        Some(out) => Some(File::create(out.join("console.log"))?),
        None => None,
    };
    let started = Instant::now();
    let mut remote_failure = false;
    let ended = run(&boat, &args, |is_err, text| {
        remote_failure |= is_err && text.lines().any(|line| line.starts_with(REMOTE_FAILURE));
        if let Some(file) = &mut console
            && let Err(e) = file.write_all(text.as_bytes())
        {
            warn!("console.log is incomplete from here on: {e}");
            console = None;
        }
        forward(is_err, text);
    })?;
    let (status, result) = match (ended, boat::interrupted()) {
        (Ended::Exited(KD_FAILED | REMOTE_NO_TURN), _) if remote_failure => {
            (KD_FAILED, "kd failed before the command started".to_owned())
        }
        (Ended::Exited(status), _) => (status, status.to_string()),
        (Ended::Unknown, Some(signal)) => {
            (128 + signal, format!("stopped by signal {signal} to kd"))
        }
        (Ended::Unknown, None) => {
            warn!(
                "lost contact with {} before the command's end was confirmed",
                boat.name
            );
            (KD_FAILED, "unknown, counted as failed".to_owned())
        }
    };
    if let Some(out) = request.out {
        fs::write(
            out.join("summary.txt"),
            format!(
                "command: {:?}\ndirectory: {directory}\nsource: {source}\nboat: {} ({})\n\
                 elapsed: {} s\nstatus: {result}\n",
                request.command,
                boat.name,
                boat.id,
                started.elapsed().as_secs(),
            ),
        )?;
    }
    Ok(status)
}

// ── Copies ───────────────────────────────────────────────────────────────

/// A path on the boat: absolute, or relative to the tree's root.
fn remote_path(checkout: &Checkout, path: &str) -> anyhow::Result<String> {
    ensure!(!path.is_empty(), "the remote path is empty");
    let joined = checkout.root.join(path);
    Ok(joined.to_str().context("checked by find")?.to_owned())
}

/// Copy a file or a directory's contents to `remote`.
///
/// Refuses a path inside the checkout while the boat does not hold it: the
/// first `exec` would empty the tree and silently lose the copy.
pub fn push(
    root: &Path,
    cwd: &Path,
    lease: &str,
    boat: Option<&str>,
    local: &Path,
    remote: &str,
) -> anyhow::Result<()> {
    let checkout = Checkout::find(cwd)?;
    let remote = remote_path(&checkout, remote)?;
    let meta = fs::metadata(local).with_context(|| format!("cannot read {}", local.display()))?;
    let (_, boat, _boat_lock) = pool::use_boat(root, lease, boat, &checkout.root)?;
    ensure!(
        !Path::new(&remote).starts_with(&checkout.root)
            || boat.tree.as_ref() == Some(&checkout.root),
        "{} does not have this checkout yet: run an `exec` on it first",
        boat.name
    );
    let archive = pack(|archive| {
        if meta.is_dir() {
            archive.append_dir_all("payload", local)?;
        } else {
            // Resolved, so that a symlink arrives as the file it names.
            archive.append_path_with_name(local.canonicalize()?, "payload")?;
        }
        Ok(())
    })?;
    let uploaded = upload(&boat, &archive)?;
    step(&boat, "push", &[&uploaded, &remote]).map(drop)
}

/// Copy a file or directory back to `local`, which must not exist yet.
pub fn pull(
    root: &Path,
    cwd: &Path,
    lease: &str,
    boat: Option<&str>,
    remote: &str,
    local: &Path,
) -> anyhow::Result<()> {
    let checkout = Checkout::find(cwd)?;
    let remote = remote_path(&checkout, remote)?;
    ensure!(
        fs::symlink_metadata(local).is_err(),
        "{} already exists",
        local.display()
    );
    let (_, boat, _boat_lock) = pool::use_boat(root, lease, boat, &checkout.root)?;
    let packed = transit("out")?;
    let kind = step(&boat, "pull", &[&packed, &remote])?;
    // Unpacked next to the destination and moved into place, so a failed
    // copy leaves nothing that looks complete.
    let parent = match local.parent() {
        Some(parent) if parent != Path::new("") => parent,
        _ => Path::new("."),
    };
    let staging = tempfile::tempdir_in(parent)
        .with_context(|| format!("cannot write to {}", parent.display()))?;
    let archive = staging.path().canonicalize()?.join("out.tar.gz");
    boat::copy(&boat::on_boat(&boat.id, &packed), boat::local(&archive)?)?;
    let unpacked = staging.path().join("out");
    fs::create_dir(&unpacked)?;
    // `unpack` refuses entries that would land outside the directory.
    tar::Archive::new(GzDecoder::new(File::open(&archive)?)).unpack(&unpacked)?;
    let result = match kind.trim() {
        "file" => unpacked.join("payload"),
        "directory" => unpacked,
        other => bail!("unexpected answer from the boat: '{other}'"),
    };
    fs::rename(&result, local).with_context(|| format!("failed to create {}", local.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("repo");
        fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q"]);
        (dir, root)
    }

    fn git(root: &Path, args: &[&str]) {
        output(Command::new("git").arg("-C").arg(root).args(args)).unwrap();
    }

    /// What is shipped is what gets built, so it must be the working copy
    /// as it is on disk: edits and unusual names included, deleted and
    /// ignored files not.
    #[test]
    fn a_git_checkout_ships_its_tracked_files_as_they_are_on_disk() {
        let (_dir, root) = repo();
        for name in ["kept", "deleted", "odd\nname", "ignored"] {
            fs::write(root.join(name), "x").unwrap();
        }
        fs::write(root.join(".gitignore"), "ignored\n").unwrap();
        git(
            &root,
            &["add", "kept", "deleted", "odd\nname", ".gitignore"],
        );
        fs::remove_file(root.join("deleted")).unwrap();
        fs::write(root.join("new"), "x").unwrap();
        std::os::unix::fs::symlink("nowhere", root.join("link")).unwrap();

        let checkout = Checkout::find(&root).unwrap();
        let names = |untracked| {
            let (mut files, _) = checkout.files(untracked).unwrap();
            files.sort();
            files
        };
        let tracked = [".gitignore", "kept", "odd\nname"].map(PathBuf::from);
        assert_eq!(names(false), tracked);
        let all = [".gitignore", "kept", "link", "new", "odd\nname"].map(PathBuf::from);
        assert_eq!(names(true), all);
    }

    /// The boat tells calls apart by their names alone. With equal names a
    /// dead kd's leftover would pass for the current step.
    #[test]
    fn every_call_has_a_name_of_its_own() {
        let name = || script("stop", &[]).unwrap()[5].clone();
        assert_ne!(name(), name());
    }

    /// Commands run in the same place below the root as they were started.
    #[test]
    fn a_checkout_is_found_from_below() {
        let (_dir, root) = repo();
        fs::create_dir_all(root.join("a/b")).unwrap();
        let checkout = Checkout::find(&root.join("a/b")).unwrap();
        assert_eq!(checkout.root, root);
        assert_eq!(checkout.below, Path::new("a/b"));
        assert!(Checkout::find(Path::new("/")).is_err());
    }

    /// The boat removes and recreates this path as root.
    #[test]
    fn only_plain_checkout_paths_are_supported() {
        for good in [
            "/home/me/git/x",
            "/Users/me/x",
            "/home/users/x",
            "/tmp/a.b_c+d@e-f",
        ] {
            assert!(is_supported_root(Path::new(good)), "{good}");
        }
        for bad in [
            "/",
            "/x",
            "x/y",
            "/a/../b",
            "/a/./b",
            "/a b/c",
            "/a/b'c",
            "/home/user",
            "/home/user/x",
        ] {
            assert!(!is_supported_root(Path::new(bad)), "{bad}");
        }
    }

    /// Each part must run again when anything it depends on changes, and only
    /// then, since it can take minutes.
    #[test]
    fn the_setup_hashes_follow_the_packages_and_the_script() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".kd/boatpool.toml");
        fs::create_dir(dir.path().join(".kd")).unwrap();
        let load = |text: &str| {
            fs::write(&file, text).unwrap();
            Config::load(dir.path(), None)
        };
        let setup = |config: &Config| config.setup_hash(dir.path()).unwrap();

        let none = load("min_free_gb = 5").unwrap();
        assert_eq!((none.packages_hash(), setup(&none)), (None, None));
        let packages = load("packages = ['musl-tools', 'libstdc++6']").unwrap();
        assert_ne!(
            packages.packages_hash(),
            load("packages = ['file']").unwrap().packages_hash()
        );

        fs::write(dir.path().join("s.sh"), "one").unwrap();
        let script = load("setup = 's.sh'").unwrap();
        let before = setup(&script);
        assert_eq!(before, setup(&script));
        let more = load("setup = 's.sh'\npackages = ['file']").unwrap();
        assert_ne!(before, setup(&more));
        fs::write(dir.path().join("s.sh"), "two").unwrap();
        assert_ne!(before, setup(&script));

        assert!(load("package = ['typo']").is_err());
        assert!(load("packages = ['-oDebug=1']").is_err());
    }

    /// Most projects have no configuration, but one named by hand must exist.
    #[test]
    fn only_a_named_configuration_file_has_to_exist() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Config::load(dir.path(), None).unwrap(), Config::default());
        assert!(Config::load(dir.path(), Some(&dir.path().join("x"))).is_err());
    }
}
