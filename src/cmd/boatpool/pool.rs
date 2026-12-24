//! Pools and leases: creating, choosing, holding and deleting boats.
//!
//! The rules that cost money when broken live here: the budget, "only free
//! starts", and never losing track of a boat that may still bill.

use super::boat::{self, Account, Standing};
use super::state::{
    self, Boat, BoatLock, FrozenBoat, Lease, Pool, PoolDir, PoolLock, pool_of_lease, random_hex,
};
use super::work;
use anyhow::{Context, bail};
use jiff::{SignedDuration, Timestamp};
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tracing::{info, warn};
use xshell::Shell;

/// Every lease and exec leaves a boat at least this long before its hard
/// deadline. A boat is deleted at the deadline even in the middle of a
/// command, so this is also the longest command that is sure to finish.
const MIN_TTL: SignedDuration = SignedDuration::from_hours(3);

/// How far a leased boat's deadline lies past the lease's expiry.
const LEASE_MARGIN: SignedDuration = SignedDuration::from_mins(30);

/// The longest a lease can be taken or renewed for. It bounds how long a
/// forgotten lease keeps its boats from others.
pub const MAX_LEASE_MINUTES: i64 = 240;

/// The lifetime a boat needs so that a lease until `expires` can count on it.
fn ttl_for(expires: Timestamp, now: Timestamp) -> SignedDuration {
    MIN_TTL.max(expires.duration_since(now) + LEASE_MARGIN)
}

/// Boat ids no new lease may take: those of unexpired leases, and every
/// disposable boat until it is deleted, whatever became of its lease.
fn taken(pool: &Pool, now: Timestamp) -> HashSet<String> {
    let leased = pool.leases.iter().filter(|lease| lease.live(now));
    let disposable = pool.boats.iter().filter(|boat| boat.disposable);
    leased
        .flat_map(|lease| lease.boats.iter().cloned())
        .chain(disposable.map(|boat| boat.id.clone()))
        .collect()
}

/// The free boats in the order a lease from `checkout` should try them:
/// those with this checkout's tree (no cold build), then those with none,
/// then those with another checkout's, whose work would be thrown away. A
/// disposable lease deletes its boats, so it takes our own tree last.
fn candidates(pool: &Pool, checkout: &Path, disposable: bool, now: Timestamp) -> Vec<Boat> {
    let taken = taken(pool, now);
    let rank = |boat: &Boat| match &boat.tree {
        Some(tree) if tree == checkout => {
            if disposable {
                3
            } else {
                0
            }
        }
        None => 1,
        Some(_) => 2,
    };
    let mut free: Vec<Boat> = pool
        .boats
        .iter()
        .filter(|boat| !boat.dirty && !taken.contains(&boat.id))
        .cloned()
        .collect();
    free.sort_by_key(rank);
    free
}

/// Bring the record in line with what boat says, and return the ids of the
/// boats that can be used now.
///
/// A boat is dropped only on boat's word that it is gone. A boat labelled as
/// ours that the record lacks (kd died while creating it) is added as dirty:
/// it bills, so `close` must see it, but it was never set up for use.
fn reconcile(
    sh: &Shell,
    dir: &PoolDir,
    lock: &PoolLock,
    pool: &mut Pool,
) -> anyhow::Result<HashSet<String>> {
    let listed = boat::list_pool(sh, &pool.id)?;
    let account = Account::new(&pool.account);
    let before = pool.boats.clone();
    let mut live = HashSet::new();
    pool.boats.retain_mut(|boat| {
        // Boat's listing is one page, so absence from it proves nothing.
        let standing = match listed.iter().find(|listed| listed.id == boat.id) {
            Some(listed) => {
                // Boat gave up on it, and nothing here brings it back.
                boat.dirty |= listed.state == "error";
                boat::standing(&listed.state)
            }
            None => boat::probe(&boat.id, &account),
        };
        match standing {
            Standing::Live => {
                live.insert(boat.id.clone());
            }
            Standing::Gone => info!("{} is gone (deleted, or past its deadline)", boat.name),
            Standing::Unsure if boat.dirty => info!("{} is of no more use", boat.name),
            Standing::Unsure => warn!("{}: state unclear; keeping it but not using it", boat.name),
        }
        standing != Standing::Gone
    });
    for stray in listed {
        let known = before.iter().any(|boat| boat.id == stray.id);
        if !known && boat::standing(&stray.state) != Standing::Gone {
            let name = stray.name.unwrap_or_else(|| stray.id.clone());
            warn!("{name} belongs to this pool but was not recorded");
            pool.boats.push(Boat {
                name,
                id: stray.id,
                dirty: true,
                disposable: false,
                tree: None,
                packages: None,
                setup: None,
            });
        }
    }
    if pool.boats != before {
        dir.save(lock, pool)?;
    }
    Ok(live)
}

/// Delete boats and drop them from the record. One whose deletion boat does
/// not confirm stays, marked dirty. Returns the names of those.
fn delete_boats(
    dir: &PoolDir,
    lock: &PoolLock,
    pool: &mut Pool,
    ids: &HashSet<String>,
) -> anyhow::Result<Vec<String>> {
    let account = &Account::new(&pool.account);
    let gone: HashSet<&String> = std::thread::scope(|scope| {
        let deletions: Vec<_> = ids
            .iter()
            .map(|id| (id, scope.spawn(move || boat::delete(id, account))))
            .collect();
        deletions
            .into_iter()
            .filter_map(|(id, done)| done.join().unwrap_or(false).then_some(id))
            .collect()
    });
    pool.boats.retain(|boat| !gone.contains(&boat.id));
    let mut stuck = Vec::new();
    for boat in &mut pool.boats {
        if ids.contains(&boat.id) {
            boat.dirty = true;
            stuck.push(boat.name.clone());
        }
    }
    dir.save(lock, pool)?;
    Ok(stuck)
}

/// The boats nobody may use any more: dirty ones, and disposable ones whose
/// lease is over.
fn useless(pool: &Pool, now: Timestamp) -> Vec<&Boat> {
    let live = pool.leases.iter().filter(|lease| lease.live(now));
    let leased: HashSet<&String> = live.flat_map(|lease| &lease.boats).collect();
    let boats = pool.boats.iter();
    boats
        .filter(|boat| boat.dirty || (boat.disposable && !leased.contains(&boat.id)))
        .collect()
}

/// Delete the [`useless`] boats, so that they stop counting against the
/// budget. One that is still in use is left for the next time.
fn sweep(dir: &PoolDir, lock: &PoolLock, pool: &mut Pool) -> anyhow::Result<()> {
    let mut held = Vec::new();
    let mut doomed = HashSet::new();
    for boat in useless(pool, Timestamp::now()) {
        if let Some(lock) = dir.try_boat_lock(&boat.name)? {
            held.push(lock);
            doomed.insert(boat.id.clone());
        }
    }
    if doomed.is_empty() {
        return Ok(());
    }
    info!("deleting {} boats that can no longer be used", doomed.len());
    let stuck = delete_boats(dir, lock, pool, &doomed)?;
    if !stuck.is_empty() {
        warn!("boat did not confirm deleting {}", stuck.join(", "));
    }
    Ok(())
}

/// Push a boat's deadline out to at least `ttl` from now. An unreadable
/// deadline is pushed too: reaching it would lose the boat's disk.
///
/// Boat sets a deadline rather than extending it, so two processes that both
/// find it too close could end up with the shorter one. The pool lock makes
/// looking and setting one step; the caller must not hold it.
fn ensure_ttl(sh: &Shell, dir: &PoolDir, id: &str, ttl: SignedDuration) -> anyhow::Result<()> {
    let _lock = dir.lock()?;
    let deadline = boat::list_pool(sh, dir.id())?
        .into_iter()
        .find(|boat| boat.id == id)
        .and_then(|boat| boat.deadline?.parse::<Timestamp>().ok());
    if deadline.is_none_or(|at| at.duration_since(Timestamp::now()) < ttl) {
        boat::extend(sh, id, ttl.as_secs())?;
    }
    Ok(())
}

/// [`ensure_ttl`] for a boat about to run a command.
pub fn ensure_command_ttl(sh: &Shell, dir: &PoolDir, id: &str) -> anyhow::Result<()> {
    ensure_ttl(sh, dir, id, MIN_TTL)
}

// ── Pools ────────────────────────────────────────────────────────────────

pub fn open(
    root: &Path,
    checkout: &Path,
    budget: usize,
    machine_type: &str,
    label: String,
) -> anyhow::Result<String> {
    let id = random_hex(6)?;
    PoolDir::new(root, &id)?.create(&Pool {
        epoch: super::epoch::EPOCH,
        id: id.clone(),
        account: boat::current_account()?,
        checkout: checkout.to_owned(),
        label,
        budget,
        machine_type: machine_type.to_owned(),
        created: Timestamp::now(),
        boats: Vec::new(),
        leases: Vec::new(),
    })?;
    Ok(id)
}

/// Change the budget, deleting free boats that no longer fit. Leased and
/// busy ones are left alone, so the pool can stay above the budget for now.
pub fn set_budget(sh: &Shell, dir: &PoolDir, budget: usize) -> anyhow::Result<()> {
    let lock = dir.lock()?;
    let mut pool = dir.load()?;
    pool.budget = budget;
    dir.save(&lock, &pool)?;
    reconcile(sh, dir, &lock, &mut pool)?;
    sweep(dir, &lock, &mut pool)?;
    let excess = pool.boats.len().saturating_sub(budget);
    let checkout = pool.checkout.clone();
    // From the back: the boats the pool's own checkout would want least.
    let free = candidates(&pool, &checkout, false, Timestamp::now());
    let mut held = Vec::new();
    let mut doomed = HashSet::new();
    for boat in free.into_iter().rev() {
        if doomed.len() == excess {
            break;
        }
        if let Some(lock) = dir.try_boat_lock(&boat.name)? {
            held.push(lock);
            doomed.insert(boat.id);
        }
    }
    let stuck = delete_boats(dir, &lock, &mut pool, &doomed)?;
    if !stuck.is_empty() {
        bail!("boat did not confirm deleting {}", stuck.join(", "));
    }
    if pool.boats.len() > budget {
        warn!(
            "the pool still has {} boats, because the others are leased or in use; run this again \
             once they are free",
            pool.boats.len()
        );
    }
    Ok(())
}

/// Delete every boat of the pool, then its record.
///
/// Works on a pool of any epoch, through the frozen fields alone, because a
/// pool nobody can close would leave its boats billing. Leases of an epoch
/// this kd does not support cannot be read, so those need `force`.
///
/// The boats on record are deleted whatever else goes wrong. Finding boats
/// that were never recorded needs boat's listing, and a failure there keeps
/// the pool, so that closing it again can look once more.
pub fn close(sh: &Shell, dir: &PoolDir, force: bool) -> anyhow::Result<usize> {
    let lock = dir.lock()?;
    let frozen = dir.load_frozen()?;
    let mut blockers = Vec::new();
    match dir.load() {
        Ok(pool) => {
            let now = Timestamp::now();
            for lease in pool.leases.iter().filter(|lease| lease.live(now)) {
                blockers.push(format!(
                    "lease {} is held until {}",
                    lease.id, lease.expires
                ));
            }
        }
        Err(_) => blockers.push("its leases are in a format this kd cannot read".to_owned()),
    }
    let mut held: Vec<BoatLock> = Vec::new();
    for boat in &frozen.boats {
        match dir.try_boat_lock(&boat.name)? {
            Some(lock) => held.push(lock),
            None => blockers.push(format!("{} is running a command", boat.name)),
        }
    }
    if !blockers.is_empty() && !force {
        bail!(
            "not closing pool {} (--force closes it anyway):\n  {}",
            dir.id(),
            blockers.join("\n  ")
        );
    }
    let account = &Account::new(&frozen.account);
    // The label also finds boats kd never got to record. Under another
    // account the listing is that account's, and proves nothing.
    let listing = boat::list_pool(sh, dir.id()).and_then(|listed| {
        if !account.is_current() {
            bail!(
                "boat is signed in to another account than the one this pool belongs to. If that \
                 account is gone, delete {} by hand to forget the pool",
                dir.path().display()
            );
        }
        Ok(listed)
    });
    let mut boats = frozen.boats;
    for listed in listing.iter().flatten() {
        let known = boats.iter().any(|boat| boat.id == listed.id);
        if !known && boat::standing(&listed.state) != Standing::Gone {
            boats.push(FrozenBoat {
                name: listed.name.clone().unwrap_or_else(|| listed.id.clone()),
                id: listed.id.clone(),
            });
        }
    }
    let stuck: Vec<String> = std::thread::scope(|scope| {
        let deletions: Vec<_> = boats
            .iter()
            .map(|boat| (boat, scope.spawn(|| boat::delete(&boat.id, account))))
            .collect();
        deletions
            .into_iter()
            .filter_map(|(boat, done)| {
                (!done.join().unwrap_or(false)).then(|| format!("{} ({})", boat.name, boat.id))
            })
            .collect()
    });
    if !stuck.is_empty() {
        // The record stays, so that closing again retries these.
        let hint = match listing {
            Ok(_) => String::new(),
            Err(e) => format!("\n{e:#}"),
        };
        bail!(
            "STILL PRESENT, and billing until deleted: {}. Close the pool again to retry{hint}",
            stuck.join(", ")
        );
    }
    listing.with_context(|| {
        format!(
            "deleted the {} boats on record, but could not look for others; close the pool again",
            boats.len()
        )
    })?;
    dir.remove(lock)?;
    Ok(boats.len())
}

// ── Leases ───────────────────────────────────────────────────────────────

pub struct LeaseRequest<'a> {
    pub checkout: &'a Path,
    pub minutes: i64,
    pub count: usize,
    /// Settle for this many when `count` cannot be had.
    pub at_least: usize,
    pub label: String,
    pub disposable: bool,
}

/// Create up to `count` boats, as far as the budget and the free starts go,
/// and return those that came up, locked. One that did not is deleted again.
/// Holds the pool lock throughout, so two leases cannot both spend the last
/// of the budget.
fn create_boats(
    sh: &Shell,
    dir: &PoolDir,
    lock: &PoolLock,
    pool: &mut Pool,
    count: usize,
) -> anyhow::Result<Vec<(Boat, BoatLock)>> {
    let room = pool.budget.saturating_sub(pool.boats.len());
    if room < count {
        warn!(
            "wanted {count} more boats, but the budget of {} leaves room for {room}",
            pool.budget
        );
    }
    let count = count.min(room);
    if count == 0 {
        return Ok(Vec::new());
    }
    if !Account::new(&pool.account).is_current() {
        bail!("boat is signed in to another account than the one this pool belongs to");
    }
    // Every creation holds a share of this until boat has reported its id, so
    // the next kd to ask for the limits sees these starts counted.
    let starts = Arc::new(dir.lock_starts()?);
    let limits = boat::Limits::fetch(sh)?;
    let free = limits.free_starts();
    if free < count {
        warn!(
            "boat has only {free} free starts now, and kd does not make paid ones; more at {}",
            limits.frees_at()
        );
    }
    let count = count.min(free);
    if count > 0 {
        info!("creating {count} boats, which can take a few minutes");
    }
    let mut slots: Vec<(String, BoatLock)> = Vec::new();
    for n in 1.. {
        if slots.len() == count {
            break;
        }
        let name = format!("{}{}-{n}", boat::NAME_PREFIX, pool.id);
        // A boat can be gone while the command that ran on it is still being
        // wound up here. Its name is then not free yet.
        if pool.boats.iter().all(|boat| boat.name != name)
            && let Some(boat_lock) = dir.try_boat_lock(&name)?
        {
            slots.push((name, boat_lock));
        }
    }
    let (id, machine_type) = (pool.id.clone(), pool.machine_type.clone());
    let pool = Mutex::new(pool);
    let created: Vec<_> = std::thread::scope(|scope| {
        let creations: Vec<_> = slots
            .iter()
            .map(|(name, _)| {
                let (pool, id, machine_type) = (&pool, &id, &machine_type);
                let turn = Arc::clone(&starts);
                scope.spawn(move || {
                    // Dirty until it is ready: from here on it bills, so it
                    // must be on record, but nothing may use it yet.
                    let record = move |boat_id: &str| {
                        let mut pool = pool.lock().expect("no creation panics");
                        pool.boats.push(Boat {
                            name: name.clone(),
                            id: boat_id.to_owned(),
                            dirty: true,
                            disposable: false,
                            tree: None,
                            packages: None,
                            setup: None,
                        });
                        drop(turn);
                        dir.save(lock, &pool)
                    };
                    boat::create(name, machine_type, id, MIN_TTL.as_secs(), record)
                })
            })
            .collect();
        drop(starts);
        creations.into_iter().map(|c| c.join()).collect()
    });
    let pool = pool.into_inner().expect("no creation panics");
    let mut ready = Vec::new();
    let mut failed = HashSet::new();
    for ((name, boat_lock), result) in slots.into_iter().zip(created) {
        let boat = pool.boats.iter_mut().find(|boat| boat.name == name);
        match (result, boat) {
            (Ok(Ok(())), Some(boat)) => {
                boat.dirty = false;
                info!("created {name} ({})", boat.id);
                ready.push((boat.clone(), boat_lock));
            }
            (result, boat) => {
                match result {
                    Ok(Err(e)) => warn!("{e:#}"),
                    _ => warn!("creating {name} failed unexpectedly"),
                }
                failed.extend(boat.map(|boat| boat.id.clone()));
            }
        }
    }
    let stuck = delete_boats(dir, lock, pool, &failed)?;
    if !stuck.is_empty() {
        warn!("boat did not confirm deleting {}", stuck.join(", "));
    }
    Ok(ready)
}

/// Hold boats for a stated time, creating them when the pool has too few.
///
/// The lease is written only once its boats are ready and will outlive it,
/// and before their locks are let go. So a failed lease leaves nothing held,
/// and a successful one never has a moment where its boats look free.
pub fn lease(sh: &Shell, dir: &PoolDir, request: LeaseRequest) -> anyhow::Result<(Lease, Pool)> {
    let mut held: Vec<(Boat, BoatLock)> = Vec::new();
    {
        let lock = dir.lock()?;
        let mut pool = dir.load()?;
        let live = reconcile(sh, dir, &lock, &mut pool)?;
        sweep(dir, &lock, &mut pool)?;
        for boat in candidates(
            &pool,
            request.checkout,
            request.disposable,
            Timestamp::now(),
        ) {
            if held.len() == request.count {
                break;
            }
            if live.contains(&boat.id)
                && let Some(boat_lock) = dir.try_boat_lock(&boat.name)?
            {
                held.push((boat, boat_lock));
            }
        }
        let missing = request.count - held.len();
        if missing > 0 {
            held.extend(create_boats(sh, dir, &lock, &mut pool, missing)?);
        }
        if held.len() < request.at_least {
            bail!(
                "only {} of the {} boats needed are available (see the warnings above); nothing \
                 is leased",
                held.len(),
                request.at_least
            );
        }
    }
    let now = Timestamp::now();
    let expires = now + SignedDuration::from_mins(request.minutes);
    // The slow part, outside the pool lock but with every boat's lock held.
    let unfit = Mutex::new(HashSet::new());
    let prepared = std::thread::scope(|scope| {
        let unfit = &unfit;
        let preparations: Vec<_> = held
            .iter()
            .map(|(boat, _)| {
                scope.spawn(move || {
                    let sh = Shell::new()?;
                    ensure_ttl(&sh, dir, &boat.id, ttl_for(expires, now))?;
                    if !work::prepare(boat)? {
                        let mut unfit = unfit.lock().expect("nothing panics holding it");
                        unfit.insert(boat.id.clone());
                        bail!("{} could not be prepared", boat.name);
                    }
                    Ok(())
                })
            })
            .collect();
        // Wait for all of them before failing: returning drops the locks.
        let results: Vec<_> = preparations.into_iter().map(|p| p.join()).collect();
        for result in results {
            result.map_err(|_| anyhow::anyhow!("preparing a boat failed unexpectedly"))??;
        }
        anyhow::Ok(())
    });
    if let Err(e) = prepared {
        // A boat that cannot be prepared would be the next lease's first
        // choice again.
        let unfit = unfit.into_inner().expect("nothing panics holding it");
        if !unfit.is_empty() {
            let lock = dir.lock()?;
            let stuck = delete_boats(dir, &lock, &mut dir.load()?, &unfit)?;
            warn!(
                "deleted {} boats that could not be prepared",
                unfit.len() - stuck.len()
            );
        }
        return Err(e);
    }

    let lease = Lease {
        id: format!("{}-{}", dir.id(), random_hex(4)?),
        checkout: request.checkout.to_owned(),
        label: request.label,
        boats: held.iter().map(|(boat, _)| boat.id.clone()).collect(),
        expires,
        disposable: request.disposable,
    };
    let lock = dir.lock()?;
    let mut pool = dir.load()?;
    // Expired leases hold nothing.
    pool.leases.retain(|old| old.live(now));
    pool.leases.push(lease.clone());
    if request.disposable {
        for boat in &mut pool.boats {
            boat.disposable |= lease.boats.contains(&boat.id);
        }
    }
    dir.save(&lock, &pool)?;
    Ok((lease, pool))
}

/// Find a lease by id in an open pool.
fn find_lease<'a>(pool: &'a Pool, id: &str) -> anyhow::Result<&'a Lease> {
    pool.leases
        .iter()
        .find(|lease| lease.id == id)
        .with_context(|| format!("no lease {id}: it was released, or expired some time ago"))
}

/// The boats of a lease that is about to be renewed. Refuses an expired
/// lease (its boats may be someone else's by now) and one with no usable
/// boat left, for which a renewal would promise nothing.
fn renewable(pool: &Pool, id: &str, now: Timestamp) -> anyhow::Result<Vec<Boat>> {
    let lease = find_lease(pool, id)?;
    if !lease.live(now) {
        bail!("lease {id} has expired: take a new one, which prefers boats with your tree");
    }
    let usable: Vec<Boat> = pool
        .boats
        .iter()
        .filter(|boat| lease.boats.contains(&boat.id) && !boat.dirty)
        .cloned()
        .collect();
    if usable.is_empty() {
        bail!("lease {id} has no usable boat left: take a new one");
    }
    Ok(usable)
}

/// Move an unexpired lease's expiry to `minutes` from now.
///
/// The boats' deadlines are pushed first, outside the pool lock, and the
/// lease is then checked again in full. Meanwhile it may have been released
/// or lost its last boat, and neither may turn into a renewed lease.
pub fn renew(sh: &Shell, root: &Path, id: &str, minutes: i64) -> anyhow::Result<Lease> {
    let dir = PoolDir::new(root, pool_of_lease(id)?)?;
    let now = Timestamp::now();
    let expires = now + SignedDuration::from_mins(minutes);
    let boats = {
        let _lock = dir.lock()?;
        renewable(&dir.load()?, id, now)?
    };
    for boat in &boats {
        ensure_ttl(sh, &dir, &boat.id, ttl_for(expires, now))?;
    }
    let lock = dir.lock()?;
    let mut pool = dir.load()?;
    renewable(&pool, id, Timestamp::now())?;
    let lease = pool
        .leases
        .iter_mut()
        .find(|lease| lease.id == id)
        .context("the lease was just found")?;
    lease.expires = expires;
    let lease = lease.clone();
    dir.save(&lock, &pool)?;
    Ok(lease)
}

/// The boats a release deletes: none for an ordinary lease unless asked, and
/// none for an expired ordinary one even then, since another lease may have
/// its boats by now. A disposable lease's boats always go.
fn release_deletes(pool: &Pool, lease: &Lease, delete: bool, now: Timestamp) -> HashSet<String> {
    if !lease.disposable && !(delete && lease.live(now)) {
        return HashSet::new();
    }
    let present = pool.boats.iter().map(|boat| &boat.id);
    present
        .filter(|id| lease.boats.contains(id))
        .cloned()
        .collect()
}

/// End a lease. Its boats keep their trees for the next one, unless they are
/// to be deleted ([`release_deletes`]).
pub fn release(root: &Path, id: &str, delete: bool) -> anyhow::Result<()> {
    let dir = PoolDir::new(root, pool_of_lease(id)?)?;
    let lock = dir.lock()?;
    let mut pool = dir.load()?;
    let lease = find_lease(&pool, id)?.clone();
    let now = Timestamp::now();
    let doomed = release_deletes(&pool, &lease, delete, now);
    let mut held = Vec::new();
    for boat in pool.boats.iter().filter(|boat| doomed.contains(&boat.id)) {
        match dir.try_boat_lock(&boat.name)? {
            Some(lock) => held.push(lock),
            None => bail!("{} is still running a command; nothing released", boat.name),
        }
    }
    pool.leases.retain(|other| other.id != id);
    let stuck = delete_boats(&dir, &lock, &mut pool, &doomed)?;
    if delete && doomed.is_empty() {
        warn!("nothing deleted: the lease had expired, or its boats were already gone");
    }
    if !stuck.is_empty() {
        bail!(
            "released, but boat did not confirm deleting {}; `close` will try again",
            stuck.join(", ")
        );
    }
    Ok(())
}

/// Pick the boat a command runs on and take its lock.
///
/// The lease check and the lock are one step under the pool lock, so a
/// release or a close cannot slip in between.
pub fn use_boat(
    root: &Path,
    lease_id: &str,
    wanted: Option<&str>,
    checkout: &Path,
) -> anyhow::Result<(PoolDir, Boat, BoatLock)> {
    let dir = PoolDir::new(root, pool_of_lease(lease_id)?)?;
    let _lock = dir.lock()?;
    let pool = dir.load()?;
    let boat = target(&pool, lease_id, wanted, checkout, Timestamp::now())?;
    let boat_lock = dir.try_boat_lock(&boat.name)?.with_context(|| {
        format!(
            "{} is busy with another command: wait for it, or use another boat",
            boat.name
        )
    })?;
    Ok((dir, boat, boat_lock))
}

/// The boat a command names, or the lease's only one.
fn target(
    pool: &Pool,
    lease_id: &str,
    wanted: Option<&str>,
    checkout: &Path,
    now: Timestamp,
) -> anyhow::Result<Boat> {
    let lease = find_lease(pool, lease_id)?;
    if lease.checkout != checkout {
        bail!(
            "lease {lease_id} is for {}, not {}: take one from this checkout",
            lease.checkout.display(),
            checkout.display()
        );
    }
    let usable = renewable(pool, lease_id, now)?;
    let names = || {
        let names: Vec<&str> = usable.iter().map(|boat| boat.name.as_str()).collect();
        names.join(", ")
    };
    match (wanted, usable.as_slice()) {
        (Some(name), _) => usable
            .iter()
            .find(|boat| boat.name == name)
            .cloned()
            .with_context(|| format!("the lease has no usable boat {name}, only {}", names())),
        (None, [only]) => Ok(only.clone()),
        (None, _) => bail!(
            "the lease holds several boats: name one with --boat ({})",
            names()
        ),
    }
}

/// Change one boat, in the record and in the caller's copy.
pub fn update_boat(
    dir: &PoolDir,
    boat: &mut Boat,
    change: impl FnOnce(&mut Boat),
) -> anyhow::Result<()> {
    let lock = dir.lock()?;
    let mut pool = dir.load()?;
    let recorded = pool
        .boats
        .iter_mut()
        .find(|recorded| recorded.id == boat.id)
        .with_context(|| format!("{} is no longer in the pool", boat.name))?;
    change(recorded);
    boat.clone_from(recorded);
    dir.save(&lock, &pool)
}

/// The pool as it is now, and which boats are busy.
pub fn inspect(sh: &Shell, dir: &PoolDir) -> anyhow::Result<(Pool, HashSet<String>)> {
    let lock = dir.lock()?;
    let mut pool = dir.load()?;
    reconcile(sh, dir, &lock, &mut pool)?;
    let mut busy = HashSet::new();
    // Probing takes each lock for a moment. Everyone else takes boat locks
    // under the pool lock, held here, so nobody can trip over it.
    for boat in &pool.boats {
        if dir.try_boat_lock(&boat.name)?.is_none() {
            busy.insert(boat.name.clone());
        }
    }
    Ok((pool, busy))
}

/// Pool boats on the account that no pool on this machine lists. They may
/// belong to another machine, so kd only reports them.
pub fn strays(sh: &Shell, root: &Path) -> anyhow::Result<Vec<boat::Listed>> {
    let mut known = HashSet::new();
    for dir in state::PoolDir::all(root)? {
        // Read failures are reported by the listing itself.
        if let Ok(pool) = dir.load_frozen() {
            known.extend(pool.boats.into_iter().map(|boat| boat.id));
        }
    }
    let ours = |boat: &boat::Listed| {
        let name = boat.name.as_deref().unwrap_or_default();
        name.starts_with(boat::NAME_PREFIX)
            && !known.contains(&boat.id)
            && boat::standing(&boat.state) != Standing::Gone
    };
    Ok(boat::list_all(sh)?.into_iter().filter(ours).collect())
}

#[cfg(test)]
mod tests {
    use super::super::state::tests::{boat, lease, pool};
    use super::*;

    fn at(second: i64) -> Timestamp {
        Timestamp::from_second(second).unwrap()
    }

    fn names(boats: Vec<Boat>) -> Vec<String> {
        boats.into_iter().map(|boat| boat.name).collect()
    }

    /// A lease is all that keeps others off a boat between two commands, so
    /// it must hold exactly until it expires. Disposable boats stay off
    /// limits even after that, since their system may have been changed.
    #[test]
    fn leases_hold_until_expiry_and_disposable_boats_for_good() {
        let mut used = boat("c");
        used.disposable = true;
        let mut dirty = boat("d");
        dirty.dirty = true;
        let pool = pool(
            vec![boat("a"), boat("b"), used, dirty],
            vec![lease("live", &["a"], 101), lease("expired", &["b"], 100)],
        );
        let free = candidates(&pool, Path::new("/w/a"), false, at(100));
        assert_eq!(names(free), ["b"]);
    }

    /// Sweeping deletes boats, so it must take exactly those that are of no
    /// use to anyone, and never one with a live lease.
    #[test]
    fn only_boats_without_a_use_are_swept() {
        let disposable = |name: &str| Boat {
            disposable: true,
            ..boat(name)
        };
        let dirty = Boat {
            dirty: true,
            ..boat("dirty")
        };
        let pool = pool(
            vec![boat("free"), dirty, disposable("held"), disposable("over")],
            vec![lease("l", &["held"], 101), lease("old", &["over"], 100)],
        );
        let swept = useless(&pool, at(100)).into_iter().cloned().collect();
        assert_eq!(names(swept), ["dirty", "over"]);
    }

    /// Reusing a tree is what makes the second build quick, and taking
    /// another checkout's boat makes its next build slow.
    #[test]
    fn a_lease_prefers_its_own_tree_then_an_empty_boat() {
        let with_tree = |name: &str, tree: &str| Boat {
            tree: Some(tree.into()),
            ..boat(name)
        };
        let pool = pool(
            vec![
                with_tree("other", "/w/b"),
                boat("empty"),
                with_tree("own", "/w/a"),
            ],
            vec![],
        );
        let order = |disposable| names(candidates(&pool, Path::new("/w/a"), disposable, at(0)));
        assert_eq!(order(false), ["own", "empty", "other"]);
        assert_eq!(order(true), ["empty", "other", "own"]);
    }

    /// Release deletes boats, so it must only delete what the lease still
    /// owns. Once an ordinary lease expired, another may have its boats.
    #[test]
    fn release_deletes_only_what_the_lease_still_owns() {
        let pool = pool(vec![boat("a"), boat("b")], vec![]);
        let live = lease("l", &["a", "vanished"], 101);
        let expired = lease("l", &["a"], 100);
        let disposable = Lease {
            disposable: true,
            ..expired.clone()
        };
        let a = HashSet::from(["bx_a".to_owned()]);
        assert_eq!(
            release_deletes(&pool, &live, false, at(100)),
            HashSet::new()
        );
        assert_eq!(release_deletes(&pool, &live, true, at(100)), a);
        assert_eq!(
            release_deletes(&pool, &expired, true, at(100)),
            HashSet::new()
        );
        assert_eq!(release_deletes(&pool, &disposable, false, at(100)), a);
    }

    /// `renew` runs this check twice, the second time after pushing the
    /// deadlines. A lease that lost its last boat in between must not be
    /// reported as renewed (a bug in the harness this was ported from).
    #[test]
    fn a_lease_without_a_usable_boat_cannot_be_renewed() {
        let mut pool = pool(
            vec![boat("a"), boat("b")],
            vec![lease("l", &["a", "b"], 101), lease("old", &["a"], 100)],
        );
        assert_eq!(names(renewable(&pool, "l", at(100)).unwrap()), ["a", "b"]);
        assert!(renewable(&pool, "old", at(100)).is_err());
        pool.boats[0].dirty = true;
        assert_eq!(names(renewable(&pool, "l", at(100)).unwrap()), ["b"]);
        pool.boats.remove(1);
        let error = renewable(&pool, "l", at(100)).unwrap_err().to_string();
        assert!(error.contains("no usable boat"), "{error}");
    }

    /// A command must never land on a boat by guesswork, or on one that now
    /// belongs to someone else.
    #[test]
    fn a_command_needs_a_live_lease_of_its_own_checkout_and_one_boat() {
        let pool = pool(
            vec![boat("a"), boat("b")],
            vec![
                lease("one", &["a"], 101),
                lease("two", &["a", "b"], 101),
                lease("old", &["a"], 100),
            ],
        );
        let own = Path::new("/w/a");
        let pick = |lease, wanted, checkout| {
            target(&pool, lease, wanted, checkout, at(100))
                .map(|boat| boat.name)
                .map_err(|e| e.to_string())
        };
        assert_eq!(pick("one", None, own).unwrap(), "a");
        assert_eq!(pick("two", Some("b"), own).unwrap(), "b");
        assert!(pick("two", None, own).unwrap_err().contains("--boat"));
        assert!(pick("one", Some("b"), own).unwrap_err().contains("only a"));
        assert!(pick("old", None, own).unwrap_err().contains("expired"));
        assert!(pick("gone", None, own).unwrap_err().contains("no lease"));
        let other = pick("one", None, Path::new("/w/b")).unwrap_err();
        assert!(other.contains("is for /w/a"), "{other}");
    }

    #[test]
    fn a_boat_outlives_its_lease() {
        let ttl = |minutes: i64| ttl_for(at(minutes * 60), at(0)).as_mins();
        assert_eq!(ttl(10), 180);
        assert_eq!(ttl(MAX_LEASE_MINUTES), 270);
    }
}
