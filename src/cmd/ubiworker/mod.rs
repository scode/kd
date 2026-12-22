//! Ubicloud worker VM lifecycle: disposable VMs that self-enroll into a
//! Tailscale tailnet on boot with Tailscale SSH enabled, so they're
//! reachable over `tailscale ssh` without any public-IP, firewall, or
//! host-key bookkeeping.
//!
//! # Ownership convention
//!
//! `ubi` (Ubicloud's CLI) is a shared, multi-tenant surface with no notion
//! of "VMs kd created for this purpose" — `ubi vm list` just enumerates every
//! VM in the account. We define ownership structurally instead of tracking
//! it anywhere: a VM is a "ubiworker" iff its name starts with
//! [`NAME_PREFIX`] *and* it lives in [`LOCATION`]. Both conditions matter —
//! name prefix alone would let an unrelated VM in a different location that
//! happens to share the naming convention get swept up by `list`/`destroy`.
//! This convention is why `list` and `destroy` (with no name given) can
//! safely operate without a side database of "VMs I created."
//!
//! # Credential handling
//!
//! `ubi` reads `UBI_TOKEN` itself from the environment; kd only checks it's
//! set so a missing token fails fast with a clear message instead of a
//! cryptic error surfacing from deep inside the `ubi` binary. The Tailscale
//! OAuth credentials (`TS_API_CLIENT_ID`/`TS_API_CLIENT_SECRET`) are read
//! once, in [`create::run`], and threaded through as plain parameters from
//! there down — nothing below that dispatch point touches the environment.
//! That's deliberate: it's what makes the tailscale HTTP calls unit-testable
//! without mutating process env vars, and it keeps the secret's flow through
//! the program easy to audit by reading signatures.

pub mod create;
pub mod destroy;
pub mod list;
pub mod ssh;

use crate::cmd::worker_bootstrap::EnvVar;
use anyhow::{Context, bail};
use clap::{Args, Subcommand, ValueEnum};
use tracing::debug;
use xshell::{Shell, cmd};

// ── Hardcoded infra parameters ──────────────────────────────────────────
// Not exposed as flags: apart from its size (see `VmSize`), a ubiworker has
// one fixed, disposable shape. If you need something else, build it by hand
// with `ubi` directly.

/// Ubicloud location every ubiworker is created in, and the location half
/// of the ownership test (see module docs).
pub(crate) const LOCATION: &str = "us-east-a2";
/// Boot image slug.
pub(crate) const BOOT_IMAGE: &str = "ubuntu-resolute";
/// Tailscale ACL tag applied to every minted auth key, and — because the
/// key is what a device authenticates with — to every worker that joins
/// using it.
pub(crate) const TAILSCALE_TAG: &str = "tag:ubicloud";
/// Prefix marking a VM as a kd-managed ubiworker (see module docs on the
/// ownership convention).
pub(crate) const NAME_PREFIX: &str = "ubiworker-";
// ── Unix login user ──────────────────────────────────────────────────────
// Neither a constant nor a flag: it follows the operator running kd.

/// The Unix login user provisioned on a worker, and the user `ssh` logs in
/// as: whoever is running kd, by local username.
///
/// There's deliberately no constant or flag here. Deriving the account from
/// the invoking user means the VM's login matches the operator's own name
/// without any configuration, and it's what lets `tailscale ssh`'s own
/// default (local username) and kd's explicit `user@host` agree. The
/// implied contract is that `ssh` is run by the same person, under the same
/// local username, as `create` was — kd stores nothing about which user a
/// worker was provisioned with, so a worker created as `alice` and later
/// `kd ubiworker ssh`'d from a box where you're `bob` will simply be
/// refused by the tailnet SSH policy / the VM. That's accepted for a
/// single-operator fleet.
///
/// Resolved via `id -un` rather than `$USER`/`$LOGNAME`: those env vars are
/// hints that `sudo`, containers, and cron routinely leave wrong or unset,
/// whereas `id -un` derives the name from the process's effective uid via
/// the system user database (NSS / directory services included). The
/// result is validated — exactly as reported, no whitespace normalization
/// (`Cmd::read` already strips the trailing newline) — against Ubicloud's
/// own username rule before it's interpolated anywhere (see
/// [`validate_unix_user`]), so a name Ubicloud would reject fails here,
/// before any key is minted or VM billed.
///
/// The `id` child gets kd's credentials stripped from its environment for
/// the same reason the `tailscale ssh` exec does: a wrapper or substituted
/// `id` earlier on `PATH` has no business receiving `UBI_TOKEN` or the
/// Tailscale OAuth pair.
pub(crate) fn local_unix_user(sh: &Shell) -> anyhow::Result<String> {
    let user = cmd!(sh, "id -un")
        .quiet()
        .env_remove("UBI_TOKEN")
        .env_remove("TS_API_CLIENT_ID")
        .env_remove("TS_API_CLIENT_SECRET")
        .read()
        .context("failed to determine the local username via `id -un`")?;
    validate_unix_user(&user)?;
    Ok(user)
}

/// Reject anything Ubicloud would not accept as a VM unix user, plus
/// `root`.
///
/// The charset mirrors Ubicloud's `ALLOWED_OS_USER_NAME_PATTERN`
/// (`lib/validation.rb`): `[a-z_][a-z0-9_-]{0,31}` — lowercase only, a
/// letter or underscore first, at most 32 characters. Mirroring it exactly
/// (rather than some looser "safe charset") is what makes the preflight
/// meaningful: `create` runs this before fetching keys, minting a one-use
/// Tailscale auth key, or starting a billable VM, and a rule looser than
/// Ubicloud's would let `Alice` or `john.doe` through only to fail at
/// `ubi vm create` after all of that. The same rule also guarantees the
/// value is safe to interpolate into `ubi`'s `--unix-user=` argv and the
/// `user@host` ssh destination (no whitespace, `@`, or leading `-`).
///
/// `root` is refused on top of the charset: `id -un` under `sudo` reports
/// `root`, and letting that through would turn an accidental `sudo kd
/// ubiworker create` into a worker whose only account — and whose printed
/// SSH policy grant — is direct remote root. The error says to rerun
/// without sudo rather than silently trusting `$SUDO_USER`, which is just
/// another env hint.
///
/// Pure, so it's unit-testable without the `id` round-trip.
fn validate_unix_user(user: &str) -> anyhow::Result<()> {
    const MAX_LEN: usize = 32;
    let mut chars = user.chars();
    let first_ok = matches!(chars.next(), Some(c) if c.is_ascii_lowercase() || c == '_');
    let rest_ok =
        chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    if !(first_ok && rest_ok && user.len() <= MAX_LEN) {
        bail!(
            "local username '{user}' is not a valid ubicloud unix username \
             (expected [a-z_][a-z0-9_-]{{0,31}}: lowercase, letter or underscore first, \
             at most {MAX_LEN} characters)"
        );
    }
    if user == "root" {
        bail!(
            "refusing to use 'root' as the worker unix user (are you running kd under sudo? \
             rerun it as your normal user)"
        );
    }
    Ok(())
}

/// Ubicloud VM sizes accepted by `create --size`, named as Ubicloud names
/// them.
///
/// These are the sizes Ubicloud's own CLI offers. They are spelled out
/// rather than passed through as a free string so a typo fails in kd's
/// argument parsing, before an auth key is minted. The cost is that a size
/// Ubicloud adds later needs a kd change.
///
/// kd does not look up whether the account's quota or the location's
/// capacity allow a size, and Ubicloud treats the two differently. Over
/// quota, `ubi vm create` fails. Short of capacity, it succeeds and the VM
/// waits for a host, possibly past the auth key's expiry (see SPEC.md).
///
/// The variant docs double as `--help` text. The disk is part of the size,
/// not a separate choice: see [`VmSize::storage_size_gib`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum VmSize {
    /// 1 shared vCPU, 2 GiB memory, 10 GiB disk
    #[value(name = "burstable-1")]
    Burstable1,
    /// 2 shared vCPU, 4 GiB memory, 20 GiB disk
    #[value(name = "burstable-2")]
    Burstable2,
    /// 2 vCPU, 8 GiB memory, 40 GiB disk
    #[value(name = "standard-2")]
    Standard2,
    /// 4 vCPU, 16 GiB memory, 80 GiB disk
    #[value(name = "standard-4")]
    Standard4,
    /// 8 vCPU, 32 GiB memory, 160 GiB disk
    #[value(name = "standard-8")]
    Standard8,
    /// 16 vCPU, 64 GiB memory, 320 GiB disk
    #[value(name = "standard-16")]
    Standard16,
    /// 30 vCPU, 120 GiB memory, 600 GiB disk
    #[value(name = "standard-30")]
    Standard30,
    /// 60 vCPU, 240 GiB memory, 1200 GiB disk
    #[value(name = "standard-60")]
    Standard60,
}

impl VmSize {
    /// The value `ubi vm create --size` expects.
    pub(crate) fn as_ubi_size(self) -> &'static str {
        match self {
            VmSize::Burstable1 => "burstable-1",
            VmSize::Burstable2 => "burstable-2",
            VmSize::Standard2 => "standard-2",
            VmSize::Standard4 => "standard-4",
            VmSize::Standard8 => "standard-8",
            VmSize::Standard16 => "standard-16",
            VmSize::Standard30 => "standard-30",
            VmSize::Standard60 => "standard-60",
        }
    }

    /// Boot disk size to request with this VM size, as the number
    /// `ubi vm create --storage-size` expects.
    ///
    /// Ubicloud accepts exactly two disk sizes for each VM size and refuses
    /// anything else, so one disk constant cannot serve every size. This is
    /// always the smaller of the two (the larger is double).
    pub(crate) fn storage_size_gib(self) -> u32 {
        match self {
            VmSize::Burstable1 => 10,
            VmSize::Burstable2 => 20,
            VmSize::Standard2 => 40,
            VmSize::Standard4 => 80,
            VmSize::Standard8 => 160,
            VmSize::Standard16 => 320,
            VmSize::Standard30 => 600,
            VmSize::Standard60 => 1200,
        }
    }
}

/// `kd ubiworker create [NAME] [--size SIZE] [--pkg PACKAGE]...` arguments.
#[derive(Args)]
pub struct CreateArgs {
    /// Worker name. Defaults to `ubiworker-<local timestamp>`. A custom
    /// name gets the `ubiworker-` prefix prepended automatically if it's
    /// missing.
    pub name: Option<String>,

    /// Ubicloud VM size, which also determines the disk size. Burstable
    /// sizes share their CPUs: Ubicloud limits them to about half of their
    /// total vCPU time, apart from brief bursts.
    #[arg(long, value_enum, default_value_t = VmSize::Standard4)]
    pub size: VmSize,

    /// Apt package to install on the worker at first boot (repeatable:
    /// `--pkg build-essential --pkg git`). Installation — together with an
    /// `apt-get dist-upgrade` — runs asynchronously in a detached systemd
    /// unit (`kd-bootstrap`) that is launched only *after* tailscale
    /// enrollment succeeds, and never waited on by `create` or by
    /// enrollment itself: `create` returns as soon as `ubi vm create` does.
    /// Bootstrap runs after, not before or alongside, because tailscale's
    /// own installer shells out to `apt-get install` with no dpkg-lock
    /// timeout of its own, so a bootstrap running earlier could hold the
    /// lock out from under it and burn through enrollment's retry budget.
    /// Progress lands in `/var/log/kd-bootstrap.log` on the worker, and
    /// `systemctl status kd-bootstrap` shows whether it's still running.
    #[arg(long = "pkg", value_name = "PACKAGE")]
    pub pkgs: Vec<String>,
}

/// `kd ubiworker destroy [NAME...] [--all]` arguments.
#[derive(Args)]
pub struct DestroyArgs {
    /// Worker name(s) to destroy. If omitted (and `--all` isn't given),
    /// exactly one owned ubiworker must exist and it is targeted
    /// automatically.
    pub names: Vec<String>,

    /// Destroy every owned ubiworker. A no-op (not an error) if none
    /// exist, so scripted cleanup doesn't have to special-case an empty
    /// owned-worker listing.
    #[arg(short, long, conflicts_with = "names")]
    pub all: bool,
}

/// `kd ubiworker ssh [ARGS...]` arguments.
///
/// Deliberately a single trailing capture, not a `name: Option<String>`
/// positional followed by a separate `ssh_args: Vec<String>` (an earlier,
/// buggy shape). Splitting into two positionals let clap's *global* `-v`/`-q`
/// flags steal a hyphen-leading token that was meant for `ssh` as soon as the
/// `name` positional had already been satisfied — e.g. `kd ubiworker ssh
/// myname -v` parsed `-v` as kd's own verbosity flag instead of forwarding it,
/// because the trailing-vararg positional hadn't "started" yet from clap's
/// point of view. A single positional has no such handoff point: once
/// anything after `ssh` starts matching, every remaining token — flag-shaped
/// or not — belongs to this vec, `-v`/`-q` included. See `ssh::split_target`
/// for how the first element is then reinterpreted as an optional worker
/// name.
///
/// `OsString`, not `String`: the module docs promise ssh args are forwarded
/// verbatim, and `String` would reject a non-UTF-8 argument (a legal argv
/// entry on Unix) that `ssh` itself would happily accept.
#[derive(Args)]
pub struct SshArgs {
    /// Optionally a worker name, then arguments forwarded verbatim to `ssh`
    /// after the `user@host` destination.
    ///
    /// The first element is treated as the worker name unless it starts with
    /// `-` (see `ssh::split_target`); everything else is forwarded to `ssh`
    /// as-is — a remote command, or flags like `-L`/`-D`. An ssh flag clap
    /// doesn't itself recognize (e.g. `-L 8080:localhost:80`) is captured
    /// here just fine with no name given and no `--` needed. But a flag that
    /// *does* collide with one of kd's own registered flags — `-v`, `-q`,
    /// `-h` (and their long forms) — is claimed by kd first, before this
    /// vec ever sees it, exactly as it would be anywhere else in the
    /// command line; use `--` to force it through instead (e.g. `kd
    /// ubiworker ssh -- -v` to run `ssh -v` for its own verbose output). See
    /// the CLI wiring tests in `crate::cmd::tests` for both cases pinned
    /// directly against clap's parse output.
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "NAME_OR_SSH_ARG"
    )]
    pub args: Vec<std::ffi::OsString>,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Create a ubiworker VM and enroll it into the tailnet
    ///
    /// Fetches every SSH key registered in the Ubicloud account, mints a
    /// one-use tailscale auth key, and creates the VM with a first-boot
    /// script that installs tailscale and joins the tailnet under it. Once
    /// that succeeds, the same script also bootstraps apt packages (the
    /// hardcoded base set plus any `--pkg` flags) asynchronously, in a
    /// detached systemd unit launched only after enrollment — never before
    /// or alongside it, since tailscale's own installer needs the dpkg lock
    /// too and has no lock timeout of its own.
    Create(CreateArgs),
    /// Destroy one or more ubiworker VMs
    ///
    /// Takes any number of names, or --all to destroy every owned
    /// ubiworker. With neither, targets the sole existing ubiworker (an
    /// error if there are zero or more than one). There is no confirmation
    /// prompt (see SPEC.md); resolution is fail-closed, so a name that
    /// doesn't match destroys nothing rather than partially executing.
    Destroy(DestroyArgs),
    /// List existing ubiworker VMs
    List,
    /// Connect to an owned ubiworker over Tailscale SSH
    ///
    /// With no name, targets the sole existing ubiworker, exactly like
    /// `destroy`. The first argument is the worker name unless it starts
    /// with `-`, in which case there is no name and every argument is
    /// forwarded to ssh (a remote command, or flags like `-L`); a leading
    /// flag that also happens to be one of kd's own (`-v`/`-q`/`-h`) is
    /// claimed by kd instead, so route it through with `--` (e.g. `kd
    /// ubiworker ssh -- -v`). kd execs directly into `tailscale ssh`,
    /// replacing itself, so the exit code/signals/tty behave exactly as they
    /// would running it by hand. Going through `tailscale ssh` rather than
    /// plain `ssh` is what gives host-key verification without known-hosts
    /// pinning (see `ssh` module docs and SPEC.md): worker names are reused
    /// and each fresh boot gets a new OpenSSH host key, so ordinary pinning
    /// would hard-fail every reconnection, whereas the Tailscale-managed
    /// host key is advertised through the coordination server and checked
    /// against that.
    Ssh(SshArgs),
}

impl Commands {
    pub fn run(self) -> anyhow::Result<()> {
        match self {
            Commands::Create(args) => create::run(args),
            Commands::Destroy(args) => destroy::run(args),
            Commands::List => list::run(),
            Commands::Ssh(args) => ssh::run(args),
        }
    }
}

// ── Name normalization/validation ───────────────────────────────────────
// Shared by `create` and `destroy`: both accept an optional user-supplied
// name that needs the same prefixing and charset validation.

/// Render the default worker name, `ubiworker-YYYYMMDD-HHMMSS`, from a
/// caller-supplied local timestamp.
///
/// Takes the timestamp as a parameter rather than calling `Zoned::now()`
/// itself so tests can pin the clock without touching process state.
pub(crate) fn default_worker_name(now: &jiff::Zoned) -> String {
    format!(
        "{}{:04}{:02}{:02}-{:02}{:02}{:02}",
        NAME_PREFIX,
        now.year(),
        now.month(),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    )
}

/// Ubicloud's own VM-name rule, mirrored exactly from `ubicloud`'s
/// `ALLOWED_NAME_PATTERN` (`lib/validation.rb`): `^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$`.
/// Lowercase alphanumerics and hyphens only, at most 63 characters, and must
/// not start or end with a hyphen. kd enforces this locally so a name
/// Ubicloud would reject server-side fails fast here, before a one-use
/// tailscale key gets minted for a VM that will never be created (see
/// [`mint_auth_key`] and its expiry, which bounds — but doesn't eliminate —
/// the cost of that kind of waste). Because [`NAME_PREFIX`]
/// eats into the 63-character budget, a custom name's *suffix* only has
/// `63 - NAME_PREFIX.len()` characters to work with.
///
/// This charset is also what makes [`render_init_script`]'s unescaped
/// single-quote interpolation of the name safe: no character in it is a
/// `'`. That charset is strictly narrower than the pattern it replaced, so
/// the safety property still holds; changing it again means re-checking
/// that justification.
///
/// [`mint_auth_key`]: crate::cmd::worker_bootstrap::tailscale::mint_auth_key
/// [`render_init_script`]: crate::cmd::worker_bootstrap::init_script::render_init_script
///
/// Implemented over `chars()` rather than a regex dependency — the pattern
/// is simple enough that spelling it out as "first/last char alnum, all
/// chars alnum-or-hyphen, length in 1..=63" is clearer than pulling in a
/// crate for it.
fn has_valid_name_chars(name: &str) -> bool {
    let chars: Vec<char> = name.chars().collect();
    let is_alnum = |c: &char| c.is_ascii_digit() || c.is_ascii_lowercase();

    !chars.is_empty()
        && chars.len() <= 63
        && is_alnum(&chars[0])
        && is_alnum(chars.last().unwrap())
        && chars.iter().all(|c| is_alnum(c) || *c == '-')
}

/// Add the `ubiworker-` ownership prefix if it's not already present, so a
/// bare name like `foo` and an explicit `ubiworker-foo` both resolve to the
/// same VM.
fn with_prefix(name: &str) -> String {
    if name.starts_with(NAME_PREFIX) {
        name.to_string()
    } else {
        format!("{NAME_PREFIX}{name}")
    }
}

/// Normalize a user-supplied worker name for `create`/`destroy`: add the
/// ownership prefix if missing, then validate the resulting charset. This
/// is the one gate every custom name passes through.
pub(crate) fn normalize_worker_name(name: &str) -> anyhow::Result<String> {
    let prefixed = with_prefix(name);
    if !has_valid_name_chars(&prefixed) {
        bail!(
            "invalid worker name '{prefixed}': must be lowercase alphanumerics and hyphens, \
             at most 63 characters, and must not start or end with a hyphen (Ubicloud's \
             VM-name rule; checked after adding the 'ubiworker-' prefix)"
        );
    }
    Ok(prefixed)
}

// ── Worker listing ───────────────────────────────────────────────────────
// Shared by `list` and by `destroy` when no name is given.

/// One row of `ubi vm list` output, using the exact columns we requested
/// (`-f location,name,id,ip4`) so parsing doesn't depend on `ubi`'s default
/// column set, which is not a contract kd controls.
///
/// `ip4` is the only nullable column: `ubi`'s `format_rows` (in `ubi_cli.rb`)
/// renders a null ip4 as an empty, space-padded cell rather than omitting
/// the column, so a whitespace split of an IPv4-less VM's row yields 3
/// tokens instead of 4. `location`/`name`/`id` are never null in `ubi`'s own
/// data model, so they stay plain `String`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VmRow {
    pub(crate) location: String,
    pub(crate) name: String,
    pub(crate) id: String,
    pub(crate) ip4: Option<String>,
}

/// Parse `ubi vm list -N -f location,name,id,ip4` output into rows.
///
/// `-N` suppresses the header, so every line is (supposed to be) data,
/// whitespace-separated. Blank lines are skipped. A row with 4 tokens has
/// an ip4; one with 3 tokens is missing its (nullable) ip4 — see [`VmRow`].
/// Any other non-blank token count is an error naming the offending line:
/// this used to be tolerated (ragged rows silently dropped), but `destroy`
/// with no name argument resolves its target by counting rows from this
/// parse, so silently dropping a row here could make it misidentify "the
/// sole worker" when a row actually failed to parse. Fail closed instead —
/// a parse error surfacing as a command failure is much safer than a wrong
/// VM getting destroyed.
pub(crate) fn parse_vm_list(output: &str) -> anyhow::Result<Vec<VmRow>> {
    let mut rows = Vec::new();
    for line in output.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let row = match line.split_whitespace().collect::<Vec<_>>().as_slice() {
            [location, name, id, ip4] => VmRow {
                location: location.to_string(),
                name: name.to_string(),
                id: id.to_string(),
                ip4: Some(ip4.to_string()),
            },
            [location, name, id] => VmRow {
                location: location.to_string(),
                name: name.to_string(),
                id: id.to_string(),
                ip4: None,
            },
            _ => bail!(
                "unexpected 'ubi vm list' row (expected 3 columns, or 4 with an ip4): '{line}'"
            ),
        };
        rows.push(row);
    }
    Ok(rows)
}

/// The ownership test itself (see module docs): location match plus name
/// prefix match. Kept separate from [`parse_vm_list`] so it stays testable
/// on its own and reusable if a future command needs the same filter.
pub(crate) fn is_owned(row: &VmRow) -> bool {
    row.location == LOCATION && row.name.starts_with(NAME_PREFIX)
}

/// List every VM `ubi` knows about and filter down to the ones kd owns.
///
/// Filtering by location happens client-side here rather than via `ubi
/// vm list`'s own `-l` flag: `-l`'s exact matching semantics (prefix vs.
/// exact match, and its behavior on a typo'd location) aren't documented or
/// confirmed, so this keeps the filter in code kd controls and can test.
pub(crate) fn owned_workers(sh: &Shell) -> anyhow::Result<Vec<VmRow>> {
    let output = cmd!(sh, "ubi vm list -N -f location,name,id,ip4").read()?;
    let rows = parse_vm_list(&output)?;
    let total = rows.len();
    let owned: Vec<VmRow> = rows.into_iter().filter(is_owned).collect();
    // The only -v visibility into this path: how much the ownership filter
    // discarded. A worker "missing" from `list` is almost always sitting in
    // the total-minus-owned gap (wrong location or prefix), and this line is
    // what shows that without hand-running `ubi vm list`.
    debug!(
        "ubi vm list: {} rows total, {} owned ubiworkers",
        total,
        owned.len()
    );
    Ok(owned)
}

// ── Credentials ──────────────────────────────────────────────────────────
// What ubiworker's subcommands check with `worker_bootstrap::require_envs`
// before any `ubi` call or Tailscale request; see there for how missing
// variables are reported.

/// Ubicloud API token. Read by the `ubi` binary itself, never by kd; kd only
/// checks it's present so the failure surfaces here rather than as an
/// opaque `ubi` error mid-command.
pub(crate) const UBI_TOKEN: EnvVar = EnvVar {
    name: "UBI_TOKEN",
    how_to_get: "open https://console.ubicloud.com, pick your project, open its Tokens page, \
                 Create Token, and export the value it shows",
};

/// Tailscale OAuth client id, used (with the secret) to mint per-worker
/// auth keys. Needs the `auth_keys` write scope and must own
/// [`TAILSCALE_TAG`].
///
/// The hint spells out `tag:ubicloud` literally because a `const &str`
/// can't be interpolated into another const; a test pins it to
/// [`TAILSCALE_TAG`] so the two can't silently diverge.
pub(crate) const TS_API_CLIENT_ID: EnvVar = EnvVar {
    name: "TS_API_CLIENT_ID",
    how_to_get: "open https://console.tailscale.com/admin/settings/trust-credentials, create an \
                 OAuth credential with the auth_keys write scope and tag tag:ubicloud; the \
                 client id is shown on the credential afterwards",
};

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;
    use jiff::tz::TimeZone;
    use std::path::PathBuf;

    /// Pins every accepted `--size` value to the size and disk sent to
    /// Ubicloud. Ubicloud refuses a disk size that doesn't belong to the VM
    /// size, and kd would only find out after minting an auth key, so the
    /// pairs are written out here independently of the code. Also checks
    /// that the name typed on the command line is the name `ubi` gets, since
    /// the two are spelled separately.
    #[test]
    fn vm_sizes_map_to_ubicloud_names_and_disks() {
        let sizes: Vec<(String, &str, u32)> = VmSize::value_variants()
            .iter()
            .map(|s| {
                let flag_value = s.to_possible_value().unwrap().get_name().to_string();
                (flag_value, s.as_ubi_size(), s.storage_size_gib())
            })
            .collect();
        let expected: Vec<(String, &str, u32)> = [
            ("burstable-1", 10),
            ("burstable-2", 20),
            ("standard-2", 40),
            ("standard-4", 80),
            ("standard-8", 160),
            ("standard-16", 320),
            ("standard-30", 600),
            ("standard-60", 1200),
        ]
        .into_iter()
        .map(|(name, disk)| (name.to_string(), name, disk))
        .collect();
        assert_eq!(sizes, expected);
    }

    /// `create` without `--size` must keep making a `standard-4`: a changed
    /// default would silently change what every existing invocation costs.
    /// An unknown size must be refused by argument parsing, before anything
    /// is minted or billed.
    #[test]
    fn create_size_defaults_to_standard_4_and_rejects_unknown_sizes() {
        #[derive(clap::Parser)]
        struct TestCreate {
            #[command(flatten)]
            args: CreateArgs,
        }
        let parse = |argv: &[&str]| {
            <TestCreate as clap::Parser>::try_parse_from(argv).map(|cli| cli.args.size)
        };

        assert_eq!(parse(&["create"]).unwrap(), VmSize::Standard4);
        assert_eq!(
            parse(&["create", "--size", "standard-16"]).unwrap(),
            VmSize::Standard16
        );
        assert!(parse(&["create", "--size", "standard-5"]).is_err());
    }

    /// The Tailscale hint names the tag literally (see the const's docs);
    /// this keeps it from drifting if `TAILSCALE_TAG` is ever changed.
    #[test]
    fn tailscale_client_id_hint_names_the_real_tag() {
        assert!(TS_API_CLIENT_ID.how_to_get.contains(TAILSCALE_TAG));
    }

    // ── validate_unix_user ───────────────────────────────────────────────
    // The username flows unescaped into `--unix-user=` and `user@host`, so
    // these pin the charset as the one defence against a surprising
    // `id -un` result landing in either place, and pin it to Ubicloud's
    // rule specifically so the preflight can't drift looser than the
    // server-side check it exists to front-run.

    /// Ordinary Ubicloud-compatible local usernames must keep passing:
    /// rejecting a valid operator here would block `create` before it does
    /// anything, so the acceptance side of the rule matters as much as the
    /// rejection side. Includes both Ubicloud boundaries (underscore first
    /// char, exactly 32 characters).
    #[test]
    fn validate_unix_user_accepts_ubicloud_compatible_names() {
        let max_len = format!("a{}", "b".repeat(31));
        assert_eq!(max_len.len(), 32);
        for user in ["alice", "a-b_c", "user123", "_svc", max_len.as_str()] {
            assert!(validate_unix_user(user).is_ok(), "{user} should be valid");
        }
    }

    /// Names Ubicloud rejects must be rejected *here*, before any key is
    /// minted or VM billed: uppercase, periods, a leading digit or hyphen,
    /// and 33+ characters all match Ubicloud's `[a-z_][a-z0-9_-]{0,31}`
    /// refusal. A looser local rule would let these fail late at `ubi vm
    /// create`.
    #[test]
    fn validate_unix_user_mirrors_ubicloud_rejections() {
        let too_long = format!("a{}", "b".repeat(32));
        assert_eq!(too_long.len(), 33);
        for user in ["Alice", "john.doe", "1john", "-flag", too_long.as_str()] {
            assert!(
                validate_unix_user(user).is_err(),
                "{user:?} should be rejected"
            );
        }
    }

    /// Empty, whitespace-bearing (including leading/trailing — the value
    /// is validated as reported, never trimmed), `@`-bearing, and
    /// backslash-bearing names must be refused: each would change the
    /// meaning of the `user@host` destination or of `ubi`'s argv rather
    /// than just failing late.
    #[test]
    fn validate_unix_user_rejects_unsafe_names() {
        for user in [
            "",
            "a b",
            " alice",
            "alice ",
            "alice@corp",
            "a\nb",
            "dom\\user",
        ] {
            assert!(
                validate_unix_user(user).is_err(),
                "{user:?} should be rejected"
            );
        }
    }

    /// `root` is syntactically a valid Ubicloud username but must be
    /// refused: it's what `id -un` reports under `sudo`, and accepting it
    /// would provision (and print a policy grant for) direct remote root.
    /// The error must point at sudo so the operator knows the fix.
    #[test]
    fn validate_unix_user_rejects_root_and_mentions_sudo() {
        let err = validate_unix_user("root").unwrap_err();
        assert!(err.to_string().contains("sudo"), "unexpected error: {err}");
    }

    // ── local_unix_user ──────────────────────────────────────────────────
    // These run a fake `id` placed on the Shell's *own* PATH: xshell's
    // `Shell::set_var` scopes the variable to commands spawned through that
    // Shell, so the test process's environment is never mutated (the
    // project forbids env mutation in tests — see CLAUDE.md).

    /// Build a Shell whose `id` is a script that records its argv and
    /// prints `output` (verbatim, so tests control the trailing newline).
    /// Returns the Shell, the temp dir that must outlive it, and the path
    /// the fake writes its argv to.
    fn shell_with_fake_id(output: &str, exit_code: i32) -> (Shell, tempfile::TempDir, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let argv_log = dir.path().join("id-argv");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nprintf '%s' '{}'\nexit {}\n",
            argv_log.display(),
            output.replace('\'', "'\\''"),
            exit_code
        );
        let id_path = dir.path().join("id");
        std::fs::write(&id_path, script).unwrap();
        std::fs::set_permissions(&id_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let sh = Shell::new().unwrap();
        // Prepend so the fake shadows the real `id` for this Shell only.
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![dir.path().to_path_buf()];
        paths.extend(std::env::split_paths(&path));
        sh.set_var("PATH", std::env::join_paths(paths).unwrap());
        (sh, dir, argv_log)
    }

    /// The central contract of the username change: the account comes from
    /// `id -un` (not a constant, not `$USER`), with the newline `id` prints
    /// stripped and nothing else altered. A regression to any other source
    /// would leave the pure-validator tests green, so this is the one test
    /// that actually pins the lookup.
    #[test]
    fn local_unix_user_runs_id_un_and_returns_its_output() {
        let (sh, _dir, argv_log) = shell_with_fake_id("alice\n", 0);
        assert_eq!(local_unix_user(&sh).unwrap(), "alice");
        assert_eq!(std::fs::read_to_string(argv_log).unwrap(), "-un\n");
    }

    /// A username `id` reports that Ubicloud would refuse must surface as
    /// kd's own validation error — proving the lookup result actually goes
    /// through `validate_unix_user` rather than being returned raw.
    #[test]
    fn local_unix_user_rejects_invalid_reported_name() {
        let (sh, _dir, _) = shell_with_fake_id("Alice\n", 0);
        let err = local_unix_user(&sh).unwrap_err();
        assert!(err.to_string().contains("Alice"), "unexpected error: {err}");
    }

    /// A failing `id` must propagate as an error naming the lookup, not be
    /// swallowed into an empty or garbage username.
    #[test]
    fn local_unix_user_propagates_id_failure() {
        let (sh, _dir, _) = shell_with_fake_id("", 3);
        let err = local_unix_user(&sh).unwrap_err();
        assert!(
            err.to_string().contains("id -un"),
            "unexpected error: {err}"
        );
    }

    /// `default_worker_name` must format from the supplied instant, not the
    /// system clock — this is what makes the function safe to call from
    /// tests at all. Uses UTC so the assertion doesn't depend on the host's
    /// local timezone.
    #[test]
    fn default_worker_name_formats_fixed_instant() {
        let now = date(2026, 8, 3)
            .at(15, 4, 5, 0)
            .to_zoned(TimeZone::UTC)
            .unwrap();
        assert_eq!(default_worker_name(&now), "ubiworker-20260803-150405");
    }

    /// Guards against a regression where the implementation converts to UTC
    /// before reading off date/time components. America/New_York in January
    /// is fixed at EST (UTC-5, no DST), so 21:30 local on the 15th is 02:30
    /// UTC on the *16th* — if `default_worker_name` ever read UTC components
    /// instead of the `Zoned`'s own local ones, this would fail on the date
    /// alone, not just the time.
    #[test]
    fn default_worker_name_uses_local_components_in_non_utc_zone() {
        let tz = TimeZone::get("America/New_York").expect("tzdb must include America/New_York");
        let now = date(2026, 1, 15).at(21, 30, 0, 0).to_zoned(tz).unwrap();
        assert_eq!(default_worker_name(&now), "ubiworker-20260115-213000");
    }

    #[test]
    fn has_valid_name_chars_rejects_empty() {
        assert!(!has_valid_name_chars(""));
    }

    #[test]
    fn has_valid_name_chars_rejects_invalid_chars() {
        assert!(!has_valid_name_chars("ubiworker-foo bar"));
        assert!(!has_valid_name_chars("ubiworker-foo_bar"));
    }

    /// Uppercase used to be accepted under the old `[A-Za-z0-9-]+` charset;
    /// Ubicloud's actual rule is lowercase-only.
    #[test]
    fn has_valid_name_chars_rejects_uppercase() {
        assert!(!has_valid_name_chars("ubiworker-Foo-123"));
    }

    #[test]
    fn has_valid_name_chars_accepts_alnum_and_hyphen() {
        assert!(has_valid_name_chars("ubiworker-foo-123"));
    }

    /// Ubicloud's `ALLOWED_NAME_PATTERN` forbids leading/trailing hyphens;
    /// the old charset didn't. A bare custom name of `""` prefixed to
    /// `ubiworker-` is the sneakiest way to hit this: it *looks* like a
    /// normal prefixed name but ends in a hyphen with nothing after it.
    #[test]
    fn has_valid_name_chars_rejects_trailing_hyphen() {
        assert!(!has_valid_name_chars("ubiworker-foo-"));
        assert!(!has_valid_name_chars("ubiworker-"));
    }

    #[test]
    fn has_valid_name_chars_rejects_leading_hyphen() {
        assert!(!has_valid_name_chars("-ubiworker-foo"));
    }

    #[test]
    fn has_valid_name_chars_rejects_64_chars() {
        let name = "a".repeat(64);
        assert!(!has_valid_name_chars(&name));
    }

    #[test]
    fn has_valid_name_chars_accepts_63_chars() {
        let name = "a".repeat(63);
        assert!(has_valid_name_chars(&name));
    }

    /// The error message is user-facing guidance for picking a valid name,
    /// not just an internal assertion — it must actually describe the rule.
    #[test]
    fn normalize_worker_name_error_names_the_rule() {
        let err = normalize_worker_name("").unwrap_err();
        let message = err.to_string();
        assert!(message.contains("lowercase"), "unexpected error: {message}");
        assert!(message.contains("hyphen"), "unexpected error: {message}");
        assert!(message.contains("63"), "unexpected error: {message}");
    }

    #[test]
    fn with_prefix_adds_prefix_when_missing() {
        assert_eq!(with_prefix("foo"), "ubiworker-foo");
    }

    #[test]
    fn with_prefix_preserves_existing_prefix() {
        assert_eq!(with_prefix("ubiworker-foo"), "ubiworker-foo");
    }

    /// A name given without the prefix should end up identical to the same
    /// name given with it — that equivalence is the point of prefixing.
    #[test]
    fn normalize_worker_name_prefix_and_no_prefix_agree() {
        assert_eq!(
            normalize_worker_name("foo").unwrap(),
            normalize_worker_name("ubiworker-foo").unwrap()
        );
    }

    #[test]
    fn normalize_worker_name_rejects_invalid_chars() {
        let err = normalize_worker_name("foo bar").unwrap_err();
        assert!(err.to_string().contains("invalid worker name"));
    }

    #[test]
    fn parse_vm_list_parses_well_formed_rows() {
        let output = "us-east-a2 ubiworker-a id-1 1.2.3.4\nus-east-a2 ubiworker-b id-2 5.6.7.8\n";
        let rows = parse_vm_list(output).unwrap();
        assert_eq!(
            rows,
            vec![
                VmRow {
                    location: "us-east-a2".to_string(),
                    name: "ubiworker-a".to_string(),
                    id: "id-1".to_string(),
                    ip4: Some("1.2.3.4".to_string()),
                },
                VmRow {
                    location: "us-east-a2".to_string(),
                    name: "ubiworker-b".to_string(),
                    id: "id-2".to_string(),
                    ip4: Some("5.6.7.8".to_string()),
                },
            ]
        );
    }

    #[test]
    fn parse_vm_list_skips_blank_lines() {
        let output = "\nus-east-a2 ubiworker-a id-1 1.2.3.4\n\n";
        let rows = parse_vm_list(output).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "ubiworker-a");
    }

    /// A 3-token row is `ubi`'s rendering of an IPv4-less VM (see [`VmRow`]
    /// docs), not a malformed row — it must parse successfully with
    /// `ip4: None`, not get skipped or error out.
    #[test]
    fn parse_vm_list_three_tokens_means_missing_ip4() {
        let output = "us-east-a2 ubiworker-a id-1\n";
        let rows = parse_vm_list(output).unwrap();
        assert_eq!(
            rows,
            vec![VmRow {
                location: "us-east-a2".to_string(),
                name: "ubiworker-a".to_string(),
                id: "id-1".to_string(),
                ip4: None,
            }]
        );
    }

    /// Replaces the old "ragged rows are silently skipped" behavior: since
    /// `destroy` with no name resolves its target by counting rows from
    /// this parse, silently dropping a malformed row could make it
    /// misidentify "the sole worker" and destroy the wrong VM. Any token
    /// count other than 3 or 4 must now be a hard error instead.
    #[test]
    fn parse_vm_list_rejects_two_token_row() {
        let err = parse_vm_list("only two\n").unwrap_err();
        assert!(
            err.to_string().contains("only two"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn parse_vm_list_rejects_five_token_row() {
        let err = parse_vm_list("us-east-a2 too many cols here\n").unwrap_err();
        assert!(
            err.to_string().contains("us-east-a2 too many cols here"),
            "unexpected error: {err}"
        );
    }

    fn vm_row(location: &str, name: &str) -> VmRow {
        VmRow {
            location: location.to_string(),
            name: name.to_string(),
            id: "id".to_string(),
            ip4: Some("1.2.3.4".to_string()),
        }
    }

    #[test]
    fn is_owned_true_for_matching_location_and_prefix() {
        assert!(is_owned(&vm_row(LOCATION, "ubiworker-a")));
    }

    /// Ownership requires *both* conditions — a matching prefix in the
    /// wrong location must not count as kd-owned.
    #[test]
    fn is_owned_false_for_other_location() {
        assert!(!is_owned(&vm_row("eu-west-h1", "ubiworker-a")));
    }

    #[test]
    fn is_owned_false_for_non_prefixed_name() {
        assert!(!is_owned(&vm_row(LOCATION, "some-other-vm")));
    }
}
