//! The `boat` CLI as the pool uses it. Everything that starts a `boat`
//! process for `kd boatpool` is here; what the pool does with the answers is
//! in `pool.rs` and `work.rs`.

use crate::cmd::boatworker::read_boat_json;
use anyhow::{Context, bail};
use rustix::process::{Pid, Signal, kill_process};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, mpsc};
use std::time::{Duration, Instant};
use xshell::{Shell, cmd};

/// Boat label carrying the pool id. It ties a boat to its pool even when kd
/// died between boat creating it and kd recording it, so `close` finds it.
pub const LABEL: &str = "kd-boatpool";

/// Prefix of every pool boat's name. It must not start with
/// `boatworker-`: `kd boatworker destroy --all` deletes everything that does.
pub const NAME_PREFIX: &str = "boatpool-";

// ── The account ──────────────────────────────────────────────────────────

/// The boat account a pool belongs to.
///
/// Boat answers "not found" both for a deleted boat and for one the current
/// login cannot see. So under another login every boat of a pool looks
/// deleted, and kd would forget boats that go on billing. "Not found" is
/// therefore only believed under the account that opened the pool.
pub struct Account {
    expected: String,
    /// Asked once per process at most, and only when it matters.
    current: OnceLock<bool>,
}

impl Account {
    pub fn new(expected: &str) -> Self {
        Self {
            expected: expected.to_owned(),
            current: OnceLock::new(),
        }
    }

    /// Whether boat is signed in to this account now. A failure to find out
    /// counts as no.
    pub fn is_current(&self) -> bool {
        *self
            .current
            .get_or_init(|| current_account().is_ok_and(|now| now == self.expected))
    }
}

/// The account `boat` is signed in to, as a hash: boat identifies accounts by
/// e-mail address, which has no business in kd's records.
pub fn current_account() -> anyhow::Result<String> {
    #[derive(Deserialize)]
    struct Status {
        account: Option<Identity>,
    }
    #[derive(Deserialize)]
    struct Identity {
        identifier: Option<String>,
    }
    let sh = Shell::new()?;
    let json = read_boat_json(cmd!(sh, "boat status --json"))
        .context("failed to ask boat who is signed in")?;
    let status: Status =
        serde_json::from_str(&json).context("failed to parse 'boat status --json' output")?;
    let identifier = status
        .account
        .and_then(|account| account.identifier)
        .context("boat is not signed in (run `boat login`)")?;
    let digest = Sha256::digest(identifier);
    Ok(digest.iter().take(8).map(|b| format!("{b:02x}")).collect())
}

// ── Creating ─────────────────────────────────────────────────────────────

/// The parts of `boat limits --json` that say whether a start is free.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Limits {
    can_start: bool,
    /// `None` when boat would refuse the start.
    next_start_dollars: Option<f64>,
    starts: Starts,
    start_window_full: Option<WindowFull>,
}

#[derive(Debug, Deserialize)]
struct Starts {
    minute: Window,
    hour: Window,
    day: Window,
    #[serde(default)]
    unlimited: bool,
}

#[derive(Debug, Deserialize)]
struct Window {
    remaining: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WindowFull {
    frees_at: Option<String>,
}

impl Limits {
    pub fn fetch(sh: &Shell) -> anyhow::Result<Self> {
        let json = read_boat_json(cmd!(sh, "boat limits --json"))?;
        serde_json::from_str(&json).context("failed to parse 'boat limits --json' output")
    }

    /// How many starts are free right now. Anything unclear counts as none:
    /// kd never makes a start that could cost money.
    pub fn free_starts(&self) -> usize {
        if !self.can_start || self.next_start_dollars != Some(0.0) {
            return 0;
        }
        if self.starts.unlimited {
            return usize::MAX;
        }
        [&self.starts.minute, &self.starts.hour, &self.starts.day]
            .iter()
            .map(|window| window.remaining.unwrap_or(0))
            .min()
            .map_or(0, |n| usize::try_from(n).unwrap_or(usize::MAX))
    }

    /// When boat says the full window has room again.
    pub fn frees_at(&self) -> &str {
        self.start_window_full
            .as_ref()
            .and_then(|window| window.frees_at.as_deref())
            .unwrap_or("a time boat did not say")
    }
}

/// The `boat` arguments that create a pool boat. Pinned by a test, because
/// losing `--no-env` would hand every boat the account's stored secrets, and
/// losing `--ttl` would let a forgotten one bill for ever.
fn new_args(name: &str, machine_type: &str, pool: &str, ttl_seconds: i64) -> Vec<String> {
    [
        "new",
        "--no-env",
        "--no-snapshots",
        "--no-monitoring",
        "--type",
        machine_type,
        "--ttl",
        &ttl_seconds.to_string(),
        "--name",
        name,
        "--label",
        &format!("{LABEL}={pool}"),
        "--json",
    ]
    .map(str::to_owned)
    .to_vec()
}

/// How long a boat may take to become ready. Usually it is seconds, and two
/// minutes was seen once. Without a limit, a `boat new` that hangs would keep
/// the pool locked, `close` included.
const CREATE_LIMIT: Duration = Duration::from_secs(600);

/// One line of `boat new --json`, reduced to what kd needs.
#[derive(Deserialize)]
struct NewEvent {
    event: Option<String>,
    id: Option<String>,
    error: Option<String>,
}

/// Create a boat and wait until boat reports it ready. Makes one attempt.
///
/// `created` gets the id as soon as boat prints it, before the boat is ready,
/// so the caller can record it. From that moment it bills, whatever happens
/// to it or to kd.
pub fn create(
    name: &str,
    machine_type: &str,
    pool: &str,
    ttl_seconds: i64,
    created: impl FnOnce(&str) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut child = Command::new("boat")
        .args(new_args(name, machine_type, pool, ttl_seconds))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("failed to run `boat new`")?;
    let pid = Pid::from_child(&child);
    let (finished, watch) = mpsc::channel::<()>();
    std::thread::spawn(move || {
        if watch.recv_timeout(CREATE_LIMIT) == Err(mpsc::RecvTimeoutError::Timeout) {
            let _ = kill_process(pid, Signal::TERM);
        }
    });
    let mut created = Some(created);
    let mut ready = false;
    let mut error = None;
    for line in BufReader::new(child.stdout.take().expect("stdout is piped")).lines() {
        // Lines that are not JSON (an update notice, say) must not hide the
        // ones around them, which may carry the id.
        let Ok(event) = serde_json::from_str::<NewEvent>(&line?) else {
            continue;
        };
        if let Some(id) = &event.id
            && let Some(created) = created.take()
        {
            created(id)?;
        }
        ready |= event.event.as_deref() == Some("ready");
        error = event.error.or(error);
    }
    drop(finished);
    let status = child.wait()?;
    if !status.success() || !ready || created.is_some() {
        bail!(
            "`boat new` for {name} did not report a ready boat ({status}){}",
            error.map(|e| format!(": {e}")).unwrap_or_default()
        );
    }
    Ok(())
}

// ── Looking and deleting ─────────────────────────────────────────────────

/// One boat in a listing.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct Listed {
    pub id: String,
    pub name: Option<String>,
    pub state: String,
    #[serde(rename = "archiveAfter")]
    pub deadline: Option<String>,
}

#[derive(Deserialize)]
struct Page {
    sandboxes: Vec<Listed>,
}

/// Every boat labelled with `pool`, in any state.
pub fn list_pool(sh: &Shell, pool: &str) -> anyhow::Result<Vec<Listed>> {
    let label = format!("{LABEL}={pool}");
    let json = read_boat_json(cmd!(sh, "boat list --label {label} --json"))
        .context("failed to list the pool's boats")?;
    Ok(serde_json::from_str::<Page>(&json)
        .context("failed to parse 'boat list --json' output")?
        .sandboxes)
}

/// Every boat on the account, for finding pool boats with no record here.
pub fn list_all(sh: &Shell) -> anyhow::Result<Vec<Listed>> {
    let json =
        read_boat_json(cmd!(sh, "boat list --all --json")).context("failed to list boats")?;
    Ok(serde_json::from_str::<Page>(&json)
        .context("failed to parse 'boat list --json' output")?
        .sandboxes)
}

/// What a boat's state means for the pool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    Live,
    /// Deleted or stopped for good. Pool boats have no snapshots, so a
    /// stopped one has lost its disk.
    Gone,
    /// Proves nothing either way: a failed request, or a state kd does not
    /// know. Such a boat may still bill, so it is kept but not used.
    Unsure,
}

pub fn standing(state: &str) -> Standing {
    match state {
        "provisioned" | "cloning" | "ready" | "idle" | "running" => Standing::Live,
        "deleted" | "stopped" | "archived" => Standing::Gone,
        _ => Standing::Unsure,
    }
}

/// Look at one boat. "Gone" needs boat's own word: a final state, or its
/// not-found answer under the account the boat belongs to ([`Account`]).
pub fn probe(id: &str, account: &Account) -> Standing {
    #[derive(Deserialize)]
    struct Info {
        sandbox: Option<Listed>,
        status: Option<u16>,
    }
    let output = Command::new("boat")
        .args(["info", id, "--json"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let Ok(output) = output else {
        return Standing::Unsure;
    };
    match serde_json::from_slice::<Info>(&output.stdout) {
        Ok(Info {
            sandbox: Some(boat),
            ..
        }) => standing(&boat.state),
        Ok(Info {
            status: Some(404), ..
        }) if account.is_current() => Standing::Gone,
        _ => Standing::Unsure,
    }
}

/// Delete a boat, and say whether it is confirmed gone.
pub fn delete(id: &str, account: &Account) -> bool {
    let deleted = Command::new("boat")
        .args(["delete", id, "--yes", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    // A failed delete of a boat that was already gone is fine.
    deleted || probe(id, account) == Standing::Gone
}

/// Set a boat's remaining lifetime.
pub fn extend(sh: &Shell, id: &str, seconds: i64) -> anyhow::Result<()> {
    let seconds = seconds.to_string();
    read_boat_json(cmd!(sh, "boat extend {id} --ttl {seconds} --json"))
        .context("failed to push out a boat's deadline")?;
    Ok(())
}

// ── Running commands ─────────────────────────────────────────────────────

/// How a remote command ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    Exited(i32),
    /// The stream stopped without boat's exit frame: the connection was lost,
    /// or a signal ended the client. This is never a success. The command may
    /// still be running, until `remote.sh` stops it at the start of kd's next
    /// step on the boat.
    Unknown,
}

/// One line of `boat exec --json --timeout 0`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Frame {
    #[serde(rename = "type")]
    kind: String,
    data: Option<String>,
    exit_code: Option<i32>,
    signal: Option<serde_json::Value>,
}

/// Follow a stream of exec frames, passing output on as it arrives.
///
/// `sink` is called with whether the text is stderr, and the text. It cannot
/// fail on purpose: when nobody reads the output any more (`kd ... | head`),
/// the command still has a result worth waiting for.
fn follow(stream: impl BufRead, mut sink: impl FnMut(bool, &str)) -> std::io::Result<Ended> {
    let mut ended = Ended::Unknown;
    for line in stream.lines() {
        let Ok(frame) = serde_json::from_str::<Frame>(&line?) else {
            continue;
        };
        match (frame.kind.as_str(), frame.data) {
            ("stdout", Some(text)) => sink(false, &text),
            ("stderr", Some(text)) => sink(true, &text),
            ("exit", _) => {
                let by_signal = frame.signal.and_then(|signal| signal.as_i64());
                ended = Ended::Exited(frame.exit_code.unwrap_or_else(|| {
                    128 + by_signal.and_then(|n| i32::try_from(n).ok()).unwrap_or(0)
                }));
            }
            _ => {}
        }
    }
    Ok(ended)
}

/// What a signal to kd has to act on.
struct Signals {
    /// The local `boat exec` processes to stop.
    running: Vec<Pid>,
    /// How many [`HeldSignals`] exist.
    held: usize,
    /// When the first signal came.
    first: Option<Instant>,
}

static SIGNALS: Mutex<Signals> = Mutex::new(Signals {
    running: Vec::new(),
    held: 0,
    first: None,
});

/// The signal that told kd to stop, or 0.
static INTERRUPTED: AtomicI32 = AtomicI32::new(0);

fn signals() -> MutexGuard<'static, Signals> {
    SIGNALS.lock().expect("nothing panics holding it")
}

/// While one of these exists, a first signal does not end kd, even when no
/// `boat exec` is running. It covers the time from the start of a remote
/// command until that command is known to have ended or was stopped.
pub struct HeldSignals(());

pub fn hold_signals() -> HeldSignals {
    signals().held += 1;
    HeldSignals(())
}

impl Drop for HeldSignals {
    fn drop(&mut self) {
        signals().held -= 1;
    }
}

/// Signals this soon after the first count as the same one: `timeout` signals
/// its child and then the whole group, and Ctrl-C can arrive twice too.
const SAME_SIGNAL: Duration = Duration::from_secs(1);

/// From here on, end remote commands on SIGTERM and SIGINT instead of leaving
/// them behind.
///
/// A signal to kd alone, as a harness's timeout may send it, does not reach
/// the `boat exec` below it, and the command on the boat would run on. While
/// no such command runs, the signals keep their usual effect, and a second
/// signal always does. SIGHUP is left alone, because `nohup` ignores it and a
/// handler would undo that.
pub fn watch_signals() -> anyhow::Result<()> {
    use signal_hook::consts::{SIGINT, SIGTERM};
    let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM])?;
    std::thread::spawn(move || {
        for signal in signals.forever() {
            let mut state = self::signals();
            if state.first.is_some_and(|at| at.elapsed() < SAME_SIGNAL) {
                continue;
            }
            if state.first.is_some() || (state.running.is_empty() && state.held == 0) {
                let _ = signal_hook::low_level::emulate_default_handler(signal);
            }
            state.first = Some(Instant::now());
            INTERRUPTED.store(signal, Ordering::SeqCst);
            for pid in &state.running {
                let _ = kill_process(*pid, Signal::TERM);
            }
        }
    });
    Ok(())
}

/// The signal that told kd to stop, if one did.
pub fn interrupted() -> Option<i32> {
    match INTERRUPTED.load(Ordering::SeqCst) {
        0 => None,
        signal => Some(signal),
    }
}

/// Run a command on a boat and wait for it, with no time limit.
///
/// `--timeout 0` matters: boat's default kills a command after 30 seconds.
pub fn exec(id: &str, command: &[String], sink: impl FnMut(bool, &str)) -> anyhow::Result<Ended> {
    follow_exec(id, command, true, sink)
}

/// [`exec`] for cleaning up after a signal: runs although kd was interrupted,
/// and a second signal ends kd at once.
pub fn exec_last(id: &str, command: &[String]) -> anyhow::Result<Ended> {
    follow_exec(id, command, false, |_, _| {})
}

fn follow_exec(
    id: &str,
    command: &[String],
    stoppable: bool,
    sink: impl FnMut(bool, &str),
) -> anyhow::Result<Ended> {
    let spawn = || {
        Command::new("boat")
            .args(["exec", "--timeout", "0", "--json", id, "--"])
            .args(command)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .context("failed to run `boat exec`")
    };
    let (mut child, pid) = {
        // Started under the lock, so a signal cannot fall between the start
        // and the registration.
        let mut state = signals();
        if stoppable && interrupted().is_some() {
            bail!("interrupted");
        }
        let child = spawn()?;
        let pid = Pid::from_child(&child);
        if stoppable {
            state.running.push(pid);
        }
        (child, pid)
    };
    let stdout = BufReader::new(child.stdout.take().expect("stdout is piped"));
    let ended = follow(stdout, sink);
    if ended.is_err() {
        let _ = kill_process(pid, Signal::TERM);
    }
    // Before `wait`, after which the number may belong to another process.
    signals().running.retain(|running| *running != pid);
    child.wait()?;
    Ok(ended.unwrap_or(Ended::Unknown))
}

/// Copy one file with `boat scp`. One side is `<id>:<path>`.
///
/// Callers only use fixed paths on the boat, so no path a user chose is ever
/// subject to scp's own parsing.
pub fn copy(from: &str, to: &str) -> anyhow::Result<()> {
    let output = Command::new("boat")
        .args(["scp", from, to])
        .stdin(Stdio::null())
        .output()
        .context("failed to run `boat scp`")?;
    if !output.status.success() {
        // Progress chatter also goes to stderr, so it is shown only here.
        let _ = std::io::stderr().write_all(&output.stderr);
        bail!("copying {from} to {to} failed ({})", output.status);
    }
    Ok(())
}

/// The scp name of a path on a boat.
pub fn on_boat(id: &str, path: &str) -> String {
    format!("{id}:{path}")
}

/// A local path as an scp argument. Made absolute by the caller, so that a
/// name with a colon in it is not taken for a remote one.
pub fn local(path: &Path) -> anyhow::Result<&str> {
    path.to_str()
        .with_context(|| format!("{} is not UTF-8", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_boats_get_no_secrets_and_a_deadline() {
        assert_eq!(
            new_args("boatpool-x-1", "large", "x", 10800).join(" "),
            "new --no-env --no-snapshots --no-monitoring --type large --ttl 10800 \
             --name boatpool-x-1 --label kd-boatpool=x --json"
        );
    }

    /// `kd boatworker destroy --all` must never match a pool's boats.
    #[test]
    fn pool_boats_are_not_boatworkers() {
        assert!(!NAME_PREFIX.starts_with(crate::cmd::boatworker::NAME_PREFIX));
    }

    fn limits(can_start: bool, dollars: &str, minute: u32) -> usize {
        serde_json::from_str::<Limits>(&format!(
            r#"{{"canStart":{can_start},"nextStartDollars":{dollars},"startWindowFull":null,
                "starts":{{"minute":{{"remaining":{minute}}},"hour":{{"remaining":50}},
                "day":{{"remaining":900}}}}}}"#
        ))
        .unwrap()
        .free_starts()
    }

    /// Starts past the allowance cost money. Only a clear "free" counts, and
    /// the tightest window decides.
    #[test]
    fn only_clearly_free_starts_count() {
        assert_eq!(limits(true, "0", 3), 3);
        assert_eq!(limits(true, "0", 80), 50);
        assert_eq!(limits(true, "0.03", 3), 0);
        assert_eq!(limits(true, "null", 3), 0);
        assert_eq!(limits(false, "0", 3), 0);
    }

    fn followed(frames: &str) -> (Ended, String, String) {
        let (mut out, mut err) = (String::new(), String::new());
        let ended = follow(frames.as_bytes(), |is_err, text| {
            if is_err { &mut err } else { &mut out }.push_str(text);
        })
        .unwrap();
        (ended, out, err)
    }

    /// The frames are as boat CLI 1.0.200 printed them.
    #[test]
    fn exec_frames_give_output_and_status() {
        let frames = r#"{"processId":6776,"stderrOffset":0,"stdoutOffset":0,"type":"attached"}
{"data":"out\n","nextOffset":4,"type":"stdout"}
{"data":"err\n","nextOffset":4,"type":"stderr"}
{"exitCode":7,"signal":null,"status":"exited","stderrOffset":4,"stdoutOffset":4,"type":"exit"}
"#;
        let expected = (Ended::Exited(7), "out\n".to_owned(), "err\n".to_owned());
        assert_eq!(followed(frames), expected);
    }

    /// Without the exit frame the command may still be running. Taking that
    /// for success would report a build that never finished as good.
    #[test]
    fn a_stream_cut_short_is_not_a_result() {
        let cut = r#"{"data":"ok\n","type":"stdout"}"#;
        assert_eq!(followed(cut).0, Ended::Unknown);
        assert_eq!(followed("").0, Ended::Unknown);
    }

    /// Dropping a boat from the record is what makes it invisible to `close`,
    /// so a state kd does not know must not count as gone.
    #[test]
    fn unknown_states_are_not_gone() {
        assert_eq!(standing("idle"), Standing::Live);
        assert_eq!(standing("deleted"), Standing::Gone);
        for state in ["stopping", "error", "something-new", ""] {
            assert_eq!(standing(state), Standing::Unsure, "{state}");
        }
    }
}
