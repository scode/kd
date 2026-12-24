# Use boats for expensive work with kd

`kd boatpool` runs builds, tests and other heavy commands on boats: disposable Ubuntu VMs from
[boat.dev](https://docs.boat.dev). Use it when the user allows boats ("use up to 3 boats"), up to the number they give.
Without that, work locally.

Boats run commands only. Never run an agent on one, and never put a credential there.

## The short version

```sh
kd boatpool open --budget 3                      # prints the pool id; starts nothing
kd boatpool lease --pool POOL --minutes 60       # prints the lease id and the boat; creates the boat if needed
kd boatpool exec --lease LEASE -- cargo test     # syncs your working copy, runs, exits with the command's status
kd boatpool release --lease LEASE                # when this piece of work is done
kd boatpool close --pool POOL                    # always, before you finish
```

Run these from the checkout. Open one pool per session with the user's number as the budget, and note the ids. If you
lose them, or your context was compacted, run `kd boatpool instructions` and `kd boatpool list` again.

## What to send to a boat

Send whatever the bottleneck is: cold or full builds, whole test suites, lints over a large workspace, or anything that
would keep the local machine busy for minutes. Independent pieces can run on several boats at once.

Keep these local:

- quick commands, since a sync can cost more than it saves;
- anything that needs a credential, such as private dependencies or a push;
- anything that needs special hardware, or a system other than x86_64 Ubuntu 24.04.

A test that fails on a boat and passes locally is a finding. Boats are often less loaded than the local machine, so they
show other races. Look into it before you retry.

## Leases

A lease holds boats for you, so that nobody else sharing the pool takes them. Estimate the time honestly, up to 240
minutes. Use `renew` before it expires, and `release` when you are done.

- `--count N` holds several boats. Then name one in each `exec` with `--boat NAME`. Add `--at-least K` to accept fewer.
- A released boat keeps its tree, and your next lease gets it back if nobody took it. So the next build is quick.
- `--disposable` is for work that changes the system outside the checkout. Those boats are deleted afterwards.
- A subagent working in the same checkout can use your lease. One in another checkout takes its own lease from your
  pool. Give it the pool id, and do not open a second pool: that would double the budget the user gave.

If `lease` says there are no free starts, do not work around it. Use the boats you have or work locally, and tell the
user.

## Commands

`exec` copies your working copy as it is, uncommitted changes included, to the same path on the boat. It then runs the
command in the directory you are in. Build output stays there, so later builds are incremental.

- In a git checkout, untracked files are not copied unless you pass `--untracked`. kd warns when there are any.
- Arguments are passed literally. For shell syntax use `-- sh -c 'one && two'`.
- Run anything that may take more than a minute or two in your harness's background mode. If a foreground timeout stops
  `exec`, the command on the boat is stopped as well (at the latest before the next one starts), and you start over. The
  boat keeps its tree.
- `--out DIR` keeps `console.log` and `summary.txt`. Use a new directory each time.
- Status 125 means that kd failed, not your command, and says nothing about the command's result. Read stderr. After a
  lost connection, run the same `exec` again: it first stops whatever is left of the last one.
- One boat runs one command at a time. Processes a command leaves behind are stopped before the next one.
- `--fresh` starts from an empty checkout, if you suspect stale build output.
- `--no-sync` runs in the boat's home directory and leaves the checkout alone.

Changes a command makes to files on the boat do not come back by themselves, and the next sync overwrites edits to files
you ship. Fetch what you need:

```sh
kd boatpool pull --lease LEASE target/release/tool ./tool
kd boatpool push --lease LEASE ./data /home/user/data
```

Remote paths are absolute or relative to the root of the checkout. `pull` needs a local path that does not exist yet,
and a `push` into the checkout needs an earlier `exec` that put it there.

## Project setup

If builds need packages that the image lacks, do not install them by hand on every boat. Put them in
`.kd/boatpool.toml`, or in a file outside the repository that you pass with `--config FILE`, unless the user wants it in
the repository:

```toml
packages = ["libfontconfig-dev", "musl-tools"] # apt packages
setup = "scripts/boat-setup.sh" # runs on the boat from the root of the checkout
min_free_gb = 55 # do not start a command with less free disk
```

Setup runs once per boat, and again when it changes. The script also runs again after `--fresh`, or when another
checkout used the boat, because its work in the tree is gone then. The image already has Rust, Node, Python, Go, Docker
and git.

## Cost, and cleaning up

Boat charges for starting a boat, and running one is cheap. So reuse boats rather than replacing them. Close the pool
when you do not expect to need it within about 25 minutes, and always before you end your turn for good, also after a
failure. Boats do not stop when idle.

`close` refuses while a lease is held or a command is running. Release first. Use `--force` only if you know that
everything in the pool is yours. If it reports boats that are STILL PRESENT, run it again, and tell the user the names
if that does not help.

A boat is deleted at its deadline, which every lease and command pushes to at least three hours away. A single command
that may take longer than that does not fit.

`list` can also show boats that no pool here knows. They may belong to another machine, so leave them alone and mention
them to the user.
