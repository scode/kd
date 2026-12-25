#!/bin/bash
# The part of `kd boatpool` that runs on a boat.
#
# kd passes this whole file to `bash -c` on every call instead of installing
# it, so a boat can never hold a version that differs from the kd using it.
#
# Usage: remote.sh ACTION CALL [ARG]... The actions are the functions at the
# end. CALL is a name for this very call, never used twice.
#
# kd's own files on the boat are in $K:
#   in-*.tar.gz, out-*.tar.gz  archives being copied in or out
#   tree                       path of the checkout the boat holds
#   manifest                   the files the last sync put there (NUL-separated)
#   src/                       the last sync, unpacked
#   lock                       held by the action that is running
#   turn                       the CALL that came last, the only one that may act
#
# Failures of kd's own steps exit 125, so that they cannot be mistaken for the
# status of the command that `run` starts. A call that never got its turn, and
# so changed nothing, exits 75.
# `die` exits, so `a && b || die` cannot go on after a failure in b.
# shellcheck disable=SC2015
set -u
H=${KD_BOATPOOL_HOME:-/home/user}
K=$H/.kd-boatpool
XDG_RUNTIME_DIR=/run/user/$(id -u)
export XDG_RUNTIME_DIR DBUS_SESSION_BUS_ADDRESS="unix:path=$XDG_RUNTIME_DIR/bus"

die() {
  echo "kd boatpool: $*" >&2
  exit 125
}

no_turn() {
  # Nobody else would look for the upload before the next lease.
  case $action in sync | push) rm -f "$1" ;; esac
  shift
  echo "kd boatpool: $*" >&2
  exit 75
}

# Trees are removed and created as root, so only plain absolute paths are
# accepted: two or more components, no `.` or `..`, and nothing that is, lies
# in or contains this account's home.
check_tree_path() {
  [[ $1 =~ ^(/[A-Za-z0-9._+@-]+){2,}$ ]] || die "unsupported checkout path '$1'"
  case "$1/" in */./* | */../*) die "unsupported checkout path '$1'" ;; esac
  case "$1/" in "$H"/*) die "checkout path '$1' is inside the boat's home directory" ;; esac
  case "$H/" in "$1"/*) die "checkout path '$1' contains the boat's home directory" ;; esac
}

# Every command runs in a systemd scope named kd-boatpool-*, which holds all
# its processes however deeply they fork. So whatever a command left running,
# including one whose kd was killed, can be stopped here before the next one
# touches the tree.
stop_leftovers() {
  systemctl --user stop 'kd-boatpool-*.scope' 2>/dev/null
  systemctl --user reset-failed 'kd-boatpool-*.scope' 2>/dev/null
  local left
  left=$(systemctl --user list-units --plain --no-legend --state=active,deactivating 'kd-boatpool-*.scope') \
    || die "cannot reach the user's systemd"
  [ -z "$left" ] || die "an earlier command could not be stopped: $left"
}

# End the command of a kd that was told to stop.
do_stop() {
  stop_leftovers
}

# Make the boat ready for a new lease. Containers do not live in our scopes,
# so an earlier lease's have to be removed separately.
do_prepare() {
  stop_leftovers
  rm -f "$K"/in-*.tar.gz "$K"/out-*.tar.gz
  local tool ids
  for tool in docker podman; do
    command -v "$tool" >/dev/null || continue
    if ! ids=$("$tool" ps -aq); then
      echo "kd boatpool: $tool does not answer; containers of an earlier lease may still be there" >&2
      continue
    fi
    # shellcheck disable=SC2086 # one word per id
    [ -z "$ids" ] || "$tool" rm -f $ids >/dev/null || die "could not remove old $tool containers"
  done
}

# Make the tree match the uploaded working copy, keeping what commands built.
# Prints "emptied" if it had to start from an empty tree.
#
# do_sync ARCHIVE TREE SOURCE FRESH(0|1)
#
# - Only files an earlier sync shipped are ever deleted, so build output
#   survives wherever a project puts it.
# - rsync compares content and does not copy times: a changed file gets the
#   time of this sync, newer than any earlier build, and an unchanged one
#   keeps its time. So build tools that go by time rebuild exactly what
#   changed. Local times would say nothing about the last build here.
do_sync() {
  local archive=$1 tree=$2 source=$3 fresh=$4 held path dir
  check_tree_path "$tree"
  stop_leftovers
  held=$(cat "$K/tree" 2>/dev/null)
  if [ "$fresh" = 1 ] || [ "$held" != "$tree" ] || [ ! -d "$tree" ]; then
    if [ -n "$held" ]; then
      check_tree_path "$held"
      sudo -n rm -rf -- "$held" || die "could not remove the old tree $held"
    fi
    rm -f "$K/manifest"
    # Recorded before it exists, so a half-made tree is still removed later.
    printf '%s\n' "$tree" >"$K/tree" || exit 1
    sudo -n rm -rf -- "$tree" || die "could not clear $tree"
    sudo -n install -d -o "$(id -un)" -g "$(id -gn)" -- "$tree" || die "could not create $tree"
    echo emptied
  fi
  rm -rf "$K/src" && mkdir "$K/src" && tar -xzf "$archive" -C "$K/src" || die "bad upload"
  rm -f "$archive"
  (cd "$K/src" && find . -mindepth 1 ! -type d -print0 | LC_ALL=C sort -z) >"$K/manifest.new" || exit 1
  touch "$K/manifest"
  # Until this sync is complete, the manifest covers both versions, so that
  # an interrupted one leaves no file that a later sync would not know about.
  LC_ALL=C comm -z -23 "$K/manifest" "$K/manifest.new" >"$K/removed" || exit 1
  LC_ALL=C sort -zu "$K/manifest" "$K/manifest.new" >"$K/manifest.both" || exit 1
  mv "$K/manifest.both" "$K/manifest" || exit 1
  while IFS= read -r -d '' path; do
    # A command may have put a directory where a shipped file was. That is
    # its output, not ours to delete.
    [ -d "$tree/$path" ] && [ ! -L "$tree/$path" ] && continue
    rm -f -- "$tree/$path" || die "could not remove $path"
    dir=$(dirname -- "$path")
    [ "$dir" = . ] || (cd "$tree" && rmdir -p --ignore-fail-on-non-empty -- "$dir" 2>/dev/null)
  done <"$K/removed"
  # --force lets a file replace a directory that still holds build output.
  rsync -a --checksum --no-times --force --exclude=/.git "$K/src/" "$tree/" || die "sync failed"
  mv "$K/manifest.new" "$K/manifest" || exit 1
  # A repository of exactly the shipped files, for tools that ask git for the
  # revision or the file list. Built from src/, so it never includes build
  # output. The user and system configuration are ignored because a filter set
  # up there (git-lfs) would otherwise change or refuse files.
  rm -rf "$tree/.git" || exit 1
  export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_SYSTEM=/dev/null
  git init -q "$tree" \
    && git --git-dir="$tree/.git" --work-tree="$K/src" add --all --force \
    && git --git-dir="$tree/.git" -c user.name=kd-boatpool -c user.email=kd-boatpool@localhost \
      -c maintenance.auto=false -c gc.auto=0 \
      commit -q --allow-empty --no-verify -m "kd boatpool sync of $source" \
    || die "could not make the tree's git repository"
}

# do_packages PACKAGE...
do_packages() {
  stop_leftovers
  sudo -n apt-get -o DPkg::Lock::Timeout=120 update -qq || exit 1
  sudo -n env DEBIAN_FRONTEND=noninteractive NEEDRESTART_SUSPEND=1 apt-get -o DPkg::Lock::Timeout=120 install -y -qq -- "$@"
}

# Run a command as an ordinary login would, in a scope of its own.
#
# do_run DIRECTORY MIN_FREE_GB COMMAND [ARG]...
do_run() {
  local dir=$1 min_free=$2 free
  shift 2
  stop_leftovers
  cd "$dir" || die "no directory $dir on the boat (is it ignored, or empty?)"
  if [ "$min_free" -gt 0 ]; then
    free=$(df --output=avail -BG . | tail -1 | tr -dc 0-9)
    [ "${free:-0}" -ge "$min_free" ] \
      || die "only ${free:-0} GB of disk free, and the project asks for $min_free (--fresh empties the tree)"
  fi
  # Boat's exec used to grant CAP_DAC_READ_SEARCH as an ambient capability
  # (seen in November 2026, gone by late December). With it, tests that expect
  # a permission error fail.
  local drop=()
  grep -qE '^CapAmb:[[:space:]]*0+$' /proc/self/status || drop=(setpriv --inh-caps=-all --ambient-caps=-all)
  # A scope's processes get SIGTERM, then SIGKILL after the timeout. The
  # default of 90 seconds would hold up the next command for that long.
  # The lock is let go here, a moment before the scope exists. A `stop` in
  # between finds no scope, so the inner bash, which is in the scope already,
  # checks that no other call has come since. It also turns a missing command
  # into the usual 127; systemd-run's own status for it is 1.
  # shellcheck disable=SC2016 # expanded by the inner bash
  exec "${drop[@]}" systemd-run --user --scope --quiet --collect --unit "kd-boatpool-$call" \
    -p TimeoutStopSec=10 -- bash -c '
      if [ "$(<"$1")" != "$2" ]; then
        echo "kd boatpool: stopped before the command started" >&2
        exit 75
      fi
      shift 2
      exec -- "$@"' kd-boatpool "$K/turn" "$call" "$@"
}

# Unpack an uploaded file or directory at PATH. A directory is merged into an
# existing one.
#
# do_push ARCHIVE PATH
do_push() {
  local archive=$1 path=$2
  stop_leftovers
  rm -rf "$K/src-push" && mkdir "$K/src-push" && tar -xzf "$archive" -C "$K/src-push" || die "bad upload"
  rm -f "$archive"
  if [ -d "$K/src-push/payload" ]; then
    mkdir -p -- "$path" && cp -a -- "$K/src-push/payload/." "$path/" || die "could not write $path"
  else
    [ ! -d "$path" ] || die "$path is a directory"
    mkdir -p -- "$(dirname -- "$path")" && mv -fT -- "$K/src-push/payload" "$path" || die "could not write $path"
  fi
  rm -rf "$K/src-push"
}

# Pack the file or directory at PATH for download, and say which it is.
#
# A file is packed under a fixed name and a directory by its contents, so
# nothing on the boat picks a local path.
#
# do_pull ARCHIVE PATH
do_pull() {
  local archive=$1 path=$2
  stop_leftovers
  rm -f "$K"/out-*.tar.gz
  rm -rf "$K/out" && mkdir "$K/out" || exit 1
  if [ -d "$path" ]; then
    tar -czf "$archive" -C "$path" . || die "could not pack $path"
    echo directory
  elif [ -f "$path" ]; then
    cp -L --reflink=auto -- "$path" "$K/out/payload" || die "could not read $path"
    tar -czf "$archive" -C "$K/out" payload || die "could not pack $path"
    echo file
  else
    die "no file or directory $path on the boat"
  fi
  rm -rf "$K/out"
}

action=$1 call=$2
shift 2
mkdir -p "$K" || die "could not create $K"
# One action at a time. An earlier kd may have died, or lost its connection,
# while its action goes on here, and more of its calls may be waiting. The
# lock does not keep the order, so those must see that they are no longer
# wanted: kd uses a boat one process at a time, which makes the call that came
# last the right one. `stop` comes from a kd that wants to exit, so it waits
# only briefly.
printf '%s\n' "$call" >"$K/turn.$call" && mv "$K/turn.$call" "$K/turn" || die "could not take a turn"
exec 9>"$K/lock" || die "could not open the lock"
case $action in
  stop) patience=10 ;;
  *) patience=300 ;;
esac
flock -w "$patience" 9 || no_turn "${1-}" "an earlier step is still running on the boat"
[ "$(<"$K/turn")" = "$call" ] || no_turn "${1-}" "a later step has taken over"
case $action in
  # `9>&-` keeps the lock out of everything the action starts, such as a
  # daemon that would then hold it for good. For the time of the call bash
  # itself keeps a copy, which is closed on exec, so `run` lets go of the
  # lock when it becomes the command.
  stop | prepare | sync | packages | run | push | pull) "do_$action" "$@" 9>&- ;;
  *) die "unknown action $action" ;;
esac
