//! What kd remembers about boat pools, and the locks that guard it.
//!
//! Each pool is a directory under kd's state directory:
//!
//! - `pool.json`: the whole record ([`Pool`]): budget, boats and leases.
//! - `pool.flock`: held around every read-modify-write of `pool.json` and
//!   around decisions that depend on it ([`PoolDir::lock`]).
//! - `locks/<boat>.flock`: held by a kd process for as long as it is using
//!   that boat ([`PoolDir::try_boat_lock`]).
//!
//! Next to them, `starts.flock` is shared by all pools ([`StartsLock`]).
//!
//! The locks are kernel `flock`s, not files holding a pid, because the kernel
//! releases them however the holder dies. A stored pid has to be judged alive
//! later, which a reused pid fools. Boat lock files are never unlinked while
//! the pool exists: two processes could then each lock a different inode
//! under the same name.
//!
//! Lock order: the pool lock is taken first, and boat locks are only ever
//! *tried*. A process holding a boat lock may wait for the pool lock, so
//! waiting for a boat lock while holding the pool lock would deadlock. The
//! starts lock comes last; its holder never waits for another lock.

use super::epoch;
use anyhow::{Context, bail};
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::info;

/// One boat of a pool.
///
/// NOTE: `name` and `id` are frozen across epochs, see [`FrozenBoat`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Boat {
    pub name: String,
    pub id: String,
    /// The delete was requested but boat did not confirm it. The boat may
    /// still bill, so it stays listed, but no lease is ever given it.
    pub dirty: bool,
    /// Belongs to a disposable lease, so its system may have been changed in
    /// ways a new tree does not undo. Never handed out again.
    pub disposable: bool,
    /// The checkout whose tree the boat holds. Only a hint for choosing
    /// boats: the boat's own record decides what a sync may reuse.
    pub tree: Option<PathBuf>,
    /// Hash of the project's package list last installed here.
    pub packages: Option<String>,
    /// Hash of the project's setup script that last completed here. Cleared
    /// when the tree is emptied, since the script may have built things in it.
    pub setup: Option<String>,
}

/// A time-bounded hold on boats. Boats are listed by id, so a later boat
/// that happens to reuse a name is never covered by an old lease.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Lease {
    pub id: String,
    /// The only checkout whose `exec` may use this lease. A boat holds one
    /// tree, so sharing a lease would wipe it on every alternation.
    pub checkout: PathBuf,
    pub label: String,
    pub boats: Vec<String>,
    pub expires: jiff::Timestamp,
    pub disposable: bool,
}

impl Lease {
    /// An expired lease holds nothing, and can no longer be renewed.
    pub fn live(&self, now: jiff::Timestamp) -> bool {
        self.expires > now
    }
}

/// Everything kd knows about one pool.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pool {
    /// The epoch of the kd that last wrote this record.
    pub epoch: u32,
    pub id: String,
    /// The boat account it was opened under ([`super::boat::Account`]).
    pub account: String,
    pub checkout: PathBuf,
    pub label: String,
    pub budget: usize,
    pub machine_type: String,
    pub created: jiff::Timestamp,
    pub boats: Vec<Boat>,
    pub leases: Vec<Lease>,
}

/// The part of the record that every kd, older or newer, can read.
///
/// `list` and `close` must work on any pool, because a pool nobody can close
/// leaves boats billing. So these fields, their names and their meaning must
/// never change, whatever the epoch. The same goes for the lock file paths,
/// which `close` uses to tell whether a boat is busy.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct FrozenPool {
    pub epoch: u32,
    pub id: String,
    pub account: String,
    pub boats: Vec<FrozenBoat>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct FrozenBoat {
    pub name: String,
    pub id: String,
}

/// Proof that the caller holds the pool lock. Released on drop.
///
/// Functions that write the record take a reference to it, so the compiler
/// catches a write outside the lock. The lock is not reentrant: taking it
/// twice in one process waits forever.
pub struct PoolLock(#[allow(dead_code)] File);

/// Exclusive use of one boat, for as long as the value lives.
pub struct BoatLock(#[allow(dead_code)] File);

/// The turn to start boats, shared by all pools on this machine.
///
/// Whether a start is free depends on every start on the account. Two pools
/// that ask boat at the same time would both be told that the last free one
/// is theirs, and one of them would pay. So it is held from asking until boat
/// has accepted the starts.
pub struct StartsLock(#[allow(dead_code)] File);

/// Take a lock, saying so when that means a noticeable wait. Commands that
/// run side by side often wait for each other for a moment.
fn wait_for(file: &File, what: &str) -> anyhow::Result<()> {
    for _ in 0..30 {
        match flock(file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(()),
            Err(rustix::io::Errno::WOULDBLOCK) => {}
            Err(e) => return Err(e).context("failed to take a lock"),
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    info!("waiting for another kd that {what}");
    flock(file, FlockOperation::LockExclusive).context("failed to take a lock")
}

/// `$XDG_STATE_HOME/kd/boatpool`, falling back to `~/.local/state`.
pub fn state_root(
    xdg_state_home: Option<PathBuf>,
    home: Option<PathBuf>,
) -> anyhow::Result<PathBuf> {
    let base = xdg_state_home
        // The XDG spec says to ignore a relative value.
        .filter(|path| path.is_absolute())
        .or_else(|| home.map(|home| home.join(".local/state")))
        .context("neither XDG_STATE_HOME nor HOME is set")?;
    Ok(base.join("kd/boatpool"))
}

/// `len` random bytes as hex. Ids only need to be unlikely to collide.
pub fn random_hex(len: usize) -> anyhow::Result<String> {
    let mut bytes = vec![0; len];
    File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .context("failed to read /dev/urandom")?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Whether `id` has the shape of a pool id. Checked before an id from the
/// command line becomes part of a path.
fn is_pool_id(id: &str) -> bool {
    id.len() == 12 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The pool a lease id belongs to. Lease ids are `<pool>-<random>`, so a
/// lease can be named on its own without searching every pool.
pub fn pool_of_lease(lease: &str) -> anyhow::Result<&str> {
    match lease.split_once('-') {
        Some((pool, _)) if is_pool_id(pool) => Ok(pool),
        _ => bail!("malformed lease id '{lease}'"),
    }
}

/// One pool's directory.
#[derive(Clone, Debug)]
pub struct PoolDir {
    path: PathBuf,
    id: String,
}

impl PoolDir {
    pub fn new(root: &Path, id: &str) -> anyhow::Result<Self> {
        if !is_pool_id(id) {
            bail!("malformed pool id '{id}'");
        }
        Ok(Self {
            path: root.join(id),
            id: id.to_owned(),
        })
    }

    /// Every pool directory under `root`, in name order.
    pub fn all(root: &Path) -> anyhow::Result<Vec<Self>> {
        let entries = match fs::read_dir(root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("failed to read {}", root.display())),
        };
        let mut pools = Vec::new();
        for entry in entries {
            let name = entry?.file_name();
            if let Some(name) = name.to_str().filter(|name| is_pool_id(name)) {
                pools.push(Self::new(root, name)?);
            }
        }
        pools.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(pools)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    fn record(&self) -> PathBuf {
        self.path.join("pool.json")
    }

    /// Write a new pool's first record.
    pub fn create(&self, pool: &Pool) -> anyhow::Result<()> {
        fs::create_dir_all(self.path.join("locks"))
            .with_context(|| format!("failed to create {}", self.path.display()))?;
        let lock = self.open_lock(&self.path.join("pool.flock"))?;
        flock(&lock, FlockOperation::LockExclusive)?;
        self.save(&PoolLock(lock), pool)
    }

    fn open_lock(&self, path: &Path) -> std::io::Result<File> {
        // Never truncated or unlinked, see the module docs.
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
    }

    /// Wait for the pool lock.
    ///
    /// The record is checked after locking: `close` removes the directory
    /// while others may be waiting, and they would then hold a lock on a
    /// file that no longer has a name.
    pub fn lock(&self) -> anyhow::Result<PoolLock> {
        let missing = || {
            format!(
                "no pool {} on this machine (see `kd boatpool list`)",
                self.id
            )
        };
        if !self.record().exists() {
            bail!(missing());
        }
        let file = self
            .open_lock(&self.path.join("pool.flock"))
            .with_context(missing)?;
        wait_for(
            &file,
            "is changing this pool (creating boats can take minutes)",
        )?;
        if !self.record().exists() {
            bail!(missing());
        }
        Ok(PoolLock(file))
    }

    /// Wait for the turn to start boats.
    pub fn lock_starts(&self) -> anyhow::Result<StartsLock> {
        let file = self.open_lock(&self.path.with_file_name("starts.flock"))?;
        wait_for(&file, "is starting boats")?;
        Ok(StartsLock(file))
    }

    /// Take `boat`'s lock, or `None` when another process is using it.
    pub fn try_boat_lock(&self, boat: &str) -> anyhow::Result<Option<BoatLock>> {
        let path = self.path.join("locks").join(format!("{boat}.flock"));
        let file = self
            .open_lock(&path)
            .with_context(|| format!("failed to open {}", path.display()))?;
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(Some(BoatLock(file))),
            Err(rustix::io::Errno::WOULDBLOCK) => Ok(None),
            Err(e) => Err(e).with_context(|| format!("failed to lock {}", path.display())),
        }
    }

    fn read(&self) -> anyhow::Result<String> {
        let path = self.record();
        fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))
    }

    /// The fields every epoch can read. Needs no lock: records are replaced
    /// whole, so a reader sees the old or the new one.
    pub fn load_frozen(&self) -> anyhow::Result<FrozenPool> {
        serde_json::from_str(&self.read()?)
            .with_context(|| format!("the record of pool {} is malformed", self.id))
    }

    /// The full record, refused when this kd does not support its epoch.
    /// A caller that goes on to write must have read it under the lock.
    pub fn load(&self) -> anyhow::Result<Pool> {
        // The epoch first: an unsupported record may well not parse.
        epoch::check_pool(self.load_frozen()?.epoch)?;
        serde_json::from_str(&self.read()?)
            .with_context(|| format!("the record of pool {} is malformed", self.id))
    }

    /// Replace the record atomically, stamped with this kd's epoch.
    pub fn save(&self, _: &PoolLock, pool: &Pool) -> anyhow::Result<()> {
        let pool = Pool {
            epoch: epoch::EPOCH,
            ..pool.clone()
        };
        let write = || -> anyhow::Result<()> {
            let mut file = tempfile::NamedTempFile::new_in(&self.path)?;
            file.write_all(serde_json::to_string_pretty(&pool)?.as_bytes())?;
            // A lost record strands boats that bill, so it must survive a
            // crash right after a boat was created.
            file.as_file().sync_all()?;
            file.persist(self.record())?;
            Ok(())
        };
        write().with_context(|| format!("failed to save the record of pool {}", self.id))
    }

    /// Forget the pool. Only for a pool whose boats are all confirmed gone.
    pub fn remove(&self, _: PoolLock) -> anyhow::Result<()> {
        fs::remove_dir_all(&self.path)
            .with_context(|| format!("failed to remove {}", self.path.display()))
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn boat(name: &str) -> Boat {
        Boat {
            name: name.into(),
            id: format!("bx_{name}"),
            dirty: false,
            disposable: false,
            tree: None,
            packages: None,
            setup: None,
        }
    }

    pub fn lease(id: &str, boats: &[&str], expires: i64) -> Lease {
        Lease {
            id: id.into(),
            checkout: "/w/a".into(),
            label: String::new(),
            boats: boats.iter().map(|name| format!("bx_{name}")).collect(),
            expires: jiff::Timestamp::from_second(expires).unwrap(),
            disposable: false,
        }
    }

    pub fn pool(boats: Vec<Boat>, leases: Vec<Lease>) -> Pool {
        Pool {
            epoch: epoch::EPOCH,
            id: "0123456789ab".into(),
            account: "me".into(),
            checkout: "/w/a".into(),
            label: String::new(),
            budget: 4,
            machine_type: "large".into(),
            created: jiff::Timestamp::UNIX_EPOCH,
            boats,
            leases,
        }
    }

    fn saved() -> (tempfile::TempDir, PoolDir, Pool) {
        let root = tempfile::tempdir().unwrap();
        let dir = PoolDir::new(root.path(), "0123456789ab").unwrap();
        let pool = pool(vec![boat("a")], vec![lease("l", &["a"], 100)]);
        dir.create(&pool).unwrap();
        (root, dir, pool)
    }

    #[test]
    fn a_saved_pool_reads_back() {
        let (root, dir, pool) = saved();
        assert_eq!(dir.load().unwrap(), pool);
        assert_eq!(PoolDir::all(root.path()).unwrap().len(), 1);
    }

    /// Pools from a kd this one does not understand must still be closable,
    /// or their boats bill with nothing able to delete them. Pins that only
    /// the frozen fields are needed for that, and that every other use is
    /// refused with the epoch as the reason rather than a parse error.
    #[test]
    fn an_unknown_epoch_still_yields_its_boats() {
        let (_root, dir, _) = saved();
        let future = r#"{"epoch": 9999, "id": "0123456789ab", "account": "me", "budget": {"new": "shape"},
                         "boats": [{"name": "a", "id": "bx_a", "berth": 3}]}"#;
        fs::write(dir.record(), future).unwrap();
        let frozen = dir.load_frozen().unwrap();
        assert_eq!(frozen.boats[0].id, "bx_a");
        let error = dir.load().unwrap_err().to_string();
        assert!(error.contains("kd cargo scode update"), "{error}");
    }

    /// Boat locks keep two kd processes off one boat. `flock` belongs to the
    /// open file, so a second open in this process stands in for another one.
    #[test]
    fn a_held_boat_lock_refuses_a_second_taker_until_dropped() {
        let (_root, dir, _) = saved();
        let held = dir.try_boat_lock("a").unwrap().unwrap();
        assert!(dir.try_boat_lock("a").unwrap().is_none());
        assert!(dir.try_boat_lock("b").unwrap().is_some());
        drop(held);
        // Another test may be starting a process right now, which holds a copy
        // of every open file until it runs its program.
        let free = || dir.try_boat_lock("a").unwrap().is_some();
        assert!((0..100).any(|_| {
            free() || {
                std::thread::sleep(Duration::from_millis(10));
                false
            }
        }));
    }

    /// Someone waiting for the lock of a pool that is being closed must not
    /// go on to act on it, and must not bring its directory back.
    #[test]
    fn a_closed_pool_cannot_be_locked() {
        let (_root, dir, _) = saved();
        dir.remove(dir.lock().unwrap()).unwrap();
        assert!(dir.lock().is_err());
        assert!(!dir.path.exists());
    }

    /// Ids from the command line become paths.
    #[test]
    fn ids_that_are_not_ids_are_refused() {
        let root = Path::new("/nonexistent");
        for bad in ["", "..", "../0123456789", "0123456789AB", "0123456789abc"] {
            assert!(PoolDir::new(root, bad).is_err(), "{bad}");
            assert!(pool_of_lease(&format!("{bad}-1")).is_err(), "{bad}");
        }
        assert_eq!(pool_of_lease("0123456789ab-ff").unwrap(), "0123456789ab");
    }

    #[test]
    fn the_state_directory_follows_xdg() {
        let home = Some(PathBuf::from("/h"));
        let fallback = Path::new("/h/.local/state/kd/boatpool");
        assert_eq!(state_root(None, home.clone()).unwrap(), fallback);
        assert_eq!(
            state_root(Some("rel".into()), home.clone()).unwrap(),
            fallback
        );
        assert_eq!(
            state_root(Some("/s".into()), home).unwrap(),
            Path::new("/s/kd/boatpool")
        );
        assert!(state_root(None, None).is_err());
    }
}
