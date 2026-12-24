//! `kd boatpool`: run builds, tests and other expensive work on a few
//! boat.dev VMs instead of the local machine.
//!
//! The user is a coding agent. The human says "use up to N boats"; the agent
//! runs `kd boatpool instructions` and follows the guide it prints, which is
//! built into the binary so that it always matches the commands.
//!
//! This is not `kd boatworker`, which makes standalone boats that join the
//! tailnet. Pool boats run no agents, get no credentials, and are shared out
//! through leases.
//!
//! Here's the TLDR of the modules:
//!
//! - `state.rs`: the saved record of each pool, and the locks.
//! - `pool.rs`: the budget, creating and deleting boats, leases.
//! - `work.rs` and `remote.sh`: sync, setup, commands and copies, on this
//!   side and on the boat.
//! - `boat.rs`: calls to the `boat` CLI.
//! - `epoch.rs`: how scripts and saved pools notice that kd has changed.
//! - `interface.rs`: the test that guards the epoch.

mod boat;
mod epoch;
#[cfg(test)]
mod interface;
mod pool;
mod state;
mod work;

use crate::cmd::boatworker::MachineType;
use anyhow::Context;
use clap::{Args, Subcommand};
use serde_json::json;
use state::{Lease, Pool, PoolDir};
use std::path::{Path, PathBuf};
use xshell::Shell;

/// `println!`, except that a reader who is gone (`kd ... | head`) is no error.
/// By the time kd has something to say, it has done its work.
macro_rules! say {
    ($($text:tt)*) => {
        work::forward(false, &format!("{}\n", format_args!($($text)*)))
    };
}

/// [`say`] on stderr.
macro_rules! say_err {
    ($($text:tt)*) => {
        work::forward(true, &format!("{}\n", format_args!($($text)*)))
    };
}

/// A positive count.
fn count(value: &str) -> Result<usize, String> {
    match value.parse() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err("expected a whole number of at least 1".into()),
    }
}

#[derive(Args)]
pub struct Boatpool {
    /// Fail unless this kd supports the given epoch (for scripts)
    #[arg(long, global = true, value_name = "N")]
    epoch: Option<u32>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Args)]
struct OnBoat {
    /// The lease that holds the boat
    #[arg(long)]
    lease: String,

    /// Which boat; required when the lease holds more than one
    #[arg(long)]
    boat: Option<String>,
}

#[derive(Args)]
struct Minutes {
    /// How long the work will need, from 1 to 240 minutes
    #[arg(long, value_parser = clap::value_parser!(i64).range(1..=pool::MAX_LEASE_MINUTES))]
    minutes: i64,
}

#[derive(Subcommand)]
enum Commands {
    /// Print the guide for agents
    Instructions,
    /// Print the current and the oldest supported epoch
    Epoch,
    /// Open a pool and print its id, without starting any boats
    Open {
        /// The most boats the pool may have at once
        #[arg(long, value_parser = count)]
        budget: usize,
        /// Machine size of every boat in the pool
        #[arg(long = "type", value_enum, default_value_t = MachineType::Large)]
        machine_type: MachineType,
        /// A note to recognize the pool by
        #[arg(long, default_value = "")]
        label: String,
    },
    /// List this machine's pools, and pool boats that belong to none of them
    List {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Show a pool's boats and leases
    Status {
        #[arg(long)]
        pool: String,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Change a pool's budget, deleting free boats that no longer fit
    Budget {
        #[arg(long)]
        pool: String,
        #[arg(value_parser = count)]
        budget: usize,
    },
    /// Hold boats for a stated time, creating them if needed
    Lease {
        #[arg(long)]
        pool: String,
        #[command(flatten)]
        minutes: Minutes,
        /// How many boats to hold
        #[arg(long, default_value_t = 1, value_parser = count)]
        count: usize,
        /// Settle for this many if --count cannot be had [default: --count]
        #[arg(long, value_parser = count)]
        at_least: Option<usize>,
        /// A note to recognize the lease by
        #[arg(long, default_value = "")]
        label: String,
        /// Delete the boats afterwards, for work that changes the system
        #[arg(long)]
        disposable: bool,
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Move an unexpired lease's expiry to --minutes from now
    Renew {
        #[arg(long)]
        lease: String,
        #[command(flatten)]
        minutes: Minutes,
    },
    /// End a lease, keeping its boats in the pool
    Release {
        #[arg(long)]
        lease: String,
        /// Delete its boats too
        #[arg(long)]
        delete: bool,
    },
    /// Sync the checkout to a leased boat and run a command there
    ///
    /// Exits with the command's status, 125 if kd failed, or 128 plus the
    /// signal if kd was told to stop.
    Exec {
        #[command(flatten)]
        on: OnBoat,
        /// New or empty directory for console.log and summary.txt
        #[arg(long)]
        out: Option<PathBuf>,
        /// Do not sync; start in the boat's home directory
        #[arg(long, conflicts_with_all = ["fresh", "untracked"])]
        no_sync: bool,
        /// Start from an empty tree, without earlier build output
        #[arg(long)]
        fresh: bool,
        /// Also ship untracked files that git does not ignore
        #[arg(long)]
        untracked: bool,
        /// Environment variable for the command (repeatable)
        #[arg(long, value_name = "NAME=VALUE")]
        env: Vec<String>,
        /// Project setup file to use instead of .kd/boatpool.toml
        #[arg(long, value_name = "FILE", conflicts_with = "no_sync")]
        config: Option<PathBuf>,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Copy a file, or a directory's contents, to a leased boat
    Push {
        #[command(flatten)]
        on: OnBoat,
        local: PathBuf,
        /// Absolute, or relative to the checkout on the boat
        remote: String,
    },
    /// Copy a file or directory from a leased boat
    Pull {
        #[command(flatten)]
        on: OnBoat,
        /// Absolute, or relative to the checkout on the boat
        remote: String,
        /// Must not exist yet
        local: PathBuf,
    },
    /// Delete a pool and all of its boats
    Close {
        #[arg(long)]
        pool: String,
        /// Close even while a lease is held or a command is running
        #[arg(long)]
        force: bool,
    },
}

/// A boat as `--json` shows it.
fn boat_json(boat: &state::Boat) -> serde_json::Value {
    json!({
        "name": boat.name,
        "id": boat.id,
        "tree": boat.tree,
        "usable": !boat.dirty,
        "disposable": boat.disposable,
    })
}

/// A lease as `--json` shows it.
fn lease_json(lease: &Lease, pool: &Pool) -> serde_json::Value {
    let held = |boat: &&state::Boat| lease.boats.contains(&boat.id);
    json!({
        "lease": lease.id,
        "label": lease.label,
        "checkout": lease.checkout,
        "expires": lease.expires,
        "live": lease.live(jiff::Timestamp::now()),
        "disposable": lease.disposable,
        "boats": pool.boats.iter().filter(held).map(boat_json).collect::<Vec<_>>(),
    })
}

/// A lease as the text output shows it.
fn lease_line(lease: &Lease) -> String {
    let live = lease.live(jiff::Timestamp::now());
    let label = if lease.label.is_empty() {
        String::new()
    } else {
        format!(" ({})", lease.label)
    };
    format!(
        "  lease {} {} {} for {}: {} boats{label}",
        lease.id,
        if live { "until" } else { "EXPIRED at" },
        lease.expires,
        lease.checkout.display(),
        lease.boats.len(),
    )
}

fn list(sh: &Shell, root: &Path, json: bool) -> anyhow::Result<()> {
    let mut pools = Vec::new();
    for dir in PoolDir::all(root)? {
        // A pool this kd cannot fully read is still listed, with what every
        // epoch can read, so that it can be found and closed.
        let frozen = match dir.load_frozen() {
            Ok(frozen) => frozen,
            Err(e) => {
                tracing::warn!("{e:#}");
                continue;
            }
        };
        let full = dir.load().ok();
        let checkout = full.as_ref().map(|pool| pool.checkout.clone());
        let label = full.as_ref().map(|pool| pool.label.clone());
        if json {
            pools.push(json!({
                "pool": frozen.id,
                "epoch": frozen.epoch,
                "supported": full.is_some(),
                "checkout": checkout,
                "label": label,
                "budget": full.as_ref().map(|pool| pool.budget),
                "boats": frozen.boats.len(),
                "leases": full.as_ref().map(|pool| {
                    pool.leases.iter().map(|l| lease_json(l, pool)).collect::<Vec<_>>()
                }),
            }));
        } else if let Some(pool) = &full {
            say!(
                "{}\t{} of {} boats\t{}\t{}",
                pool.id,
                pool.boats.len(),
                pool.budget,
                pool.checkout.display(),
                pool.label
            );
            for lease in &pool.leases {
                say!("{}", lease_line(lease));
            }
        } else {
            say!(
                "{}\t{} boats\tfrom another version of kd (epoch {}); it can only be closed",
                frozen.id,
                frozen.boats.len(),
                frozen.epoch
            );
        }
    }
    // An agent that lost its ids needs the part above even while boat is out
    // of reach.
    let strays = pool::strays(sh, root).unwrap_or_else(|e| {
        tracing::warn!("cannot look for boats outside these pools: {e:#}");
        Vec::new()
    });
    if json {
        let strays: Vec<_> = strays
            .iter()
            .map(|boat| json!({"name": boat.name, "id": boat.id, "state": boat.state}))
            .collect();
        say!("{}", json!({"pools": pools, "strays": strays}));
    } else if !strays.is_empty() {
        say_err!("Pool boats on this account that no pool here lists (another machine's?):");
        for boat in strays {
            let name = boat.name.unwrap_or_default();
            say_err!("  {name} {} {}", boat.id, boat.state);
        }
    }
    Ok(())
}

fn status(sh: &Shell, dir: &PoolDir, json: bool) -> anyhow::Result<()> {
    let (pool, busy) = pool::inspect(sh, dir)?;
    let deadlines = boat::list_pool(sh, &pool.id)?;
    let deadline = |id: &str| {
        let listed = deadlines.iter().find(|listed| listed.id == id);
        listed.and_then(|listed| listed.deadline.clone())
    };
    if json {
        let boats: Vec<_> = pool
            .boats
            .iter()
            .map(|boat| {
                let mut value = boat_json(boat);
                value["busy"] = busy.contains(&boat.name).into();
                value["deadline"] = deadline(&boat.id).into();
                value
            })
            .collect();
        let leases: Vec<_> = pool.leases.iter().map(|l| lease_json(l, &pool)).collect();
        say!(
            "{}",
            json!({
                "pool": pool.id,
                "checkout": pool.checkout,
                "label": pool.label,
                "budget": pool.budget,
                "type": pool.machine_type,
                "boats": boats,
                "leases": leases,
            })
        );
        return Ok(());
    }
    say!(
        "pool {}: {} of {} boats ({}), for {}",
        pool.id,
        pool.boats.len(),
        pool.budget,
        pool.machine_type,
        pool.checkout.display()
    );
    for boat in &pool.boats {
        let mut notes = Vec::new();
        if let Some(tree) = &boat.tree {
            notes.push(format!("tree of {}", tree.display()));
        }
        if busy.contains(&boat.name) {
            notes.push("running a command".to_owned());
        }
        if boat.disposable {
            notes.push("disposable".to_owned());
        }
        if boat.dirty {
            notes.push("not usable; the next `lease` or `close` deletes it".to_owned());
        }
        say!(
            "  {} {} deadline {} {}",
            boat.name,
            boat.id,
            deadline(&boat.id).as_deref().unwrap_or("unknown"),
            notes.join(", ")
        );
    }
    for lease in &pool.leases {
        say!("{}", lease_line(lease));
    }
    Ok(())
}

impl Boatpool {
    /// Run the command. Every failure of kd itself exits with
    /// [`work::KD_FAILED`], so that a caller of `exec` can tell it from the
    /// command's own status.
    pub fn run(self) -> anyhow::Result<()> {
        match self.dispatch() {
            Ok(0) => Ok(()),
            Ok(status) => std::process::exit(status),
            Err(e) => {
                work::forward(true, &format!("Error: {e:?}\n"));
                let status = boat::interrupted().map_or(work::KD_FAILED, |signal| 128 + signal);
                std::process::exit(status)
            }
        }
    }

    fn dispatch(self) -> anyhow::Result<i32> {
        if let Some(wanted) = self.epoch {
            epoch::check_caller(wanted)?;
        }
        match self.command {
            Commands::Instructions => {
                work::forward(false, include_str!("../../../docs/boatpool.md"));
                return Ok(0);
            }
            Commands::Epoch => {
                say!("{} {}", epoch::EPOCH, epoch::OLDEST_SUPPORTED);
                return Ok(0);
            }
            _ => {}
        }
        let root = state::state_root(
            std::env::var_os("XDG_STATE_HOME").map(PathBuf::from),
            std::env::home_dir(),
        )?;
        let cwd = std::env::current_dir().context("cannot read the current directory")?;
        let sh = Shell::new()?;
        boat::watch_signals()?;
        let open = |id: &str| PoolDir::new(&root, id);
        match self.command {
            Commands::Instructions | Commands::Epoch => unreachable!("handled above"),
            Commands::Open {
                budget,
                machine_type,
                label,
            } => {
                let checkout = work::Checkout::find(&cwd)?;
                let machine_type = machine_type.as_boat_type();
                say!(
                    "{}",
                    pool::open(&root, &checkout.root, budget, machine_type, label)?
                );
            }
            Commands::List { json } => list(&sh, &root, json)?,
            Commands::Status { pool, json } => status(&sh, &open(&pool)?, json)?,
            Commands::Budget { pool, budget } => pool::set_budget(&sh, &open(&pool)?, budget)?,
            Commands::Lease {
                pool,
                minutes,
                count,
                at_least,
                label,
                disposable,
                json,
            } => {
                let checkout = work::Checkout::find(&cwd)?;
                let request = pool::LeaseRequest {
                    checkout: &checkout.root,
                    minutes: minutes.minutes,
                    count,
                    at_least: at_least.unwrap_or(count).min(count),
                    label,
                    disposable,
                };
                let (lease, pool) = pool::lease(&sh, &open(&pool)?, request)?;
                if json {
                    say!("{}", lease_json(&lease, &pool));
                } else {
                    say!("lease {} until {}", lease.id, lease.expires);
                    for boat in pool.boats.iter().filter(|b| lease.boats.contains(&b.id)) {
                        let warm = boat.tree.as_ref() == Some(&checkout.root);
                        let note = if warm {
                            "has this checkout's tree"
                        } else {
                            "cold"
                        };
                        say!("boat {} ({note})", boat.name);
                    }
                }
            }
            Commands::Renew { lease, minutes } => {
                let lease = pool::renew(&sh, &root, &lease, minutes.minutes)?;
                say!("lease {} until {}", lease.id, lease.expires);
            }
            Commands::Release { lease, delete } => pool::release(&root, &lease, delete)?,
            Commands::Exec {
                on,
                out,
                no_sync,
                fresh,
                untracked,
                env,
                config,
                command,
            } => {
                let request = work::ExecRequest {
                    lease: &on.lease,
                    boat: on.boat.as_deref(),
                    out: out.as_deref(),
                    sync: !no_sync,
                    fresh,
                    untracked,
                    env: &env,
                    config: config.as_deref(),
                    command: &command,
                };
                return work::exec(&root, &cwd, request);
            }
            Commands::Push { on, local, remote } => {
                work::push(&root, &cwd, &on.lease, on.boat.as_deref(), &local, &remote)?;
            }
            Commands::Pull { on, remote, local } => {
                work::pull(&root, &cwd, &on.lease, on.boat.as_deref(), &remote, &local)?;
            }
            Commands::Close { pool, force } => {
                let deleted = pool::close(&sh, &open(&pool)?, force)?;
                say!("closed pool {pool}; deleted {deleted} boats");
            }
        }
        Ok(0)
    }
}
