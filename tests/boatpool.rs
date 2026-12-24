//! `kd boatpool` end to end, without boat.
//!
//! Two halves, because a boat holds the checkout at its own absolute path: a
//! fake boat that really synced would overwrite the checkout under test.
//!
//! - The real `kd` binary against a fake `boat` that keeps its boats as files
//!   and runs only the commands themselves, not kd's own steps.
//! - The real `remote.sh` in temporary directories, with stand-ins for `sudo`
//!   and systemd.
//!
//! Only the children's environments are touched, never this process's.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

fn write_script(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A boat account in a directory: one file per boat, holding its label.
///
/// `exec` receives `exec --timeout 0 --json ID -- bash -c SCRIPT kd-boatpool
/// ACTION ARGS...`. It logs the action in `actions`, and every other call in
/// `calls`. For `run` it runs the command and reports as boat does.
///
/// Files in the account's directory change how it behaves:
///
/// - `who`: who is signed in. The boats belong to `me`, and are not found for
///   anyone else.
/// - `price`, `starts`: the price of a start, and how many there are in all.
/// - `deadline`: every boat's deadline, by default long past.
/// - `unlisted`: the listing fails. `omitted`: it leaves out all boats.
/// - `unclear`: `info` fails without saying that the boat is gone.
/// - `broken`: a new boat never becomes ready.
/// - `undeletable`: deleting fails.
/// - `failed`: the listing says that every boat has failed.
/// - `fail-ACTION`: that action fails with the status in the file or 125, and
///   with kd's message in the middle of its output.
/// - `slow-CALL`, `slow-ACTION`: that takes 5 seconds more.
/// - `emptied`: a sync says that it had to start from an empty tree.
/// - `cut`: `exec` ends without an exit frame, as when the connection is lost.
/// - `answer`: what the action `pull` prints.
const FAKE_BOAT: &str = r#"#!/bin/bash
A=$ACCOUNT
[ "$1" = exec ] || echo "$*" >>"$A/calls"
[ ! -e "$A/slow-$1" ] || sleep 5
who=$(cat "$A/who" 2>/dev/null || echo me)
listing() {
  [ ! -e "$A/unlisted" ] || { echo '{"error":"boat is down"}'; exit 1; }
  if [ -e "$A/omitted" ] || [ "$who" != me ]; then echo '{"sandboxes":[]}'; return; fi
  local sep= f
  printf '{"pageInfo":{"hasMore":false},"sandboxes":['
  for f in "$A"/boats/*; do
    [ -e "$f" ] || continue
    if [ -n "$1" ] && [ "$(cut -d' ' -f2 "$f")" != "$1" ]; then continue; fi
    state=idle
    [ ! -e "$A/failed" ] || state=error
    printf '%s{"id":"%s","name":"%s","state":"%s","type":"large","archiveAfter":"%s"}' \
      "$sep" "${f##*/}" "$(cut -d' ' -f1 "$f")" $state "$(cat "$A/deadline" 2>/dev/null || echo 2000-01-01T00:00:00Z)"
    sep=,
  done
  echo ']}'
}
case $1 in
  status) echo "{\"account\":{\"identifier\":\"$who\"}}" ;;
  limits)
    left=$(($(cat "$A/starts" 2>/dev/null || echo 9) - $(ls "$A/boats" | wc -l)))
    printf '{"canStart":true,"nextStartDollars":%s,"startWindowFull":null,"starts":{"minute":{"remaining":9},"hour":{"remaining":%s},"day":{"remaining":9}}}\n' \
      "$(cat "$A/price" 2>/dev/null || echo 0)" "$left"
    ;;
  new)
    # Long enough for another kd that did not wait its turn to ask as well.
    [ ! -e "$A/starts" ] || sleep 0.7
    while [ $# -gt 0 ]; do
      case $1 in --name) name=$2 ;; --label) label=$2 ;; esac
      shift
    done
    id=bx_${name##*-}$RANDOM
    echo "$name $label" >"$A/boats/$id"
    echo "a notice that is not JSON"
    echo "{\"event\":\"created\",\"id\":\"$id\"}"
    [ ! -e "$A/broken" ] || { echo '{"event":"error","error":"no machine"}'; exit 1; }
    echo "{\"event\":\"ready\",\"id\":\"$id\"}" ;;
  list) if [ "$2" = --label ]; then listing "$3"; else listing; fi ;;
  info)
    if [ -e "$A/unclear" ]; then echo '{"status":500}'; exit 1; fi
    if [ "$who" = me ] && [ -e "$A/boats/$2" ]; then
      echo '{"sandbox":{"id":"x","name":null,"state":"idle"}}'
    else
      echo '{"status":404}'; exit 1
    fi ;;
  delete) [ "$who" = me ] && [ ! -e "$A/undeletable" ] || exit 1; rm "$A/boats/$2" ;;
  extend) echo '{}' ;;
  scp) case $2 in *:*) cp "$A/transit" "$3" ;; *) cp "$2" "$A/transit" ;; esac ;;
  exec)
    shift 10
    echo "$1" >>"$A/actions"
    code=0
    [ ! -e "$A/slow-$1" ] || sleep 5
    if [ -e "$A/fail-$1" ]; then
      echo '{"type":"stderr","data":"some tool: no\nkd boatpool: no\n"}'
      code=$(cat "$A/fail-$1")
      code=${code:-125}
    elif [ "$1" = sync ]; then
      echo "fresh ${*: -1}" >>"$A/syncs"
      [ ! -e "$A/emptied" ] || echo '{"type":"stdout","data":"emptied\n"}'
    elif [ "$1" = pull ]; then
      printf '{"type":"stdout","data":"%s\\n"}\n' "$(cat "$A/answer")"
    elif [ "$1" = run ]; then
      echo "$3" >"$A/directory"
      shift 4
      out=$("$@" 2>/dev/null)
      code=$?
      [ -z "$out" ] || printf '{"type":"stdout","data":"%s\\n"}\n' "$out"
    fi
    [ ! -e "$A/cut" ] || exit 0
    echo "{\"type\":\"exit\",\"exitCode\":$code,\"signal\":null}" ;;
  *) echo "unexpected boat call: $*" >&2; exit 99 ;;
esac
"#;

struct World {
    dir: tempfile::TempDir,
    checkout: PathBuf,
}

impl World {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        for name in ["bin", "account/boats", "checkout/.kd"] {
            fs::create_dir_all(dir.path().join(name)).unwrap();
        }
        write_script(&dir.path().join("bin/boat"), FAKE_BOAT);
        let checkout = dir.path().join("checkout");
        let made = Command::new("git")
            .args(["init", "-q"])
            .arg(&checkout)
            .status();
        assert!(made.unwrap().success());
        Self { dir, checkout }
    }

    fn account(&self, name: &str) -> PathBuf {
        self.dir.path().join("account").join(name)
    }

    fn command(&self, args: &[&str]) -> Command {
        let path = std::env::var("PATH").unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_kd"));
        command
            .arg("boatpool")
            .args(args)
            .current_dir(&self.checkout)
            .env("PATH", format!("{}/bin:{path}", self.dir.path().display()))
            .env("ACCOUNT", self.dir.path().join("account"))
            .env("XDG_STATE_HOME", self.dir.path().join("state"));
        command
    }

    fn kd(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Start kd without waiting for it. Its output is a pipe.
    fn start(&self, args: &[&str]) -> Child {
        let mut command = self.command(args);
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        command.spawn().unwrap()
    }

    /// Change how the fake behaves; `None` removes the file.
    fn set(&self, name: &str, content: Option<&str>) {
        match content {
            Some(content) => fs::write(self.account(name), content).unwrap(),
            None => fs::remove_file(self.account(name)).unwrap(),
        }
    }

    /// The log `actions` or `calls` so far, which is then cleared.
    fn take_log(&self, name: &str) -> String {
        let log = fs::read_to_string(self.account(name)).unwrap_or_default();
        self.set(name, Some(""));
        log
    }

    fn status(&self, pool: &str) -> serde_json::Value {
        serde_json::from_str(&self.ok(&["status", "--pool", pool, "--json"])).unwrap()
    }

    /// Run kd, require success, and return its stdout.
    fn ok(&self, args: &[&str]) -> String {
        let output = self.kd(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    /// Run kd, require kd's own failure status, and return its stderr.
    fn fails(&self, args: &[&str]) -> String {
        let output = self.kd(args);
        assert_eq!(output.status.code(), Some(125), "{args:?}: {output:?}");
        String::from_utf8(output.stderr).unwrap()
    }

    fn open(&self, budget: &str) -> String {
        let id = self.ok(&["open", "--budget", budget]);
        id.trim().to_owned()
    }

    /// Take a lease, returning its id and its boats' names.
    fn lease(&self, pool: &str, extra: &[&str]) -> (String, Vec<String>) {
        let args = [
            &["lease", "--pool", pool, "--minutes", "10", "--json"],
            extra,
        ]
        .concat();
        let lease: serde_json::Value = serde_json::from_str(&self.ok(&args)).unwrap();
        let text = |value: &serde_json::Value| value.as_str().unwrap().to_owned();
        let boats = lease["boats"].as_array().unwrap();
        let names = boats.iter().map(|boat| text(&boat["name"])).collect();
        (text(&lease["lease"]), names)
    }

    fn boats(&self) -> usize {
        fs::read_dir(self.account("boats")).unwrap().count()
    }
}

/// Wait for `done`, which must come true soon.
fn wait_until(what: &str, done: impl Fn() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(started.elapsed() < Duration::from_secs(30), "no {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The whole life of a pool: nothing starts before a lease, a released boat
/// is used again instead of paying for another start, and closing leaves
/// nothing behind, neither boats nor records.
#[test]
fn a_pool_reuses_its_boats_and_closes_without_a_trace() {
    let world = World::new();
    let pool = world.open("2");
    assert_eq!(world.boats(), 0);
    let (lease, first) = world.lease(&pool, &[]);
    assert_eq!(world.boats(), 1);

    let out = world.dir.path().join("out");
    let run = ["exec", "--lease", &lease, "--out", out.to_str().unwrap()];
    let output = world.kd(&[&run[..], &["--", "sh", "-c", "echo hello; exit 7"]].concat());
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    assert_eq!(output.stdout, b"hello\n");
    assert_eq!(fs::read(out.join("console.log")).unwrap(), b"hello\n");
    let summary = fs::read_to_string(out.join("summary.txt")).unwrap();
    assert!(summary.contains("status: 7"), "{summary}");
    let actions = fs::read_to_string(world.account("actions")).unwrap();
    assert_eq!(actions, "prepare\nsync\nrun\n");

    let refused = world.fails(&["close", "--pool", &pool]);
    assert!(refused.contains(&lease), "{refused}");
    world.ok(&["release", "--lease", &lease]);
    let (lease, second) = world.lease(&pool, &[]);
    assert_eq!(first, second);
    world.ok(&["release", "--lease", &lease]);
    world.ok(&["close", "--pool", &pool]);
    assert_eq!(world.boats(), 0);
    assert_eq!(world.ok(&["list"]), "");
}

/// The user's number is a hard limit, and paid starts are never made.
#[test]
fn neither_the_budget_nor_the_free_starts_are_exceeded() {
    let world = World::new();
    let pool = world.open("2");
    let lease = ["lease", "--pool", &pool, "--minutes", "10", "--count", "3"];
    world.fails(&lease);
    assert!(world.boats() <= 2);
    let (_, boats) = world.lease(&pool, &["--count", "3", "--at-least", "1"]);
    assert_eq!(boats.len(), 2);
    let full = world.fails(&["lease", "--pool", &pool, "--minutes", "10"]);
    assert!(full.contains("budget of 2"), "{full}");
    assert_eq!(world.boats(), 2);

    fs::write(world.account("price"), "0.03").unwrap();
    let other = world.open("1");
    let paid = world.fails(&["lease", "--pool", &other, "--minutes", "10"]);
    assert!(paid.contains("does not make paid ones"), "{paid}");
    assert_eq!(world.boats(), 2);
}

/// Free starts are shared by the whole account. Two pools that ask at the
/// same time must not both take the last one, since the second is paid for.
#[test]
fn two_pools_cannot_both_take_the_last_free_start() {
    let world = World::new();
    world.set("starts", Some("1"));
    let pools = [world.open("1"), world.open("1")];
    let leases = pools
        .each_ref()
        .map(|pool| world.start(&["lease", "--pool", pool, "--minutes", "10"]));
    let won = leases.map(|lease| lease.wait_with_output().unwrap().status.success());
    assert_eq!(won.iter().filter(|won| **won).count(), 1);
    assert_eq!(world.boats(), 1);
}

/// A boat that was created but never became ready bills like any other. It is
/// deleted at once. If that fails, it must stay on record, never be handed
/// out, and be deleted by the next lease, whose budget it would use up.
#[test]
fn a_boat_that_never_became_ready_is_deleted() {
    let world = World::new();
    let pool = world.open("1");
    world.set("broken", Some(""));
    let lease = ["lease", "--pool", &pool, "--minutes", "10"];
    let error = world.fails(&lease);
    assert!(error.contains("no machine"), "{error}");
    assert_eq!(world.boats(), 0);

    world.set("undeletable", Some(""));
    world.fails(&lease);
    assert_eq!(world.boats(), 1);
    assert_eq!(world.status(&pool)["boats"][0]["usable"], false);
    world.set("broken", None);
    world.fails(&lease);
    world.set("undeletable", None);
    world.lease(&pool, &[]);
    assert_eq!(world.boats(), 1);
}

/// A boat that cannot be prepared would otherwise be every later lease's
/// first choice, and fail each of them.
#[test]
fn a_boat_that_cannot_be_prepared_is_replaced() {
    let world = World::new();
    let pool = world.open("1");
    world.set("fail-prepare", Some(""));
    world.fails(&["lease", "--pool", &pool, "--minutes", "10"]);
    assert_eq!(world.boats(), 0);
    world.set("fail-prepare", None);
    world.lease(&pool, &[]);
}

/// kd can die between starting a boat and recording it. Only the label says
/// whose it is then. Such a boat bills and uses up the budget, so a lease and
/// a close must both find and delete it, while boats with another label are
/// none of kd's business.
#[test]
fn boats_known_only_by_their_label_are_deleted() {
    let world = World::new();
    let pool = world.open("1");
    let stray = "boats/bx_stray";
    let label = format!("boatpool-{pool}-1 kd-boatpool={pool}");
    world.set("boats/bx_other", Some("boatpool-x-1 kd-boatpool=x"));

    world.set(stray, Some(&label));
    let (lease, _) = world.lease(&pool, &[]);
    assert!(!world.account(stray).exists());
    world.ok(&["release", "--lease", &lease]);

    world.set(stray, Some(&label));
    world.ok(&["close", "--pool", &pool]);
    assert_eq!(world.boats(), 1);
    assert!(world.account("boats/bx_other").exists());
}

/// Under another login boat says "not found" about every boat of the pool. To
/// believe it would mean forgetting boats that go on billing.
#[test]
fn another_boat_login_does_not_make_kd_forget_boats() {
    let world = World::new();
    let pool = world.open("2");
    let (lease, _) = world.lease(&pool, &[]);
    world.set("who", Some("someone-else"));
    assert_eq!(world.status(&pool)["boats"].as_array().unwrap().len(), 1);
    let error = world.fails(&["lease", "--pool", &pool, "--minutes", "10"]);
    assert!(error.contains("another account"), "{error}");
    world.fails(&["close", "--pool", &pool, "--force"]);
    world.set("who", None);
    world.ok(&["release", "--lease", &lease]);
    world.ok(&["close", "--pool", &pool]);
    assert_eq!(world.boats(), 0);
}

/// Absence from the listing proves nothing (it is one page), and neither does
/// a failing `info`. Such a boat must stay on record without being used.
#[test]
fn a_boat_in_an_unclear_state_is_kept_but_not_used() {
    let world = World::new();
    let pool = world.open("1");
    let (lease, _) = world.lease(&pool, &[]);
    world.ok(&["release", "--lease", &lease]);
    world.set("omitted", Some(""));
    world.set("unclear", Some(""));
    world.fails(&["lease", "--pool", &pool, "--minutes", "10"]);
    assert_eq!(world.status(&pool)["boats"].as_array().unwrap().len(), 1);
    world.set("unclear", None);
    world.lease(&pool, &[]);
}

/// A close that cannot list boats must still delete the ones on record, and
/// keep the pool so that it can be asked again about others.
#[test]
fn a_close_without_a_listing_still_deletes_the_recorded_boats() {
    let world = World::new();
    let pool = world.open("1");
    let (lease, _) = world.lease(&pool, &[]);
    world.set("unlisted", Some(""));
    let list = world.ok(&["list"]);
    assert!(list.contains(&lease), "an agent that lost its ids: {list}");
    world.fails(&["close", "--pool", &pool, "--force"]);
    assert_eq!(world.boats(), 0);
    world.set("unlisted", None);
    world.ok(&["close", "--pool", &pool, "--force"]);
    assert_eq!(world.ok(&["list"]), "");
}

/// A boat whose creation failed on boat's side keeps its slot in the budget
/// until someone deletes it, and nobody else will.
#[test]
fn a_boat_that_boat_gave_up_on_is_replaced() {
    let world = World::new();
    let pool = world.open("1");
    let (lease, _) = world.lease(&pool, &[]);
    world.ok(&["release", "--lease", &lease]);
    world.set("failed", Some(""));
    world.ok(&["budget", "--pool", &pool, "1"]);
    assert_eq!(world.boats(), 0);
}

/// The next lease can reuse the name of a boat that is gone, but only once
/// the kd that still winds up a command there has let go of it.
#[test]
fn the_name_of_a_vanished_boat_in_use_is_not_reused() {
    let world = World::new();
    let pool = world.open("1");
    let (lease, first) = world.lease(&pool, &[]);
    let started = world.dir.path().join("started");
    let command = format!("touch {}; exec sleep 5", started.display());
    let exec = ["exec", "--lease", &lease, "--no-sync", "--"];
    let mut kd = world.start(&[&exec[..], &["sh", "-c", &command]].concat());
    wait_until("command", || started.exists());
    fs::remove_dir_all(world.account("boats")).unwrap();
    fs::create_dir(world.account("boats")).unwrap();
    let (_, second) = world.lease(&pool, &[]);
    assert_ne!(first, second);
    kd.kill().unwrap();
    kd.wait().unwrap();
}

/// Boat deletes a boat at its deadline even in the middle of a command. So
/// the deadline has to be pushed out, and a later one never pulled in: boat
/// sets whatever it is told.
#[test]
fn a_deadline_is_only_ever_pushed_out() {
    let world = World::new();
    let pool = world.open("1");
    let (lease, _) = world.lease(&pool, &[]);
    let renew = ["renew", "--lease", &lease, "--minutes", "240"];
    world.take_log("calls");
    world.ok(&renew);
    let calls = world.take_log("calls");
    assert!(calls.contains("--ttl 16200 "), "{calls}");
    world.ok(&["exec", "--lease", &lease, "--no-sync", "--", "true"]);
    let calls = world.take_log("calls");
    assert!(calls.contains("--ttl 10800 "), "{calls}");

    world.set("deadline", Some("2999-01-01T00:00:00Z"));
    world.ok(&renew);
    let calls = world.take_log("calls");
    assert!(!calls.contains("extend"), "{calls}");
}

/// Lowering the budget is how a user takes boats back, so it must delete
/// free ones at once, and never one that is leased.
#[test]
fn a_lower_budget_deletes_free_boats_only() {
    let world = World::new();
    let pool = world.open("3");
    let (first, _) = world.lease(&pool, &["--count", "2"]);
    let (_, kept) = world.lease(&pool, &[]);
    world.ok(&["release", "--lease", &first]);
    world.ok(&["budget", "--pool", &pool, "1"]);
    let status = world.status(&pool);
    assert_eq!(status["boats"].as_array().unwrap().len(), 1);
    assert_eq!(status["boats"][0]["name"], kept[0].as_str());
    assert_eq!(world.boats(), 1);
}

/// Work that changes the system leaves a boat nobody else can trust.
#[test]
fn a_disposable_lease_deletes_its_boats() {
    let world = World::new();
    let pool = world.open("1");
    let (lease, _) = world.lease(&pool, &["--disposable"]);
    world.ok(&["release", "--lease", &lease]);
    assert_eq!(world.boats(), 0);
}

/// If boat does not confirm a deletion, forgetting the boat would leave it
/// billing unseen. The pool must stay, say so, and be closable later.
#[test]
fn an_unconfirmed_deletion_keeps_the_pool() {
    let world = World::new();
    let pool = world.open("1");
    let (lease, _) = world.lease(&pool, &[]);
    world.ok(&["release", "--lease", &lease]);
    fs::write(world.account("undeletable"), "").unwrap();
    let error = world.fails(&["close", "--pool", &pool]);
    assert!(error.contains("STILL PRESENT"), "{error}");
    fs::remove_file(world.account("undeletable")).unwrap();
    world.ok(&["close", "--pool", &pool]);
    assert_eq!(world.boats(), 0);
}

/// Losing contact says nothing about the command, which may even go on
/// running. It must not look like success, and kd must try to stop it. The
/// boat keeps its build output for the next command.
#[test]
fn a_command_whose_end_is_unknown_fails_and_is_stopped() {
    let world = World::new();
    let pool = world.open("1");
    let (lease, _) = world.lease(&pool, &[]);
    world.set("cut", Some(""));
    world.take_log("actions");
    let out = world.dir.path().join("out");
    let error = world.fails(&[
        "exec",
        "--lease",
        &lease,
        "--no-sync",
        "--out",
        out.to_str().unwrap(),
        "--",
        "true",
    ]);
    assert!(error.contains("lost contact"), "{error}");
    let summary = fs::read_to_string(out.join("summary.txt")).unwrap();
    assert!(summary.contains("status: unknown"), "{summary}");
    assert_eq!(world.take_log("actions"), "run\nstop\n");
    assert_eq!(world.boats(), 1);
}

/// A harness that gives up on kd signals only kd. The command on the boat
/// must end too, and the boat must be free for the next one.
#[test]
fn a_signal_to_kd_stops_the_command_on_the_boat() {
    let world = World::new();
    let pool = world.open("1");
    let (lease, _) = world.lease(&pool, &[]);
    let started = world.dir.path().join("started");
    let command = format!("touch {}; exec sleep 5", started.display());
    let exec = ["exec", "--lease", &lease, "--no-sync", "--"];
    world.take_log("actions");
    let kd = world.start(&[&exec[..], &["sh", "-c", &command]].concat());
    wait_until("command", || started.exists());

    let busy = world.fails(&[&exec[..], &["true"]].concat());
    assert!(busy.contains("busy"), "{busy}");
    let refused = world.fails(&["close", "--pool", &pool]);
    assert!(refused.contains("running a command"), "{refused}");

    let pid = kd.id().to_string();
    assert!(Command::new("kill").arg(&pid).status().unwrap().success());
    let output = kd.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(128 + 15), "{output:?}");
    assert_eq!(world.take_log("actions"), "run\nstop\n");
    world.ok(&[&exec[..], &["true"]].concat());
}

/// `timeout` signals kd and then its whole process group. The repeat must
/// not end kd before it has stopped the command.
#[test]
fn a_repeated_signal_still_stops_the_command() {
    let world = World::new();
    let pool = world.open("1");
    let (lease, _) = world.lease(&pool, &[]);
    let started = world.dir.path().join("started");
    let command = format!("touch {}; exec sleep 5", started.display());
    let exec = ["exec", "--lease", &lease, "--no-sync", "--"];
    world.take_log("actions");
    let kd = world.start(&[&exec[..], &["sh", "-c", &command]].concat());
    wait_until("command", || started.exists());
    let pid = kd.id().to_string();
    for _ in 0..5 {
        Command::new("kill").arg(&pid).status().unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(kd.wait_with_output().unwrap().status.code(), Some(143));
    assert_eq!(world.take_log("actions"), "run\nstop\n");
}

/// Told to stop during one of its own steps, kd must not go on to the next.
/// Between steps nothing on the boat needs stopping, so it must simply end.
/// Neither says anything about the boat, which is kept.
#[test]
fn a_signal_during_kds_own_steps_ends_kd_and_keeps_the_boat() {
    let world = World::new();
    let pool = world.open("1");
    let (lease, _) = world.lease(&pool, &[]);
    let stop = |args: &[&str], slow: &str, seen: &dyn Fn() -> bool| {
        world.take_log("actions");
        world.take_log("calls");
        world.set(&format!("slow-{slow}"), Some(""));
        let mut kd = world.start(args);
        wait_until(slow, seen);
        let pid = kd.id().to_string();
        Command::new("kill").arg(&pid).status().unwrap();
        let status = kd.wait().unwrap();
        world.set(&format!("slow-{slow}"), None);
        assert_eq!(world.boats(), 1);
        status
    };
    let log = |name: &str, word: &str| {
        let log = fs::read_to_string(world.account(name)).unwrap_or_default();
        log.lines().any(|line| line.starts_with(word))
    };
    let exec = ["exec", "--lease", &lease, "--", "true"];
    let status = stop(&exec, "sync", &|| log("actions", "sync"));
    assert_eq!(status.code(), Some(143));
    assert_eq!(world.take_log("actions"), "sync\n");

    let status = stop(&exec, "scp", &|| log("calls", "scp"));
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&status),
        Some(15)
    );

    world.ok(&["release", "--lease", &lease]);
    let again = ["lease", "--pool", &pool, "--minutes", "10"];
    let status = stop(&again, "prepare", &|| log("actions", "prepare"));
    assert_eq!(status.code(), Some(143));
}

/// Losing the connection says nothing about the boat, whose tree can hold an
/// hour of building.
#[test]
fn a_lost_connection_during_a_lease_keeps_the_boat() {
    let world = World::new();
    let pool = world.open("1");
    let (lease, _) = world.lease(&pool, &[]);
    world.ok(&["release", "--lease", &lease]);
    world.set("cut", Some(""));
    let error = world.fails(&["lease", "--pool", &pool, "--minutes", "10"]);
    assert!(error.contains("lost contact"), "{error}");
    assert_eq!(world.boats(), 1);
}

/// A kd that is killed outright cannot clean up. Its locks must go with it.
#[test]
fn a_killed_kd_leaves_no_lock_behind() {
    let world = World::new();
    let pool = world.open("1");
    let (lease, _) = world.lease(&pool, &[]);
    let started = world.dir.path().join("started");
    let command = format!("touch {}; exec sleep 5", started.display());
    let exec = ["exec", "--lease", &lease, "--no-sync", "--"];
    let mut kd = world.start(&[&exec[..], &["sh", "-c", &command]].concat());
    wait_until("command", || started.exists());
    kd.kill().unwrap();
    kd.wait().unwrap();
    world.ok(&[&exec[..], &["true"]].concat());
}

/// `kd ... 2>&1 | head` closes our output early. The command must still run
/// to its end and report its status, whatever kd itself has to say meanwhile.
#[test]
fn closed_output_does_not_end_the_command() {
    let world = World::new();
    let pool = world.open("1");
    let (lease, _) = world.lease(&pool, &[]);
    let status = |command: &[&str]| {
        let mut kd = world.start(&[&["exec", "--lease", &lease, "--"], command].concat());
        drop(kd.stdout.take());
        drop(kd.stderr.take());
        kd.wait().unwrap().code()
    };
    assert_eq!(status(&["sh", "-c", "sleep 0.3; echo x; exit 7"]), Some(7));
    world.set("fail-sync", Some(""));
    assert_eq!(status(&["true"]), Some(125));
}

/// The same for a lease: it is taken by the time its id is printed.
#[test]
fn a_lease_survives_closed_output() {
    let world = World::new();
    let pool = world.open("1");
    let mut kd = world.start(&["lease", "--pool", &pool, "--minutes", "10"]);
    drop(kd.stdout.take());
    assert!(kd.wait().unwrap().success());
    assert_eq!(world.status(&pool)["leases"].as_array().unwrap().len(), 1);
}

/// If the sync or the setup fails, running the command anyway would test
/// something else than the working copy.
#[test]
fn a_failed_step_keeps_the_command_from_running() {
    let world = World::new();
    let pool = world.open("1");
    let (lease, _) = world.lease(&pool, &[]);
    fs::write(
        world.checkout.join(".kd/boatpool.toml"),
        "packages = ['file']",
    )
    .unwrap();
    for (step, actions) in [("sync", "sync\n"), ("packages", "sync\npackages\n")] {
        world.take_log("actions");
        world.set(&format!("fail-{step}"), Some(""));
        world.fails(&["exec", "--lease", &lease, "--", "true"]);
        world.set(&format!("fail-{step}"), None);
        assert_eq!(world.take_log("actions"), actions);
    }

    // The boat can also refuse to start the command. That must not read like
    // a command that ended with 125.
    for status in ["125", "75"] {
        let out = world.dir.path().join(status);
        world.set("fail-run", Some(status));
        let exec = ["exec", "--lease", &lease, "--no-sync", "--out"];
        world.fails(&[&exec[..], &[out.to_str().unwrap(), "--", "true"]].concat());
        let summary = fs::read_to_string(out.join("summary.txt")).unwrap();
        assert!(summary.contains("status: kd failed"), "{summary}");
    }
}

/// Ending kd takes a step on the boat, which can hang. A user who asks a
/// second time must get out at once.
#[test]
fn a_second_signal_ends_kd_at_once() {
    let world = World::new();
    let pool = world.open("1");
    let (lease, _) = world.lease(&pool, &[]);
    world.set("slow-stop", Some(""));
    let started = world.dir.path().join("started");
    let command = format!("touch {}; exec sleep 5", started.display());
    let exec = ["exec", "--lease", &lease, "--no-sync", "--"];
    world.take_log("actions");
    let mut kd = world.start(&[&exec[..], &["sh", "-c", &command]].concat());
    wait_until("command", || started.exists());
    let pid = kd.id().to_string();
    let signal = || Command::new("kill").arg(&pid).status().unwrap();
    signal();
    wait_until("stop", || {
        let actions = fs::read_to_string(world.account("actions")).unwrap();
        actions.contains("stop")
    });
    // Longer than the time in which repeats count as the same signal.
    std::thread::sleep(Duration::from_millis(1200));
    assert!(kd.try_wait().unwrap().is_none(), "the stop did not hang");
    signal();
    let status = kd.wait().unwrap();
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&status),
        Some(15)
    );
}

/// The command runs where the user is, not at the top of the checkout.
#[test]
fn a_command_runs_in_the_callers_directory() {
    let world = World::new();
    let pool = world.open("1");
    let (lease, _) = world.lease(&pool, &[]);
    let below = world.checkout.join("some/where");
    fs::create_dir_all(&below).unwrap();
    let mut kd = world.command(&["exec", "--lease", &lease, "--", "true"]);
    assert!(kd.current_dir(&below).output().unwrap().status.success());
    let directory = fs::read_to_string(world.account("directory")).unwrap();
    assert_eq!(Path::new(directory.trim()), below.canonicalize().unwrap());
}

/// jj warns about files it leaves out, such as large ones. They are missing
/// on the boat, so the user has to see that.
#[test]
fn jjs_warnings_reach_the_user() {
    let world = World::new();
    fs::create_dir(world.checkout.join(".jj")).unwrap();
    write_script(
        &world.dir.path().join("bin/jj"),
        "#!/bin/sh\n[ \"$1\" != file ] || echo 'Warning: refused big.bin' >&2\n",
    );
    let pool = world.open("1");
    let (lease, _) = world.lease(&pool, &[]);
    let output = world.kd(&["exec", "--lease", &lease, "--", "true"]);
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("refused big.bin"), "{error}");
}

/// Setup takes minutes, so it runs once. But a script may build things in the
/// tree, so an emptied tree needs it again, while the packages are still
/// there. Its output must not mix with the command's.
#[test]
fn setup_runs_once_per_boat_and_again_in_an_emptied_tree() {
    let world = World::new();
    let pool = world.open("1");
    let (lease, _) = world.lease(&pool, &[]);
    fs::write(
        world.checkout.join(".kd/boatpool.toml"),
        "packages = ['file']\nsetup = 'setup.sh'",
    )
    .unwrap();
    fs::write(world.checkout.join("setup.sh"), "echo from setup").unwrap();
    let exec = |extra: &[&str]| {
        world.take_log("actions");
        let command = ["--env", "WORD=hi there", "--", "sh", "-c", "echo $WORD"];
        let output = world.ok(&[&["exec", "--lease", &lease], extra, &command].concat());
        assert_eq!(output, "hi there\n");
        world.take_log("actions")
    };
    assert_eq!(exec(&[]), "sync\npackages\nrun\nrun\n");
    assert_eq!(exec(&[]), "sync\nrun\n");
    world.take_log("syncs");
    assert_eq!(exec(&["--fresh"]), "sync\nrun\nrun\n");
    assert_eq!(exec(&[]), "sync\nrun\n");
    assert_eq!(world.take_log("syncs"), "fresh 1\nfresh 0\n");
    // Someone deleted the tree on the boat, which only the boat knows.
    world.set("emptied", Some(""));
    assert_eq!(exec(&[]), "sync\nrun\nrun\n");
    world.set("emptied", None);
    // A sync that failed may have emptied it without saying so.
    world.set("fail-sync", Some(""));
    world.fails(&["exec", "--lease", &lease, "--", "true"]);
    world.set("fail-sync", None);
    assert_eq!(exec(&[]), "sync\nrun\nrun\n");
    fs::write(world.checkout.join("setup.sh"), "exit 1").unwrap();
    world.fails(&["exec", "--lease", &lease, "--", "true"]);
    fs::write(world.checkout.join("setup.sh"), "echo from setup").unwrap();
    assert_eq!(exec(&[]), "sync\nrun\nrun\n");
}

/// The first sync empties the tree, so a file pushed into it before would
/// vanish without a word.
#[test]
fn copies_need_the_tree_they_go_into() {
    let world = World::new();
    let pool = world.open("1");
    let (lease, _) = world.lease(&pool, &[]);
    let local = world.dir.path().join("data");
    fs::write(&local, "content").unwrap();
    let push = ["push", "--lease", &lease, local.to_str().unwrap()];
    let refused = world.fails(&[&push[..], &["data"]].concat());
    assert!(refused.contains("exec"), "{refused}");
    world.ok(&[&push[..], &["/home/user/data"]].concat());
    world.ok(&["exec", "--lease", &lease, "--", "true"]);
    world.ok(&[&push[..], &["data"]].concat());

    // The fake hands back the archive just pushed.
    world.set("answer", Some("file"));
    let back = world.dir.path().join("back");
    let pull = ["pull", "--lease", &lease, "data", back.to_str().unwrap()];
    world.ok(&pull);
    assert_eq!(fs::read_to_string(&back).unwrap(), "content");
    let error = world.fails(&pull);
    assert!(error.contains("already exists"), "{error}");
}

/// A script written for another epoch must fail before anything happens. The
/// guide and the epoch itself need no pool, boat login or home directory.
#[test]
fn the_epoch_is_checked_before_anything_else() {
    let world = World::new();
    let error = world.fails(&["open", "--budget", "1", "--epoch", "9999"]);
    assert!(error.contains("kd cargo scode update"), "{error}");
    assert_eq!(world.ok(&["list"]), "");

    for (args, expected) in [
        (vec!["instructions"], include_str!("../docs/boatpool.md")),
        (vec!["epoch"], "1 1\n"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_kd"))
            .arg("boatpool")
            .args(args)
            .env_clear()
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
    }
}

// ── remote.sh ────────────────────────────────────────────────────────────

/// The script only ever runs on a boat, which is Ubuntu, and uses GNU tools
/// that a Mac lacks.
#[cfg(target_os = "linux")]
mod remote {
    use super::*;

    /// A boat's file system in a directory, with `remote.sh` running for real.
    struct Boat {
        dir: tempfile::TempDir,
    }

    impl Boat {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            for name in ["bin", "home/.kd-boatpool"] {
                fs::create_dir_all(dir.path().join(name)).unwrap();
            }
            let bin = dir.path().join("bin");
            write_script(&bin.join("sudo"), "#!/bin/sh\nshift\nexec \"$@\"\n");
            // `prepare` removes every container it can see, and `packages`
            // installs. Without these they would reach the real ones of the
            // machine that runs the tests.
            write_script(&bin.join("apt-get"), "#!/bin/sh\n");
            for tool in ["docker", "podman"] {
                write_script(
                    &bin.join(tool),
                    "#!/bin/sh\necho \"${0##*/} $*\" >>\"$KD_BOATPOOL_HOME/containers\"\n\
                     [ \"$1\" != ps ] || echo old\n",
                );
            }
            write_script(
                &bin.join("systemctl"),
                "#!/bin/sh\necho \"$2 $3\" >>\"$KD_BOATPOOL_HOME/systemctl\"\n",
            );
            // Drops the options and runs the command, as a scope would.
            write_script(
                &bin.join("systemd-run"),
                "#!/bin/sh\nwhile [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\n",
            );
            Self { dir }
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn command(&self, args: &[&str]) -> Command {
            let path = std::env::var("PATH").unwrap();
            let mut command = Command::new("bash");
            command
                .arg(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/src/cmd/boatpool/remote.sh"
                ))
                .args(args)
                .env("PATH", format!("{}:{path}", self.path("bin").display()))
                .env("KD_BOATPOOL_HOME", self.path("home"));
            command
        }

        fn run(&self, args: &[&str]) -> Output {
            self.command(args).output().unwrap()
        }

        /// Where the tests put an upload, for the actions that take one.
        fn archive(&self) -> String {
            let path = self.path("home/.kd-boatpool/in-1.tar.gz");
            path.to_str().unwrap().to_owned()
        }

        /// Upload `files` (name, content), sync them into `tree`, and return what
        /// the script says.
        fn sync(&self, tree: &Path, fresh: &str, files: &[(&str, &str)]) -> String {
            let source = tempfile::tempdir().unwrap();
            for (name, content) in files {
                let path = source.path().join(name);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, content).unwrap();
            }
            let names = files.iter().map(|(name, _)| name);
            let packed = Command::new("tar")
                .arg("-czf")
                .arg(self.archive())
                .arg("-C")
                .arg(source.path())
                .args(names)
                .status();
            assert!(packed.unwrap().success());
            let archive = self.archive();
            let output = self.run(&[
                "sync",
                "call",
                &archive,
                tree.to_str().unwrap(),
                "rev1",
                fresh,
            ]);
            assert!(output.status.success(), "{output:?}");
            String::from_utf8(output.stdout).unwrap()
        }
    }

    /// The value of a warm tree rests on what a sync keeps and what it replaces,
    /// and mistakes are silent: a build against a file that no longer exists, or
    /// a cold build because the output or the file times were lost.
    #[test]
    fn a_sync_replaces_the_source_and_keeps_everything_else() {
        let boat = Boat::new();
        let tree = boat.path("work/repo");
        let read = |name: &str| fs::read_to_string(tree.join(name)).unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        let age = |name: &str| {
            let file = fs::File::options().write(true).open(tree.join(name));
            file.unwrap().set_modified(old).unwrap();
        };
        let modified = |name: &str| tree.join(name).metadata().unwrap().modified().unwrap();

        let said = boat.sync(
            &tree,
            "0",
            &[
                ("same", "same"),
                ("changed", "before"),
                ("removed/deep/file", "x"),
                ("mixed/source", "x"),
                ("becomes-dir", "x"),
                ("replaced", "x"),
                ("odd\nname", "x"),
            ],
        );
        assert_eq!(said, "emptied\n");
        for name in ["same", "changed"] {
            age(name);
        }
        // A command replaced a shipped file with a directory.
        fs::remove_file(tree.join("replaced")).unwrap();
        fs::create_dir(tree.join("replaced")).unwrap();
        fs::write(tree.join("replaced/output"), "built").unwrap();
        fs::create_dir(tree.join("build")).unwrap();
        fs::write(tree.join("build/output"), "built").unwrap();
        fs::write(tree.join("mixed/output"), "built").unwrap();

        let said = boat.sync(
            &tree,
            "0",
            &[
                ("same", "same"),
                ("changed", "after"),
                ("becomes-dir/file", "x"),
            ],
        );
        assert_eq!(said, "");
        assert_eq!(read("replaced/output"), "built");
        assert_eq!(read("changed"), "after");
        assert!(modified("changed") > old, "a changed file must look new");
        assert_eq!(modified("same"), old, "an unchanged file keeps its time");
        assert!(!tree.join("removed").exists());
        assert!(!tree.join("odd\nname").exists());
        assert!(!tree.join("mixed/source").exists());
        assert_eq!(read("mixed/output"), "built");
        assert_eq!(read("build/output"), "built");
        assert_eq!(read("becomes-dir/file"), "x");

        let git = |args: &[&str]| {
            let output = Command::new("git").arg("-C").arg(&tree).args(args).output();
            String::from_utf8(output.unwrap().stdout).unwrap()
        };
        assert_eq!(git(&["ls-files"]), "becomes-dir/file\nchanged\nsame\n");
        assert_eq!(git(&["log", "--format=%s"]), "kd boatpool sync of rev1\n");

        boat.sync(&tree, "1", &[("same", "same")]);
        assert!(!tree.join("build").exists(), "--fresh empties the tree");
    }

    /// A boat holds one tree. Another checkout's must be gone, not left to fill
    /// the disk.
    #[test]
    fn syncing_another_checkout_removes_the_first() {
        let boat = Boat::new();
        let (first, second) = (boat.path("work/first"), boat.path("work/second"));
        boat.sync(&first, "0", &[("a", "x")]);
        boat.sync(&second, "0", &[("b", "x")]);
        assert!(!first.exists());
        assert!(!second.join("a").exists());
        assert!(second.join("b").exists());
    }

    /// The script removes the tree as root, so it must refuse a path that could
    /// name anything but a checkout, whatever kd passed it.
    #[test]
    fn a_sync_refuses_dangerous_paths() {
        let boat = Boat::new();
        let home = boat.path("home");
        let above = boat.path("");
        fs::write(home.join("precious"), "x").unwrap();
        let below = home.join("x");
        for path in [
            "/",
            "/etc",
            "relative/path",
            "/a/../etc",
            "/a b/c",
            home.to_str().unwrap(),
            below.to_str().unwrap(),
            above.to_str().unwrap().trim_end_matches('/'),
        ] {
            let output = boat.run(&["sync", "call", "none", path, "rev", "1"]);
            assert_eq!(output.status.code(), Some(125), "{path}");
            assert!(home.join("precious").exists(), "{path}");
        }
    }

    /// `exec` promises 125 for kd's failures and the command's own status
    /// otherwise, including the shell's 127 for a command that does not exist.
    #[test]
    fn a_run_tells_its_own_failures_from_the_commands() {
        let boat = Boat::new();
        let run = |directory: &str, command: &[&str]| {
            let args = [&["run", "call", directory, "0"], command].concat();
            boat.run(&args).status.code().unwrap()
        };
        assert_eq!(run("/", &["sh", "-c", "exit 3"]), 3);
        assert_eq!(run("/", &["no-such-command"]), 127);
        assert_eq!(run("/no-such-directory", &["true"]), 125);
        assert_eq!(run("/", &["test", "a b", "=", "a b"]), 0);
    }

    /// Whatever a kd that died left running must be gone before anything else
    /// touches the boat, whichever action comes next.
    #[test]
    fn every_action_first_stops_what_is_left_running() {
        let boat = Boat::new();
        let log = boat.path("home/systemctl");
        let archive = boat.archive();
        let tree = boat.path("work/repo");
        let tree = tree.to_str().unwrap();
        for action in [
            vec!["stop", "call"],
            vec!["prepare", "call"],
            vec!["packages", "call"],
            vec!["sync", "call", &archive, tree, "rev", "1"],
            vec!["run", "call", "/", "0", "true"],
            vec!["push", "call", &archive, tree],
            vec!["pull", "call", &archive, tree],
        ] {
            fs::write(&log, "").unwrap();
            boat.run(&action);
            let calls = fs::read_to_string(&log).unwrap();
            assert!(
                calls.starts_with("stop kd-boatpool-*.scope\n"),
                "{action:?}: {calls}"
            );
        }
    }

    /// Containers do not live in our scopes, so a new lease has to remove an
    /// earlier one's by itself. Exactly the stand-ins must be asked: this is
    /// also what shows that the tests cannot touch real containers.
    #[test]
    fn preparing_removes_old_containers() {
        let boat = Boat::new();
        assert!(boat.run(&["prepare", "call"]).status.success());
        let calls = fs::read_to_string(boat.path("home/containers")).unwrap();
        assert_eq!(
            calls,
            "docker ps -aq\ndocker rm -f old\npodman ps -aq\npodman rm -f old\n"
        );
    }

    /// Actions take turns, because an earlier one can outlive its kd. The command
    /// itself must not hold the turn, or nothing could ever stop it.
    #[test]
    fn a_running_command_does_not_hold_up_the_next_action() {
        let boat = Boat::new();
        let started = boat.path("started");
        let command = format!("touch {}; exec sleep 60", started.display());
        let mut running = boat
            .command(&["run", "first", "/", "0", "sh", "-c", &command])
            .spawn()
            .unwrap();
        wait_until("command", || started.exists());
        let stopped = boat.run(&["stop", "second"]);
        running.kill().unwrap();
        running.wait().unwrap();
        assert!(stopped.status.success(), "{stopped:?}");

        let lock = fs::File::open(boat.path("home/.kd-boatpool/lock")).unwrap();
        lock.lock().unwrap();
        let mut waiting = boat.command(&["prepare", "third"]).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert!(waiting.try_wait().unwrap().is_none(), "it did not wait");
        lock.unlock().unwrap();
        assert!(waiting.wait().unwrap().success());
    }

    /// Several calls of kds that died can be waiting when a new one comes,
    /// and the lock lets any of them go first. An old sync would put an old
    /// tree under the new command, so only the latest call may act.
    #[test]
    fn only_the_latest_call_acts() {
        let boat = Boat::new();
        let turn = || fs::read_to_string(boat.path("home/.kd-boatpool/turn")).unwrap_or_default();
        let lock = fs::File::create(boat.path("home/.kd-boatpool/lock")).unwrap();
        lock.lock().unwrap();
        let mut calls = ["old", "new"].map(|call| {
            let child = boat.command(&["prepare", call]).spawn().unwrap();
            wait_until("turn", || turn().trim() == call);
            child
        });
        lock.unlock().unwrap();
        assert_eq!(calls[0].wait().unwrap().code(), Some(75));
        assert_eq!(calls[1].wait().unwrap().code(), Some(0));
    }

    /// A `stop` can come after `run` let go of the lock and before its scope
    /// exists. It finds nothing to stop then, so the command must notice.
    #[test]
    fn a_stop_before_the_command_starts_keeps_it_from_starting() {
        let boat = Boat::new();
        write_script(
            &boat.path("bin/systemd-run"),
            "#!/bin/sh\ntouch \"$KD_BOATPOOL_HOME/starting\"\nsleep 1\n\
             while [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\n",
        );
        let ran = boat.path("ran");
        let command = ["run", "first", "/", "0", "touch", ran.to_str().unwrap()];
        let mut run = boat.command(&command).spawn().unwrap();
        wait_until("start", || boat.path("home/starting").exists());
        assert!(boat.run(&["stop", "second"]).status.success());
        assert_eq!(run.wait().unwrap().code(), Some(75));
        assert!(!ran.exists());
    }

    /// Copies must arrive under the name asked for, and a directory must merge
    /// into an existing one rather than end up inside it, as plain scp would do
    /// the second time.
    #[test]
    fn pushed_directories_merge_and_files_keep_the_given_name() {
        let boat = Boat::new();
        let source = tempfile::tempdir().unwrap();
        let push = |remote: &str| {
            let packed = Command::new("tar")
                .arg("-czf")
                .arg(boat.archive())
                .arg("-C")
                .arg(source.path())
                .arg("payload")
                .status();
            assert!(packed.unwrap().success());
            let target = boat.path(remote);
            boat.run(&["push", "call", &boat.archive(), target.to_str().unwrap()])
                .status
                .success()
        };
        let payload = source.path().join("payload");
        fs::create_dir(&payload).unwrap();
        fs::write(payload.join("one"), "1").unwrap();
        assert!(push("data/set"));
        fs::rename(payload.join("one"), payload.join("two")).unwrap();
        assert!(push("data/set"));
        assert!(boat.path("data/set/one").exists());
        assert!(boat.path("data/set/two").exists());

        fs::remove_dir_all(&payload).unwrap();
        fs::write(&payload, "file").unwrap();
        assert!(push("new/name"));
        assert_eq!(fs::read_to_string(boat.path("new/name")).unwrap(), "file");
        assert!(!push("data/set"), "a file must not replace a directory");
    }
}
