# SPEC.md

This file records intentional behavior that is easy to mistake for a bug during review.

## install.sh

The curl one-liner in the README pipes `install.sh` to bash. It is the only supported way to install kd on a machine
without it, and it must work unattended on a fresh macOS or Linux machine that has a C toolchain.

- Refuses early, with the fix, when there is no C toolchain: Xcode Command Line Tools on macOS, `cc` on Linux (rustc's
  linker).
- If `cargo --version` fails, installs rust with the official rustup one-liner and `-y` (rustup's defaults, including
  its shell-profile edits), then loads rustup's environment into its own shell.
- kd needs rust 1.85 or newer (`rust-version` in `Cargo.toml`). An older rust makes it install current stable with
  rustup for this build only, without changing the default toolchain, or stop with an explanation when there is no
  rustup.
- Installs kd with `cargo install --locked --force --git https://github.com/scode/kd kd`: the same recorded source as
  `kd cargo scode install kd`, so `kd cargo scode update` maintains it. Unlike that command it passes `--force`: it is
  the kd installer, so replacing an existing kd (typically one from the older checkout-based installer) is intended, and
  every rerun rebuilds kd from the default branch.
- Ends with a banner when `kd` does not resolve to the installed binary (not on PATH, or shadowed by another `kd`
  earlier on PATH), and, when it installed rust itself, a note that the current shell needs rustup's env file sourced or
  a restart. The latter is printed even when a later step fails.
- The whole script runs from a function called on its last line, so a truncated download executes nothing.

## ImageMagick-dependent tests

The image resizing tests may skip themselves when the `magick` command is unavailable.

ImageMagick is still a runtime requirement for image operations. The skip exists so ordinary Rust validation can run in
environments that have the Rust toolchain but not the external image-processing binary installed. A test environment
that needs to prove end-to-end thumbnail behavior must install ImageMagick and run the same tests with `magick`
available on `PATH`.

This means a passing `cargo test` run without ImageMagick proves the pure Rust code still compiles and its
non-ImageMagick helpers still behave correctly. It does not prove that thumbnail resizing works end to end.

## kd gh repo apply-preferred-settings

- The preferred set enforced on every repo:
  - squash merge enabled; merge commits and rebase merges disabled
  - squash commit title `PR_TITLE`, squash commit message `PR_BODY`
  - delete branch on merge enabled
  - Actions `default_workflow_permissions` set to `read`, `can_approve_pull_request_reviews` set to `false`
    (`actions/permissions/workflow`)
  - Actions fork-PR contributor approval policy set to `all_external_contributors`
    (`actions/permissions/fork-pr-contributor-approval`) -- public repos only, see below
  - On non-public repos, the mirror-image Actions private-fork-workflow lockdown
    (`actions/permissions/fork-pr-workflows-private-repos`) instead: `run_workflows_from_fork_pull_requests`,
    `send_write_tokens_to_workflows`, `send_secrets_and_variables`, and `require_approval_for_fork_pr_workflows` all set
    to `false` -- see below
- Every setting is re-checked from scratch on every run; there is no stored state. Writes are issued only when an apply
  actually proceeds -- a delta exists or `--force` is given, and neither `--dry-run` nor a declined confirmation prompt
  stopped it. When it does proceed, each endpoint (merge settings, workflow permissions, fork-PR approval or
  private-fork-workflows) is written only when its own group has drift, except under `--force`, where merge settings and
  workflow permissions are always re-asserted and the applicable one of fork-PR approval / private-fork-workflows is
  re-asserted whenever it's applicable (see below) -- regardless of whether that particular endpoint's group has a
  delta.
- Writes are sequential and non-atomic: the merge-settings PATCH, then the workflow-permissions PUT, then the applicable
  fork-PR-approval or private-fork-workflows PUT, each awaited before the next starts. A failure partway through leaves
  the earlier writes in place; there is no rollback. Rerunning the command re-fetches settings and reconciles whatever's
  still outstanding, without repeating writes that already landed.
- Exactly one of the two fork-workflow endpoints is applicable to a given repo, and applicability is the mirror image of
  the other: public repos get the fork-PR-approval policy; non-public repos (private, or -- on GitHub Enterprise --
  internal) instead get the private-fork-workflow settings, where `run_workflows_from_fork_pull_requests=false` means
  fork-PR workflows never run on the repo's runners at all, making the other three fields moot in practice -- they're
  still asserted `false` so a future re-enable of fork workflows doesn't inherit permissive companions.
  `require_approval_for_fork_pr_workflows` in particular is only meaningful once fork workflows run again; `kd` never
  sets it `true`, only ever corrects it back to `false`. Each endpoint is read, asserted, and written only where it's
  applicable -- the other endpoint 422s there, so it's never even requested, and its absence is never mentioned in
  `deltas` or logged output, `--force` included. Applicability is keyed on the API's `visibility` field being exactly
  `"public"` vs. not, not on the separate boolean `private` field GitHub also returns (which can't distinguish `private`
  from `internal`). Because every run re-checks all settings, the applicable policy lands automatically on the first run
  after a repo's visibility changes -- nothing needs to notice or react to the transition itself.
- `first_time_contributors` and `first_time_contributors_new_to_github` are deliberately not acceptable values for the
  fork-PR approval policy, even though GitHub allows them: both auto-run a fork PR's workflow once that contributor has
  a single prior merged PR, which defeats the point of gating billable/self-hosted-style runner access behind maintainer
  approval. `all_external_contributors` is the only value `kd` treats as already-correct.
- `--all` is bounded at 1,000 repos (`gh repo list --limit 1000`), and every repo costs up to ~6 API requests across
  `get_settings` and `apply_settings`. GitHub's 5,000-requests/hour rate limit is not handled -- a run that hits it
  stops with an error, and the fix is simply to rerun the command later: already-correct repos cost only cheap reads on
  the rerun, so no progress is lost. This is an explicitly accepted limitation, not an oversight.

## kd gh pr list

- Lists PRs authored by the `gh`-authenticated account that are open, or were closed (merged or not) within the last 7
  days, measured to the second from now. Open PRs are listed regardless of age.
- Excludes PRs to repositories owned by that account unless `--include-mine` is given. Repositories of organizations the
  account belongs to are not "owned" by it and are always included.
- One line per PR on stdout: age of the newest significant activity by others, state (`open`, `draft`, `merged`,
  `closed`), `owner/repo#N`, title. Control characters in titles are replaced with spaces. Nothing is printed to stdout
  when no PR matches.
  - When stdout is a terminal, the `owner/repo#N` slug is an OSC 8 hyperlink to the PR shown in bright blue, ages are
    right-aligned, the state and slug columns are padded so titles line up, and titles are cut with `…` to fit the
    terminal width (left whole if the width cannot be read). If the columns before the title are themselves wider than
    the terminal, the title is dropped and the line wraps.
  - Otherwise each line is plain text: the same columns unpadded and separated by two spaces, the full title, the PR URL
    appended, and no escape sequences.
- Significant activity is any submitted review (dated by submission, so review-thread replies count) and any timeline
  entry of one of these kinds: comments, commits, force-pushes, close, merge, reopen, draft/ready changes, label
  changes, review requests and dismissals, title renames, and base branch changes. Everything else (mentions,
  subscriptions, cross-references, branch deletions, and so on) is ignored. "Others" is every account except the
  authenticated one: deleted accounts and bots included. A commit whose author email is not linked to any GitHub account
  counts as the authenticated account's own.
- The age is whole days, hours, and minutes, largest first, with zero units left out: `0m`, `25m`, `2d`, `1d7h21m`.
  Anything under a minute old, or timestamped in the future, reads `0m`. The column shows `-` when nobody else has any
  significant activity on the PR, and `?` when that cannot be determined (see below).
- PRs are sorted by the time of others' newest significant activity, most recent first; then PRs showing `?`, then PRs
  showing `-`. Ties within each group go to the most recently updated PR.
- Only the newest 100 timeline entries (of any kind) and the newest 100 reviews are examined per PR. The age is exact
  whenever what was examined settles it; the column shows `?` when it cannot, which takes more than 100 entries in a
  connection with nobody else among them. It also shows `?` when GitHub would not return complete activity for the PR
  even when asked for that PR alone, or when the PR became inaccessible between the search and the activity fetch.
- No state is stored. There is no notion of having read a PR; the age is recomputed from GitHub on every run.
- The listing is complete or the command fails. Open and recently closed PRs come from a single search, so a PR changing
  state mid-run cannot fall between two. A search GitHub flags as incomplete (its searches time out under load and
  return partial results), or whose results do not add up to GitHub's own match count, is rerun from scratch up to 3
  times, and fails with an error if it never comes back complete. A search matching more than GitHub's 1,000-result
  search cap also fails, rather than list the first 1,000. The one gap is a PR GitHub's search index has not caught up
  with yet (for example moments after it changed state), since the match count leaves it out too.

## kd ubiworker

- Ownership of a VM is structural, not tracked in a side database: a VM is a "ubiworker" iff its name starts with
  `ubiworker-` _and_ it lives in location `us-east-a2`. Both conditions are required.
- The location and boot image are hardcoded constants, not CLI flags; a worker that needs something else should be built
  by hand with `ubi` directly. The caller chooses two things per worker: its size (`--size`, below) and its apt
  packages, where `create` combines a hardcoded base set (`BASE_PACKAGES`, currently empty) with repeatable `--pkg`
  flags.
- `--size` (default `standard-4`) takes the sizes Ubicloud's own CLI offers, under Ubicloud's names. Any other value is
  refused before anything is minted or billed. The size also determines the disk, which has no flag of its own: Ubicloud
  accepts only two disk sizes per VM size, and kd requests the smaller.

  | Size          | vCPUs      | Memory  | Disk     |
  | ------------- | ---------- | ------- | -------- |
  | `burstable-1` | 1 (shared) | 2 GiB   | 10 GiB   |
  | `burstable-2` | 2 (shared) | 4 GiB   | 20 GiB   |
  | `standard-2`  | 2          | 8 GiB   | 40 GiB   |
  | `standard-4`  | 4          | 16 GiB  | 80 GiB   |
  | `standard-8`  | 8          | 32 GiB  | 160 GiB  |
  | `standard-16` | 16         | 64 GiB  | 320 GiB  |
  | `standard-30` | 30         | 120 GiB | 600 GiB  |
  | `standard-60` | 60         | 240 GiB | 1200 GiB |

- kd does not check whether Ubicloud can provide the chosen size. A size over the account's vCPU quota makes `create`
  fail. A shortage of capacity does not: Ubicloud accepts the VM and keeps retrying until a host has room, so `create`
  reports success. The worker's tailscale auth key expires an hour after `create` (see below), so a VM that gets its
  host later than that boots but never joins the tailnet; destroy it and create a new one. Larger sizes need more free
  room on a single host.

- A default worker name is `ubiworker-YYYYMMDD-HHMMSS` in the local timezone, with no collision-avoidance suffix.
  Ubicloud rejects a duplicate name server-side, so kd doesn't need to detect the collision itself.
- Every subcommand preflights the credential env vars it needs (`UBI_TOKEN` for all; `TS_API_CLIENT_ID` and
  `TS_API_CLIENT_SECRET` additionally for `create`) before any `ubi` call or Tailscale request. If any is missing, the
  error names _every_ missing variable at once, each with where a human obtains the value, so a fresh machine is fixed
  in one round-trip. An empty value counts as unset.
- `create` returns as soon as `ubi vm create` returns. It does not poll for the VM to actually join the tailnet.
- Every minted tailscale auth key is one-use, ephemeral, preauthorized, tagged `tag:ubicloud`, and expires after one
  hour. The VM's own first-boot script retries joining the tailnet several times over several minutes; because the key
  is only consumed by a _successful_ `tailscale up`, retrying with the same key across failed attempts is safe.
- Workers enroll with Tailscale SSH enabled (`tailscale up --ssh`). This is what makes `tailscale ssh <name>` — and
  therefore `kd ubiworker ssh` — work: a node that merely joins the tailnet is not a Tailscale SSH server and has no
  Tailscale-managed host key for clients to verify against. The Ubicloud-provisioned OpenSSH server (with every SSH key
  registered in the Ubicloud account installed on it) keeps running, but Tailscale SSH takes over port 22 on the
  worker's _tailnet_ address, and the MagicDNS name resolves to that address: plain `ssh <user>@<name>` is therefore
  still Tailscale SSH (tailnet policy, Tailscale host key), not an independent fallback. The system sshd and the
  installed keys are reachable only via a non-tailnet address such as the VM's public IP. Workers created before this
  behavior existed do not advertise a Tailscale SSH host key and are unreachable through `kd ubiworker ssh` until
  `tailscale set --ssh` is run on them (via their old access path) or they are recreated (see README).
- `create` installs _every_ SSH key currently registered in the Ubicloud account (`ubi sk list`) — there is no hardcoded
  key name or count. If none are registered, `create` fails before minting a Tailscale key or creating a VM: a worker
  with no authorized_keys entries would be unreachable over plain ssh, and that's a preflight failure worth having
  rather than a silently-bricked worker.
- `create --pkg PACKAGE` (repeatable) requests apt packages for the worker, on top of the hardcoded `BASE_PACKAGES` base
  set (currently empty). Every name in the _combined_ list is validated against Debian package-name syntax, with a
  trailing `-` additionally rejected (apt reads `name-` as "remove"). Validation happens before any billable or
  secret-minting step — the same preflight position as the unix-user check above — and again, defensively, inside the
  init-script renderer; a bad name is an error naming it, never silently dropped.
- Installation, plus an unconditional `apt-get dist-upgrade`, runs asynchronously on the worker in a transient systemd
  unit named `kd-bootstrap`, launched only _after_ tailscale enrollment has succeeded and never waited on by `create` or
  by the init script. After, not before or alongside, because tailscale's installer (`tailscale.com/install.sh`) runs
  its own `apt-get install` with no dpkg-lock timeout: a bootstrap started earlier — whose apt calls wait up to 600s for
  the lock and can hold it for minutes during a dist-upgrade — would make the installer fail instantly and could exhaust
  enrollment's 5×30s retry budget. Packages are installed with `apt-get satisfy` (apt ≥ 2.0), not `apt-get install`:
  `satisfy` matches names exactly, whereas `install` treats an unmatched name containing `.` as a regex and installs
  every match (`lib.` would install everything containing `lib`), and honors the trailing-`-` remove suffix.
- Progress is visible on the worker via `systemctl status kd-bootstrap` and `/var/log/kd-bootstrap.log`; success is
  marked by `/var/lib/kd/bootstrap-done`. `create` does not wait for or report bootstrap completion — the summary names
  only the requested packages and the log path. An operator who `ssh`s in before bootstrap finishes may find
  `apt`/`dpkg` locked by the still-running unit. A `dist-upgrade` that installs a new kernel does not reboot the VM.
  Re-running the init script by hand on a VM where the unit already exists gets a harmless "Unit kd-bootstrap.service
  already exists" from `systemd-run`, swallowed by the same best-effort guard that covers a launch failure; clear the
  stale unit first with `systemctl reset-failed kd-bootstrap`. The init script itself runs once per instance.
- _Who_ may log in over Tailscale SSH, and as which Unix user, is decided by the tailnet policy's `ssh` section, which
  kd neither reads nor edits: workers are owned by `tag:ubicloud`, so Tailscale's default "SSH to your own devices" rule
  does not cover them and a rule granting the operator access to `tag:ubicloud` as the provisioned user must exist, as
  must an ordinary ACL/grant reaching `tag:ubicloud` on port 22. kd deliberately does not try to install that rule
  itself: it would require the OAuth client to hold policy-file write scope — authority over every access rule on the
  tailnet, far beyond the `auth_keys` scope kd otherwise needs — and the policy file is hand-edited HuJSON that a
  programmatic insert could easily mangle.
- Instead, `create`'s summary (stdout, printed on every successful create) states the provisioned Unix user and an
  example `ssh` rule _object_ granting that user on `tag:ubicloud` — an object to append to the policy's existing `ssh`
  array, never a whole `"ssh": [...]` property that would duplicate or replace the rules already there. The rule's `src`
  is the operator's own Tailscale login, resolved best-effort from the local `tailscale status --json` (`Self.UserID` →
  `User[..].LoginName`); when that can't be determined (no `tailscale`, tailscaled down, or a tagged node, recognized by
  a non-empty `Self.Tags`, which has no user login: depending on the Tailscale version its `LoginName` reads
  `tagged-devices` or the node's own MagicDNS name) the summary prints an unmistakable `<your-tailscale-login>`
  placeholder. kd never suggests `autogroup:member`: on a shared tailnet that is every member, and copy-pasted security
  examples tend to become production policy unchanged. The summary also names the port-22 ACL/grant requirement and the
  policy editor URL / console path, the latter two being best-effort guidance that Tailscale can move at any time.
- The Unix account provisioned on a worker (`ubi vm create --unix-user`) is the local username of whoever runs `create`,
  as reported by `id -un` — not a constant and not a flag. `ssh` logs in as the local username too, so the implied
  contract is that both are run by the same person under the same username; kd records nothing about which user a worker
  was created with. The username is validated exactly as reported (no whitespace normalization) against Ubicloud's own
  rule, `[a-z_][a-z0-9_-]{0,31}`, so a name Ubicloud would refuse fails before any key is minted or VM billed rather
  than at `ubi vm create`; `root` is additionally refused, since that is what `id -un` reports under `sudo` and
  accepting it would turn an accidental `sudo kd ubiworker create` into a worker whose only account — and printed policy
  grant — is direct remote root.
- The minted auth key passes through the `ubi` process's argv on the host running `kd`, and is visible to local process
  inspection (e.g. procfs) for as long as that `ubi` invocation runs. kd strips `UBI_DEBUG` from `ubi`'s environment and
  redacts its own logging/error output, but the argv exposure itself is accepted current behavior. The only way to
  remove it entirely is to stop shelling out to the `ubi` CLI and create VMs via Ubicloud's REST API instead — a larger
  change left for later.
- `list` prints nothing to stdout when no ubiworkers exist; it logs a note at info level to stderr instead, so a caller
  piping `list`'s output sees a clean empty stream rather than a line to filter out.
- `destroy` takes any number of names, or `--all` for every owned worker; with neither, it falls back to the old
  sole-worker behavior (exactly one owned worker, or an error). It always resolves targets by listing owned VMs first,
  and destroys by the VM's immutable id, not by name. Malformed `ubi vm list` output is a hard error rather than
  something `destroy`/`list` tolerate and skip past.
- `destroy` has no confirmation prompt. This is deliberate, not an oversight: kd is a single-operator tool, and the
  interactive "Destroy \<name\>? [y/N]" step it used to have cost more in friction than it protected — `ubi`'s own
  destroy command has its own interactive confirmation, and kd bypasses it with `-f` precisely because kd's
  listing-based name resolution (only ever matching a VM kd considers owned, per the ownership convention above) is
  already the guard against destroying the wrong thing.
- Resolution of a multi-name request is fail-closed: every requested name is looked up against the listing _before_
  anything is destroyed. If any name doesn't match, the error names every missing one and nothing is destroyed — a typo
  in one of several names must not turn into a half-executed bulk destroy of the names that did resolve. Duplicate names
  (including names made equivalent by prefix normalization, e.g. `foo` and `ubiworker-foo`) are deduped; a name given
  twice destroys its VM once.
- `--all` performs no name lookup at all — it takes every owned worker from the listing. With zero owned workers it is a
  deliberate no-op success (not an error), so scripted "destroy everything, if anything exists" cleanup doesn't have to
  special-case the empty listing.
- Worker enumeration is a single `ubi vm list` page, and Ubicloud caps a page at 1,000 rows. Past that cap, listing and
  bulk destruction would operate on (at most) the first page — an accepted limitation for a single-operator tool whose
  fleet is a handful of VMs, recorded here so it isn't mistaken for a guarantee at larger scale.
- Once resolution succeeds, execution itself is not atomic: targets are destroyed one at a time, in sequence, and a
  failure partway through leaves everything destroyed so far destroyed, with no rollback. Re-running is the recovery for
  whatever's left.
- Destruction is asynchronous on Ubicloud's side (`ubi` reports "scheduled for destruction"), so a just-destroyed worker
  keeps showing up in `kd ubiworker list` until Ubicloud actually reaps it. That's Ubicloud's semantics surfacing, not
  stale caching in kd — kd holds no state of its own.
- `ssh` resolves its target through the same owned-worker listing as `destroy`, so it needs `UBI_TOKEN` and issues one
  `ubi vm list` round-trip before it ever touches the network to the VM itself. This means a typo'd name fails with a
  clear kd error naming the worker, rather than surfacing as a DNS/connection failure from `ssh` itself. With no name
  given, it targets the sole owned ubiworker, exactly like `destroy`'s no-argument form (an error if zero or multiple
  exist); it has no `--all` equivalent, since ssh only ever connects to one worker at a time.
- `ssh` takes a single trailing argument vector, not a separate name positional. The first element is the worker name
  unless it starts with `-`, in which case there is no name and every element is forwarded to `ssh`; this rule is sound
  because no valid worker name can start with a hyphen (the Ubicloud name charset requires an alphanumeric first
  character). One consequence worth calling out explicitly: `kd ubiworker ssh -- uptime` targets a worker named `uptime`
  (normalized to `ubiworker-uptime`), not a remote `uptime` command run on the sole worker — under the same charset, a
  bare word is indistinguishable from a name, and the rule always resolves it as one. A leading token that collides with
  one of kd's own registered flags (`-v`/`-q`/`-h`) is claimed by kd before `ssh` ever sees it, exactly as it would be
  anywhere else on the command line; `--` is the escape hatch that forces it through to `ssh` instead (e.g.
  `kd ubiworker ssh -- -v`). An ssh flag kd doesn't itself recognize (e.g. `-L 8080:localhost:80`) needs no `--` at all.
- `ssh` connects via `tailscale ssh <user>@<name>`, never via plain `ssh`, and passes no host-key options of its own.
  Ordinary known-hosts pinning is a poor fit for this fleet: worker names are reused and every fresh VM boot mints a
  fresh OpenSSH host key, so reconnecting to a worker recreated under a previously-used name would hard-fail with a
  "REMOTE HOST IDENTIFICATION HAS CHANGED" refusal (and `~/.ssh/known_hosts` would fill with entries for VMs that no
  longer exist). `tailscale ssh` sidesteps that without giving up verification: it wraps the system `ssh`, resolving the
  name via MagicDNS and checking the worker's host key against the Tailscale-managed key advertised through the
  coordination server (materialized into a Tailscale-managed known-hosts file passed as `UserKnownHostsFile` under
  strict checking, with a `ProxyCommand` through tailscaled for transport where needed), which is tied to the node's
  tailnet identity rather than to whatever OpenSSH key the VM generated this boot. That is why the previous
  implementation's deliberate `StrictHostKeyChecking=no` bypass is gone rather than merely optional: kd's ssh path is
  meant to be safe by default, and anyone who wants unverified plain ssh can run it by hand outside kd. The residual
  risk that remains is the recreation race: recreating a worker under a previously-used name races Tailscale's own
  reaping of the old ephemeral node, and if the old node hasn't been reaped yet the new worker's tailnet identity gets a
  `-1` (or similar) suffix instead of the plain name, so the plain short name can keep pointing at the _stale_,
  destroyed node for a window after recreation. With Tailscale SSH the failure mode is a connection error or a refusal,
  not a silent connection to the wrong host — but it is still accepted rather than handled; the known remedy, left as a
  possible follow-up, is resolving against `tailscale status --json` (which reports live node identities) before
  connecting.
- The user is passed explicitly as `<user>@<name>` (the local username, per the `create` note above) even though
  `tailscale ssh` would default to the same value, so the destination is self-describing in `ps` and error output and
  does not depend on `tailscale ssh`'s defaulting rules.
- `ssh` does not poll or wait for a worker to finish enrolling into the tailnet before connecting (mirroring `create`'s
  no-polling stance above): connecting to a not-yet-enrolled worker just surfaces the ordinary connection error.
- `ssh` execs directly into the `tailscale` binary, replacing the `kd` process rather than spawning and waiting on it.
  The exit code, signals, and tty handling all pass straight through unmodified, exactly as if `tailscale ssh` had been
  invoked directly. Any arguments after the worker name (or after `--`, if no name is given) are forwarded verbatim
  after the connection destination — `tailscale ssh` hands them to the underlying `ssh` unchanged, so a remote command
  or ssh flags like `-L` work as they would with plain `ssh`. The child's environment has
  `UBI_TOKEN`/`TS_API_CLIENT_ID`/`TS_API_CLIENT_SECRET` stripped before the exec: neither `tailscale` nor `ssh` needs
  them, and an ssh-config helper (`ProxyCommand`, `SendEnv`, etc.) would otherwise inherit them by default.
- On an exec failure (e.g. `tailscale` not found on `PATH`), the error names only the program and the destination
  (`<user>@ubiworker-foo`), never the full forwarded argv: forwarded ssh arguments can carry secrets, and joining them
  into one string for an error message would also lose their original argument boundaries.

## kd boatpool

`kd boatpool` moves expensive work (builds, test runs, lints) from the local machine to a few
[boat](https://docs.boat.dev) VMs, up to a number the user gives. It is meant for coding agents, and works from any git
or jj checkout.

It does not run agents on boats, and never puts credentials on them. `scode-ssh-delegate` covers that. It is also not
`kd boatworker`, which creates standalone boats that join the tailnet and is unchanged. Pool boats never join the
tailnet, and are named `boatpool-<pool>-<n>` so that `kd boatworker destroy --all` cannot match them.

### Commands

| Command                                                                                              | What it does                                                |
| ---------------------------------------------------------------------------------------------------- | ----------------------------------------------------------- |
| `instructions`                                                                                       | Print the agent guide. Works offline and without a login    |
| `epoch`                                                                                              | Print the current and the oldest supported epoch            |
| `open --budget N [--type T] [--label TEXT]`                                                          | Make a pool record and print its id. Starts no boats        |
| `list`                                                                                               | List this machine's pools and their leases                  |
| `status --pool P`                                                                                    | Show a pool's boats, deadlines, leases and running commands |
| `budget --pool P N`                                                                                  | Change the budget                                           |
| `lease --pool P --minutes M [--count N] [--at-least K] [--disposable]`                               | Hold boats, creating them if needed. Prints lease and boats |
| `renew --lease L --minutes M`                                                                        | Move the expiry of an unexpired lease                       |
| `release --lease L [--delete]`                                                                       | End a lease. Boats stay in the pool unless `--delete`       |
| `exec --lease L [--boat B] [--out DIR] [--no-sync] [--fresh] [--untracked] [--env K=V]... -- CMD...` | Sync the checkout, then run one command                     |
| `push --lease L [--boat B] LOCAL REMOTE`                                                             | Copy a file or directory to a boat                          |
| `pull --lease L [--boat B] REMOTE LOCAL`                                                             | Copy a file or directory back                               |
| `close --pool P [--force]`                                                                           | Delete every boat in the pool, then its record              |

`--boat` is required when a lease holds more than one. `list`, `status` and `lease` accept `--json`.

### Pools and budget

- A pool belongs to one session. Two sessions that each open a pool with `--budget 4` can use eight boats between them.
  Sharing is opt-in: hand another agent the pool id. Subagents of one session share its pool this way.
- The budget caps how many boats exist at once, not how many are created over time. All boats in a pool have the same
  size, `large` by default.
- Lowering the budget deletes free boats until the pool fits. Boats that are leased or busy stay, and kd says so.
- Records live in `$XDG_STATE_HOME/kd/boatpool/<pool>/` (normally `~/.local/state`). `list` finds a pool and its leases
  again after an agent loses their ids, even while boat is out of reach.
- A pool belongs to the boat account that opened it. Under another login boat reports every boat of the pool as not
  found, which would look like they were deleted. So kd then forgets none of them, and refuses to create boats or to
  finish a `close`. The record holds a hash of the account and not its name.
- A boat is recorded as soon as boat reports its id, before it is known to be ready. Each one also carries the boat
  label `kd-boatpool=<pool>`, so `close` finds a boat that kd did not get to record. kd never runs anything on, extends
  or deletes a boat that neither a pool's record nor its label claims. `list` reports boats named `boatpool-...` that
  have no record here, but leaves them alone, since they may belong to another machine.

### Cost rules

- Boat charges per start, and running time is cheap. So boats are set up once and reused until the pool is closed.
- A boat is created only when `boat limits` says the start is free. Otherwise `lease` makes do with fewer if
  `--at-least` allows it, or fails, and says when boat expects room again. Refused starts are never retried.
- Pools on one machine take turns asking for the limits and starting boats, so that two cannot both take the last free
  start. Another machine, or any other use of the account, can still take it in that moment, and boat then charges for
  ours. `boat billing extra-starts` is the account's own switch against that.
- Boats do not stop when idle. Each has a deadline after which boat deletes it, running command or not. Every lease and
  exec pushes the deadline to at least three hours away, or half an hour past the lease's expiry if that is later. A
  session that dies therefore stops costing money within about five hours.
- A single command that runs past the deadline is killed.
- A boat that fails to start or cannot be prepared for a lease is deleted at once, but not one that merely could not be
  reached. One that is found later to be of no use (kd died while creating it, its disposable lease expired, or boat
  reports it as failed) is deleted by the next `lease`, `budget` or `close`, so it does not use up the budget.
- If a delete is not confirmed, the boat stays listed, is never handed out, and `close` reports it.
- `close` deletes the boats on record even when boat cannot list others. It then keeps the record and fails, so that it
  can be run again.

### Leases

- `--minutes` is required, from 1 to 240. There is no default, because the agent should estimate the work.
- An unexpired lease keeps its boats away from every other lease. An expired one cannot be renewed, since its boats may
  already be someone else's.
- A new lease prefers boats holding this checkout's tree, then empty ones, then those holding another checkout's tree.
- `--at-least K` accepts fewer than `--count` boats when the budget or the free starts run short.
- `--disposable` is for work that changes the boat outside the tree. Those boats are always deleted afterwards.
- `renew` checks again, after pushing the deadlines, that the lease still has a usable boat.
- `close` refuses while a lease is unexpired or a command is running, unless `--force`.

Pool records and boats are guarded by kernel locks, which are released when their holder dies.

### Sync

- `exec` ships the working copy, uncommitted changes included, and unpacks it at the checkout's own absolute path. The
  command runs in the same directory below it as `exec` was started in. The path must have at least two components, use
  only letters, digits and `._+@-`, and lie outside `/home/user`; other checkouts are refused.
- In a jj checkout that means the files in `@`. In a git checkout it means tracked files. Untracked files that git does
  not ignore are shipped only with `--untracked`. Without it, kd warns and says how many it left behind.
- Unchanged files keep their times and changed ones get the time of the sync, so builds are incremental.
- A sync deletes only files that an earlier sync shipped and the checkout no longer has. Anything the boat produced
  (`target/`, `.venv/`, `build/`) survives without being listed anywhere.
- `--fresh` starts from an empty tree. A boat holds one checkout's tree at a time.
- The tree's `.git` is a one-commit repository of the shipped files. History is not shipped.
- Submodule contents are not shipped, and kd warns when there are any.

### Exec

- A boat runs one command at a time. A second `exec` on it fails at once rather than waiting.
- `exec` streams the output and exits with the command's status. When kd itself fails, it exits 125, on the boat too. If
  the command also exits 125, `summary.txt` tells the two apart. A command that does not exist gives 127.
- If the reader of kd's output goes away, the command still runs to its end.
- `--out DIR` (new or empty) also receives `console.log` and `summary.txt`: command, source revision, elapsed time and
  exit status. Other files come back through `pull`.
- On SIGTERM or SIGINT, kd stops the command on the boat and exits with 128 plus the signal.
- If kd cannot confirm how a command ended, it counts as failed (125), and kd tries to stop it. The boat and its tree
  stay.
- Every step kd takes on a boat first stops anything an earlier command left running, and fails if it cannot. Containers
  are the exception: they are removed when a new lease takes the boat.
- Commands run without the extra file-reading capability that boat's own exec grants, so permission tests behave as they
  would in a normal login.
- `--no-sync` runs a command in `/home/user`, without touching the tree or running the project's setup. With `push` and
  `pull`, this is what a project's own scripts build on.

### Copies

`push` and `pull` copy a file or a directory. Remote paths are absolute or relative to the checkout's root on the boat.
A pushed directory merges into an existing one. A pulled one needs a local path that does not exist, and appears there
only when it is complete. Both count as using the boat, so they fail while a command runs on it.

### Project setup

Most projects should need none. When one does, it has a `.kd/boatpool.toml`, or the caller passes `--config FILE` to
`exec` for a repository that should not carry one:

```toml
packages = ["libfontconfig-dev", "musl-tools"] # apt packages
setup = "scripts/boat-setup.sh" # runs on the boat after the first sync, from the tree's root
min_free_gb = 55 # refuse to start a command with less free disk than this
```

Packages are installed once per boat, and again when the list changes. The script runs once per tree: again when it or
the packages change, and whenever the tree was emptied (`--fresh`, or another checkout's turn), since it may have built
things there. kd deletes no build output to make room. A project that wants that does it in its own command.

### Trust

- Boats are created with `--no-env --no-snapshots --no-monitoring`: they get none of the boat account's secrets, and
  boat keeps neither their disk nor their command output.
- They get no GitHub, cloud, registry or agent credentials, and no SSH agent. Work that needs private dependencies stays
  local.

### Epoch

kd has no releases, and everyone installs the latest main. The epoch is how callers and saved pools notice that kd has
changed underneath them. It is a number in the source, separate from the crate version, and covers only `boatpool`.

There are two constants, `EPOCH` and `OLDEST_SUPPORTED`:

- `EPOCH` goes up by one on any change that a caller or a saved pool could notice, additions included.
- `OLDEST_SUPPORTED` is raised to the new epoch only when the change breaks something older.

`kd boatpool epoch` prints both. They are used in two places:

- **Scripts.** A caller such as Farhelm passes `--epoch N`, the epoch it was written against, on each call. If N is
  above `EPOCH`, kd is too old, and the error says to run `kd cargo scode update`. If N is below `OLDEST_SUPPORTED`, the
  script is what needs updating. Either way kd exits 125 before doing anything. Agents following `instructions` do not
  pass it, since the guide comes from the same binary.
- **Saved pools.** Each pool records the epoch that last wrote it, and the same two comparisons apply when kd opens it.
  This covers kd being updated while a session is using a pool.

`list` and `close` work whatever the epoch, though `close` then needs `--force`, because kd cannot read the leases. The
fields they need (each boat's name and id) never change format, so an update can never strand boats that are still
billing.

A test compares the command-line definitions and the record format with a checked-in copy. Changing either fails the
test until the copy is updated, and its message asks whether the epoch must move. It cannot catch a change in behavior
behind an unchanged interface; that is left to review.

A kd from before `boatpool` existed fails with an unknown-command error. The skillette tells the agent to report that
and suggest the update.

### Failures

Every failure of kd itself in `boatpool` exits 125, except a malformed command line, which exits 2. A command that
itself exits 125 cannot be told apart by status alone; `summary.txt` can.

`kd boatpool instructions` prints `docs/boatpool.md`, the guide for agents, which is built into the binary. It needs no
login, network or checkout.

## kd boatworker

The boat.dev counterpart of `kd ubiworker`; boat calls its VMs sandboxes. This section records where boatworkers differ
from ubiworkers. For the subcommands documented here, behavior not mentioned matches the ubiworker section, and so does
the reasoning behind it.

- kd drives boat only through the `boat` CLI, which keeps its own login. There is no boat credential for kd to
  preflight; a signed-out `boat` fails at its first call with boat's own error, which kd passes through.
- Ownership is structural, as for ubiworkers, but has one condition instead of two: a sandbox is a boatworker iff its
  boat name starts with `boatworker-`. Boat has no locations to serve as the second condition. Unnamed sandboxes (boat's
  default) are never boatworkers. The test applies within the account scope the `boat` CLI is in: the personal account,
  unless `BOAT_ORG` or `boat org switch` selects an organization. In an organization, boat's listing can include
  sandboxes other members shared, and one of those named `boatworker-...` counts as owned. Boat's records do carry an
  `access` field (`owner` for one's own sandboxes), but its other values are undocumented, and filtering on it risks
  losing track of kd's own workers; kd is built for the personal scope.
- Names given to `destroy` and `ssh` only get the prefix added if missing; they are not validated, because boat accepts
  nearly any name up to 120 characters and an owned sandbox made by hand must still be reachable by the name `list`
  shows.
- Every subcommand resolves names against one `boat list --all --json` listing and then acts on the sandbox's immutable
  `bx_...` id. `--all` is there because boat's default listing shows only running sandboxes, and a boatworker that is
  still provisioning or went to `error` is still owned. Output kd cannot parse is a hard error, never an empty listing.
- The listing is one page of up to 200 sandboxes, the same accepted single-page limit as ubiworker's. The `boat` CLI has
  no flag for reading further pages. Unlike Ubicloud's listing, boat's says when there are more. kd then warns on stderr
  that boatworkers beyond the first page are invisible to it, and the no-name forms of `destroy` and `ssh` refuse, since
  they cannot tell whether the one worker they see is the only one.
- `list` prints one tab-separated line per boatworker: name, id, machine type, and boat's state. Nothing at all goes to
  stdout when there are none; an info-level note goes to stderr instead.
- `destroy` keeps ubiworker's semantics: names, `--all` (a no-op success when there are none), or the sole owned worker;
  fail-closed resolution of every name before anything is deleted; deduplication of names that normalize to the same
  worker; no confirmation prompt; sequential deletion with no rollback. Unlike ubiworker, a failed deletion does not
  stop the rest: every target is attempted, and the command then fails naming each worker it could not delete, since a
  `--ttl` worker can vanish on its own between the listing and its deletion. Each target is deleted with
  `boat delete <id> --yes`, which erases the sandbox and its disk. One difference: boat documents no uniqueness rule for
  sandbox names, so a requested name can match more than one owned sandbox, and all of them are then targets, because
  the name the user gave covers all of them. Error messages listing several workers name each with its id for the same
  reason.
- `ssh` resolves its target like `destroy` (a name, or the sole owned worker, refusing a cut-off listing for the no-name
  form), with the same single trailing argument vector as `kd ubiworker ssh`: the first element is the worker name
  unless it starts with `-`. A name that matches several sandboxes is an error listing their ids, never a connection to
  an arbitrary one. kd then execs into `boat ssh <id>` followed by the remaining arguments, verbatim, with the Tailscale
  OAuth variables removed from the environment. On an exec failure, the error names the program and the worker, never
  the forwarded arguments.
- `ssh` goes through `boat ssh`, not `tailscale ssh` as `kd ubiworker ssh` does. Boat already looks up the sandbox's
  address and checks its host key against what boat's API reports, with a key pair of its own, so it needs neither
  known-hosts pinning nor a tailnet policy grant for the machine running kd, and it works as soon as the sandbox is
  ready.
- What `boat ssh` does with the forwarded arguments differs from `tailscale ssh`, and kd passes that through rather than
  papering over it. The arguments are a remote command, and boat keeps their boundaries (`'a b'` arrives as one
  argument, unlike plain ssh). Boat's own `-t` may come first to give the command a terminal. Any other leading flag is
  refused by boat, and ssh's own flags such as `-L` cannot be passed at all; `boat forward` covers port forwarding. A
  remote command that exits non-zero makes `boat ssh` exit with status 1, not the command's status, and boat prints a
  one-line JSON error on stdout. kd inserts nothing between the id and the arguments, so `-t` stays reachable. A `--`
  given after the worker name reaches boat, which then joins everything after it into one string for the ssh client,
  losing argument boundaries; and ubiworker's `kd ubiworker ssh -- -v` escape has no working equivalent, since
  `kd boatworker ssh -- -v` becomes `boat ssh <id> -v`, which boat refuses.
- `create` makes a boatworker come up on the tailnet exactly as a ubiworker does: a one-use, ephemeral, preauthorized
  auth key that expires after an hour, the same first-boot script (Tailscale installer, `tailscale up --ssh` with the
  worker name as hostname and the same retry loop, then the detached `kd-bootstrap` unit running `apt-get dist-upgrade`
  and `apt-get satisfy` for the `--pkg` packages), and the same no-polling return. The tag is `tag:boat` rather than
  `tag:ubicloud`, so tailnet policy can treat the two fleets separately, and an OAuth client can be limited to minting
  keys for one of them. `create` preflights `TS_API_CLIENT_ID` and `TS_API_CLIENT_SECRET` like ubiworker, with no
  `UBI_TOKEN` and no boat credential.
- The worker name is the tailnet hostname, so a name given to `create` is held to the DNS label rule: lowercase
  alphanumerics and hyphens, at most 63 characters, not starting or ending with a hyphen, checked after the prefix is
  added. Boat itself would accept far more. The default name is `boatworker-YYYYMMDD-HHMMSS` in local time.
- Boat documents no uniqueness rule for sandbox names and accepts duplicates (observed: renaming one sandbox to
  another's name succeeds), so `create` refuses a name an owned sandbox already has, naming that sandbox's id, before
  minting a key or starting anything. kd thereby never creates the ambiguity `destroy` and `ssh` have to handle; a
  sandbox made by hand can still create it. On a cut-off listing, a collision beyond the first page goes undetected.
- Every boatworker is started with `boat new --no-env --no-snapshots --no-monitoring --type <TYPE>`, plus either
  `--no-auto-stop` (the default: it runs, and bills, until `kd boatworker destroy`, like a ubiworker) or
  `--ttl <seconds>` (with `--ttl`, below). It never receives the boat account's stored environment variables, secret
  files or credentials, and boat keeps neither snapshots of its disk nor a record of its commands and process output.
  With snapshots off, a `boat stop` erases the sandbox; kd offers no stop or resume.
- `--ttl DURATION` has boat delete the worker after that long instead of running it until destroyed. DURATION is a whole
  number directly followed by `s`, `m`, `h` or `d` (`500s`, `90m`, `3h`, `7d`), at least one minute. A bare number, a
  compound value such as `1h30m`, anything under a minute (setup alone takes about that long, so `30s` is likely a slip
  for `30m`), a value too large for a signed 64-bit count of seconds, or anything else is refused before anything is
  minted or started. The unit is required because a bare number is ambiguous: boat takes seconds for `boat new --ttl`
  and hours for `boat extend --hours`. kd passes the seconds to `boat new --ttl`. boat documents that only as the
  lifetime before the sandbox is eligible for cleanup. What was observed, once, with boat CLI 1.0.97: a boatworker
  (snapshots off) whose TTL was shortened with `boat extend` was gone about 15 seconds after its deadline (`boat info`
  404, absent from `boat list --all`), not stopped, so nothing of it is kept; kd describes it as deleted. boat accepted
  `boat new --ttl 604800` (7 days); upper limits, if any, are boat's to enforce. The summary gives the deletion time in
  local time: boat's own deadline (`archiveAfter` in `boat new`'s output) when boat reports it, else an estimate counted
  from when `boat new` returned, marked as such. `boat extend <id> --ttl SECONDS` (or `--hours HOURS`) changes the
  remaining lifetime of a worker created with `--ttl`.
- `--type` (`small`, `default`, `large` or `xlarge`, default `large`) is the one part of the shape the caller chooses,
  besides `--pkg` and `--ttl`. boat's sizes differ enough in price and capacity that a fixed one would push people to
  `boat new` by hand. `large` has the 16 GB of memory a default-size ubiworker has (and twice its vCPUs). Whether the
  account's plan allows a size is boat's to say.
- The first-boot script reaches boat as a setup file (`boat new --setup-file`), which boat runs once, in the background,
  after the sandbox reports ready, as the unprivileged `user` account. kd puts a short prelude in front of ubiworker's
  script that re-runs the file under `sudo -n /bin/sh`, since the script assumes root, and then deletes the file: boat
  leaves setup files on the sandbox readable by every local account, and the key in it stays valid for up to an hour if
  enrollment fails. The auth key is in the file and never in the argv of kd or of any process kd starts, unlike
  `kd ubiworker create`, which passes the script to `ubi` as an argument. The key still reaches boat's API, as it
  reaches Ubicloud's for a ubiworker, and on the worker it is in `tailscale up`'s argv while that runs, as on every
  fleet. kd's local copy is a private temp file removed when `create` finishes or fails; an interrupt while `boat new`
  runs can leave it behind.
- `create` returns once `boat new` reports the sandbox ready. Enrollment then runs in the background; `boat info <id>`
  reports its progress as the setup status (`done` once the worker has joined the tailnet and launched `kd-bootstrap`,
  `failed` with an exit code otherwise). If `boat new` fails, or succeeds without output kd can read the sandbox id and
  readiness from, a sandbox may exist and bill anyway, and the error says how to find and destroy it. Lines of
  `boat new` output that are not JSON events are ignored.
- In an organization scope whose default visibility is `shared`, a new sandbox is open to every member, including a root
  shell on a worker that sits on the operator's tailnet. kd passes no visibility flag, because the boatworker flag set
  is fixed and kd is built for the personal scope; set the organization's default to private, or stay in the personal
  scope.
- The Unix account is boat's fixed `user` (passwordless sudo), not the local username ubiworker provisions; boat offers
  no choice. The printed summary's example tailnet `ssh` rule therefore grants `user` on `tag:boat`, with the same `src`
  rules as ubiworker's. A tag (for a tagged machine running kd) is also a valid `src`, and the summary says so.
- While `kd-bootstrap` upgrades `openssh-server`, sshd on the sandbox is briefly down, so `boat ssh` and `boat scp` can
  fail with "Connection refused" for a moment; Tailscale SSH is unaffected. The upgrade can also leave the system asking
  for a restart, which kd does not do, as on ubiworkers.

## kd tlworker

The Tensorlake counterpart of `kd ubiworker`; Tensorlake calls its VMs sandboxes. This section records where tlworkers
differ from ubiworkers. For the subcommands documented here, behavior not mentioned matches the ubiworker section, and
so does the reasoning behind it.

- kd talks to Tensorlake through its REST API, not the `tl` CLI. Credentials come from `TENSORLAKE_API_KEY` when it is
  set and non-empty (a project-scoped API key from the Tensorlake dashboard), and otherwise from the `tl` CLI's own
  login in `~/.config/tensorlake/credentials.toml`, so a machine where `tl login` has been run needs nothing else. With
  neither, every subcommand fails before any network call, telling the user to run `tl login` or set
  `TENSORLAKE_API_KEY`. NOTE: reusing the `tl` login relies on a file format and request headers Tensorlake does not
  document, and a `tl` update may break it; `TENSORLAKE_API_KEY` is the stable alternative. Neither secret is logged,
  shown in an error, or passed in any process's argv.
- Ownership is structural, as for ubiworkers, with one condition: a sandbox is a tlworker iff its Tensorlake name starts
  with `tlworker-`. Unnamed sandboxes are never tlworkers. The test applies within the project the credentials select;
  for the `tl` login that is the project `tl login` last selected. In a project other people also use, their `tlworker-`
  sandboxes count as owned too; kd is built for a project of one's own.
- kd reads Tensorlake's listing of sandboxes that have not terminated to the end, following its cursor, so there is no
  cut-off listing case: kd always sees every tlworker in the project. A listing kd cannot parse is a hard error, never
  an empty listing.
- `list` prints one tab-separated line per tlworker: name, sandbox ID, shape, and Tensorlake's status. The shape is
  vCPUs and memory, as in `4 vCPU/16 GiB`; a fractional CPU count prints as such (`0.5 vCPU`), and memory that is not a
  whole number of GiB prints in MiB, so a sandbox made by hand is shown exactly. Suspended and pending sandboxes are
  included. Nothing at all goes to stdout when there are none; an info-level note goes to stderr instead.
- `destroy` resolves names against that listing and then acts on the sandbox ID. Names only get the prefix added if
  missing; they are not validated, so a tlworker made by hand stays reachable by the name `list` shows. Tensorlake
  refuses a second sandbox with a name already in use, so a name matches at most one worker. Because the listing is
  complete, the no-name form always sees every tlworker.
- `destroy` keeps boatworker's semantics: names, `--all` (a no-op success when there are none), or the sole owned
  worker; fail-closed resolution of every name before anything is terminated; deduplication of names that normalize to
  the same worker; no confirmation prompt; every target attempted, then failure naming each worker that could not be
  destroyed. A worker already gone when its termination is sent counts as destroyed.
- Termination is asynchronous on Tensorlake's side, so after requesting it `destroy` waits, up to 30 seconds per worker,
  until Tensorlake reports the sandbox terminated or no longer knows it. A worker caught suspending or snapshotting may
  still be writing a snapshot until then. A worker that has not finished in time is reported as not destroyed and its
  snapshots are left alone; it is still listed, so rerunning `destroy` picks it up.
- Then `destroy` deletes every snapshot whose source is a sandbox it terminated in that run. Tensorlake snapshots a
  named sandbox when it suspends on idle, and those snapshots survive termination and bill storage monthly. No other
  snapshot is touched: not one whose source is some other sandbox, not one with no recorded source, and not the
  snapshots of a worker whose termination failed or did not finish. A snapshot kd fails to delete, or a snapshot listing
  kd cannot read in full, fails the command, naming the worker and the snapshot. Since that worker is already terminated
  and no longer listed, rerunning `destroy` cannot find it; the error says to delete the snapshot by ID with
  `tl sbx checkpoint rm`. The snapshot listing has no pagination as of November 2026; if Tensorlake adds it, kd refuses
  rather than sweep a partial list.
- `ssh` is `kd ubiworker ssh` over Tensorlake's listing: the same single trailing argument vector and first-element rule
  (sound because a Tensorlake name must start with a lowercase letter), the same resolution (a name, or the sole owned
  worker), and an exec into `tailscale ssh tl-user@<name>` followed by the remaining arguments verbatim, with no
  host-key options. It relies on the worker having enrolled under its sandbox name as its tailnet hostname, which is
  what `create` does; a `tlworker-` sandbox made by hand that never enrolled, or one renamed after enrolling, is listed
  but not reachable this way. The account is Tensorlake's fixed `tl-user` (passwordless sudo); kd creates no account of
  its own. Reaching it needs the tailnet policy rules ubiworker's section describes, for `tl-user` on `tag:tensorlake`
  rather than the local username on `tag:ubicloud`. Before the exec, `TENSORLAKE_API_KEY`, `TS_API_CLIENT_ID`,
  `TS_API_CLIENT_SECRET` and `TS_DEBUG_SSH_EXEC` are removed from the child's environment. On an exec failure, the error
  names the program and destination, never the forwarded arguments.
- A tlworker that is not running (suspended, still pending, or in some other state) is not reachable over the tailnet,
  and kd does not resume it. `ssh` warns, naming the status, and connects anyway, so the connection error says the rest.
  For a suspended worker the warning also names `tl sbx resume <id>`. A resumed worker may still not come back on the
  tailnet: it enrolled as an ephemeral node, and Tailscale removes ephemeral nodes that stay offline, so a worker
  suspended for long may need to be recreated.
- `create` makes a tlworker come up on the tailnet as a ubiworker does: a one-use, ephemeral, preauthorized auth key
  that expires after an hour, tagged `tag:tensorlake` (its own tag, so tailnet policy can treat the fleets separately),
  and the same first-boot script (Tailscale installer, `tailscale up --ssh` with the worker name as hostname and the
  same retry loop, then the detached `kd-bootstrap` unit running `apt-get dist-upgrade` and `apt-get satisfy` for the
  `--pkg` packages). `create` preflights `TS_API_CLIENT_ID` and `TS_API_CLIENT_SECRET`, and the Tensorlake credentials,
  before minting a key or starting anything.
- The worker name is the tailnet hostname, so a name given to `create` is held to Tensorlake's own name rule, which is
  also the DNS label rule: lowercase letters, digits and hyphens, at most 63 characters, starting with a letter and not
  ending with a hyphen, checked after the prefix is added. The default name is `tlworker-YYYYMMDD-HHMMSS` in local time.
  A name already in use is Tensorlake's to refuse (HTTP 409); kd then says the name is taken, without the "a sandbox may
  exist" warning of other failures, since nothing was created. The auth key minted for that attempt is never used and
  expires within the hour.
- Every tlworker is started from the `tensorlake/ubuntu-systemd` image, with no fallback image: the first-boot script
  needs systemd as PID 1. It is named, with the timeout set to the plan's maximum (`timeout_secs: 0`: 24 hours on Usage
  Credits, unlimited on Pro), auto-resume off (traffic through Tensorlake's proxy cannot wake, and bill, a suspended
  worker), and an 8-minute bound on waiting for capacity, after which Tensorlake terminates the pending sandbox. kd
  offers no TTL, no idle-timeout choice and no suspend or resume. The summary says that a worker suspended by Tensorlake
  is off the tailnet and is better recreated than resumed.
- `--cpus N` (default 4), `--memory GIB` (default 16, a default-size ubiworker's memory) and `--disk GIB` (default 100)
  are the shape the caller chooses, each a positive whole number. kd checks nothing that depends on the plan (its caps,
  the allowed memory-to-CPU ratio, the disk range); Tensorlake refuses what the plan does not allow, and its text is
  shown. Disk is always sent, never left at Tensorlake's 10 GiB default.
- Tensorlake has no first-boot hook, so `create` starts the script itself once the sandbox is running, through
  Tensorlake's process API. Before the shared script, kd's own prefix checks that PID 1 is systemd and waits up to 3
  minutes for `systemctl is-system-running` to report `running` or `degraded`. By default `create` returns as soon as
  the script has started, and enrollment carries on in the background, as on the other fleets: the process belongs to
  the sandbox, not to kd's connection. The summary then says enrollment is in progress and names `tailscale status` and,
  for a machine with the `tl` CLI, `tl sbx ps <id> <pid>` for checking on it; a failed enrollment shows up only as a
  worker missing from the tailnet.
- `-w`/`--wait` makes `create` stay until the script exits, up to 10 minutes: a minute or two in practice, then either a
  summary saying the worker is enrolled or an error with the end of the script's output. While it waits it logs the
  script's progress lines (waiting for systemd, systemd up, each enrollment attempt) as they appear, and a "still
  setting up the worker" line when nothing else has been logged for 30 seconds. The shared script prints one
  `kd: enrollment attempt N of 5` line per attempt for this; on the other fleets it lands in their boot logs. The
  `kd-bootstrap` unit runs in the background after `create` returns either way. A create request Tensorlake refuses
  outright (HTTP 4xx: a taken name, a size the plan forbids, rejected credentials) created nothing and is reported as
  such. Any other failure after the request was sent (a timeout, a 5xx, a reply kd cannot read) says that a sandbox
  under the requested name may exist and bill, and how to destroy it; a failure once the sandbox is known to be running
  names its ID and says it exists until destroyed. With `--wait`, a script still running at the 10-minute bound is left
  running and reported with the end of its output so far.
- The script reaches the sandbox on a process's stdin and is copied, as root, into a root-only `mktemp` file that the
  script deletes as its first step. The auth key is never in the argv of kd or of any process kd starts. It reaches
  Tensorlake's API, as it reaches Ubicloud's and boat's, and on the worker it is in `tailscale up`'s argv while that
  runs, as on the other fleets.
- The Unix account is Tensorlake's fixed `tl-user` (passwordless sudo). The printed summary's example tailnet `ssh` rule
  grants `tl-user` on `tag:tensorlake`, with the same `src` rules as ubiworker's; a tag is also a valid `src`.

## kd cargo scode

Commands for tools installed with `cargo install --git` from repositories under github.com/scode, kd included.

Private repositories, which require authentication, work: when `git` is on PATH, the commands that fetch from GitHub
(`install` and `update`) run cargo with `CARGO_NET_GIT_FETCH_WITH_CLI=true`, so it fetches with the `git` command and
whatever credentials it is configured with. cargo's built-in git support handles some credential setups but fails with
others. Without `git` on PATH, cargo's built-in fetching is left in place, so public repositories still work on a
machine without git. A non-empty `CARGO_NET_GIT_FETCH_WITH_CLI` in the environment, even `false`, is passed through
unchanged; a `net.git-fetch-with-cli` setting in cargo's config is overridden when kd sets the variable.

### kd cargo scode status

- Lists every tool installed from a github.com/scode repository, as `update` selects them, with its version and the
  commit cargo recorded for it (abbreviated, as `cargo install --list` shows it), and says which need an update. It only
  reads: it never builds, installs or changes anything.
- For each tool that is not pinned, it asks the repository for the commit the tool's branch points at now, with
  `git ls-remote <recorded URL> <ref>`: the recorded branch (`refs/heads/<branch>`, percent-decoded), or `HEAD` for a
  tool installed from the default branch. That is the commit `update` would install. The `git` command is used so the
  same credentials, credential helpers included, work for private repositories.
- The check must not stop to wait for input. git runs with `GIT_TERMINAL_PROMPT=0` and an empty `GIT_ASKPASS` (which
  also keeps `core.askPass` and `SSH_ASKPASS` from being used), and with
  `GIT_SSH_COMMAND="ssh -o BatchMode=yes -o ConnectTimeout=15"` unless the user chose how git runs ssh: a non-empty
  `GIT_SSH_COMMAND` or `GIT_SSH`, or `core.sshCommand` in git's config. That choice is left alone, since overriding it
  would replace e.g. the key it selects, and an ssh command the user chose may still prompt. A transfer that stays under
  1 KB/s for 20 seconds is aborted (`http.lowSpeedLimit`/`http.lowSpeedTime`).
- Statuses: up to date; update available; pinned to a tag or commit (not checked, since `update` skips it); installed
  with non-default options (checked and shown as up to date or behind, with a note that `update` skips it); or a reason
  the check failed (no git on PATH, `git ls-remote` failed, with the last two lines of git's error output that are not
  warnings or boilerplate, so ssh's own error shows next to git's generic one, the ref does not exist, or cargo recorded
  no commit). git runs from `/`, so the local config of a repository `status` is started in does not apply, as it does
  not to `update`'s fetch.
- Closing lines: the tools whose check failed, if any, then the tools `kd cargo scode update` would update (excluding
  pinned tools and tools installed with non-default options), or that it has nothing to do, qualified as "among the
  tools that could be checked" when a check failed.
- A failed check does not stop the other tools from being checked, but the command exits non-zero after printing, so an
  incomplete answer is not mistaken for "nothing to update".
- If `.crates2.json` cannot be read, the command warns and shows the rest without the non-default-options note.

### kd cargo scode update [--dry-run]

- Updates every tool installed with `cargo install --git` from a repository under github.com/scode (owner matched
  exactly, ignoring case; recorded as `https://`, `http://` or `ssh://git@` URLs), kd itself included, to the latest
  commit of the branch it was installed from. Tools from crates.io, other owners, or local paths are left alone.
- Tools pinned to a tag or commit (`?tag=` or `?rev=` in the recorded source) are skipped and reported: reinstalling
  from the branch would silently drop the pin.
- Tools installed with non-default options (features, `--all-features`, `--no-default-features`, a profile other than
  release, or a target other than the host), as recorded in cargo's `.crates2.json`, are skipped and reported: cargo
  would rebuild them with the defaults even when their branch has not moved. `.crates2.json` is looked up in
  `CARGO_INSTALL_ROOT`, else an absolute `install.root` in `$CARGO_HOME/config.toml`, else `$CARGO_HOME` (default
  `~/.cargo`). If it cannot be read there, the command warns and updates without this check.
- The tools are found in `cargo install --list`. Each is updated with
  `cargo install --locked --git <recorded URL> [--branch <recorded branch>] <name>`, using the URL exactly as recorded
  (without its query and `#commit`), so the recorded source does not change. The branch is percent-decoded, since cargo
  records e.g. `topic/x` as `topic%2Fx`. cargo rebuilds a tool whose branch moved, with the dependency versions from its
  repository's committed `Cargo.lock`, and skips one that is current, reporting it as already installed. The command
  prints a line saying that this is expected.
- cargo-update is not used. Its own update check ignores `CARGO_NET_GIT_FETCH_WITH_CLI=true` (a fix is proposed upstream
  in [cargo-update#345](https://github.com/nabijaczleweli/cargo-update/pull/345)), so it could not update tools from
  private repositories, and plain `cargo install` does the job without it.
- cargo's output is shown as it runs. A tool that fails to update is reported and the others are still updated; the
  command then exits with an error naming the tools that failed.
- `--dry-run` lists the tools and the commands without running them.
- No matching tools is not an error; the command says so and exits 0.

### kd cargo scode install NAME [--dry-run]

- Installs the tool from `https://github.com/scode/NAME` with
  `cargo install --locked --git
  https://github.com/scode/NAME NAME`: no `.git`, no branch, tag or commit, so it tracks
  the default branch and `update` can update it later, built with the repository's committed `Cargo.lock`. The
  repository must hold a binary package named NAME.
- NAME must work as both a GitHub repository name and a cargo package name: an ASCII letter first, then letters, digits,
  `-` or `_`, at most 64 characters. Anything else is refused before cargo runs.
- It never replaces an existing install of NAME. An unpinned install from github.com/scode/NAME is reported as already
  installed, with a pointer to `update`. A pinned one (tag or commit) is refused with a pointer to `uninstall`, since
  `update` skips pins. An install from anywhere else (crates.io, another owner, a different scode repository, a path) is
  refused with a pointer to `cargo uninstall`: cargo itself would silently replace a same-named package from another
  source.
- `--dry-run` shows the command without running it.

### kd cargo scode uninstall NAME [--dry-run]

- Runs `cargo uninstall NAME`, but only for a tool installed from a github.com/scode repository (in any URL form
  `update` recognises). A tool that is not installed, or installed from crates.io, another owner or a path, is refused
  with the reason.
- `--dry-run` shows the command without running it.

## kd cli-proxy-api

NOTE: This manages routing priorities for one CLIProxyAPI instance's Claude accounts. It does not log accounts in,
change CLIProxyAPI's configuration, or balance load; CLIProxyAPI's own routing does the rest. The monitor is the only
part of kd that writes priorities.

### kd cli-proxy-api monitor run [--url URL] [--key-file PATH]

- Runs in the foreground until killed. Every wake does the same pass, and its only side effects are appending one line
  to the log and, when the order is wrong, writing priorities. The exceptions are a wake whose key file cannot be read
  and a wake paused after a rejected key (below): both only log.
- Wakes every 15 minutes, and also 60 seconds after the earliest known reset of any managed account's 5-hour or weekly
  window when that comes sooner. The extra wake is best effort: a reset Anthropic has not rolled over by then is picked
  up by the next wake. A change to the `burn` override file also wakes it, within a second or so. Passes start at least
  10 seconds apart whatever woke them, and the end of a burn is a wake time too.
- Goal: quota that is about to expire is spent before quota that is not at risk. The Claude account whose weekly quota
  window resets soonest gets the highest priority, the next one the next highest, and so on. Accounts whose weekly
  resets round to the same minute share a priority (Anthropic reports one nominal reset with sub-second jitter on either
  side of the minute). An account whose weekly window has not started (Anthropic reports no reset time) goes last. Plan
  sizes and 5-hour windows do not affect the order: CLIProxyAPI already skips an account that hits a limit and moves on
  to the next priority.
- An active `burn` override puts the named account alone in the highest priority (every enabled Claude account with that
  email, in the unusual case of several), above every other account whatever their resets; the rest keep the order above
  beneath it. An override naming no enabled Claude account changes nothing and is reported as such. An override file
  that cannot be read is reported, and the pass plans without it.
- Managed accounts are the enabled Claude accounts. Disabled accounts and other providers keep their priority and get no
  usage lookup. A pass that finds no managed account fails rather than reporting the pool as in order.
- Every pass observes from scratch: it lists the accounts, asks Anthropic (through CLIProxyAPI, so tokens stay on the
  proxy) for each managed account's 5-hour and weekly utilization and reset time, and plans.
- Priorities are written only when the current values would rank the managed accounts differently (a different order, or
  ties in the wrong places). Values that already rank them correctly are kept, hand-set ones included, so a settled pool
  is never rewritten. When the order is wrong, the accounts are renumbered in multiples of 10 counting down to 10, and
  only accounts whose value changes are written. This is not a minimal set of moves: when the soonest account's week
  resets it drops to the bottom and every other account moves up, so a weekly rotation usually rewrites the whole pool.
- After writing, the pass re-reads the accounts and fails unless every managed account reports its planned priority.
  Writes are sequential; a failure stops the remaining writes and leaves earlier ones in place for the next pass to
  reconcile.
- If any managed account's usage lookup fails, nothing is written and the pass fails, naming the accounts. A partial
  picture could promote the wrong account. The consequence: one enabled account whose login no longer works freezes the
  pool's priorities until it is disabled or logged in again.
- A failed pass never ends the loop; it is reported and the next wake tries again. Only an invalid `--url` or an unset
  `HOME` stops it, at startup.
- If the management API rejects the key (HTTP 401), the monitor stops calling CLIProxyAPI until the key file holds a
  different key; within a pass, no further call is made once the key has been rejected. CLIProxyAPI bans an address from
  its management API for 30 minutes after five failed keys, loopback included, so retrying a stale key every wake would
  keep the web panel locked out from that address indefinitely. The key file is re-read on every wake, so a fixed key
  takes effect within one interval.
- Each pass prints one entry per account (priority change, weekly and 5-hour usage with reset times, flags), a summary,
  and the next wake time; under systemd this is the journal.
- Each pass appends one JSON line to `~/.local/state/kd/cli-proxy-api-monitor.jsonl`, including failed and paused
  passes, so the log is also the usage history `overview` charts. Every line carries a schema version `v`; readers skip
  lines with a version they do not know. A line holds the observations, the plan, the writes, the flags, any error, the
  `burn` override as seen (with whether it was active and matched an account), and CLIProxyAPI's raw quota signals for
  each account. The log is created mode `0600` in a `0700` directory. It holds account names and emails, CLIProxyAPI's
  status messages, and the first 200 characters of error responses, never keys or tokens. It is appended to forever;
  rotate or trim it yourself if that matters. The path is fixed and does not follow `XDG_STATE_HOME`.
- Flags point out states worth a look without changing the plan. Only quota cooldowns count for them; CLIProxyAPI's
  cooldowns of single models after errors do not. `cooldown_outlives_reset`: a quota cooldown runs more than 15 minutes
  past the later of Anthropic's two reset times, where a window that has not started counts as available now; this is
  the signature of an upstream bug where accounts stay blocked after their quota recovers. `blocked_with_quota`: a quota
  cooldown is active while Anthropic reports headroom in both windows; can be transient. "Quota back" means the reset of
  the last exhausted window, or, when neither window is exhausted, the later of the two resets. Per-model quota
  cooldowns count too, so a per-model weekly cap (which kd does not track) can raise a flag while both tracked windows
  look fine. `weekly_exhausted` and `five_hour_exhausted`. The first two are also printed as warnings.
- `--url` defaults to `http://127.0.0.1:8317`. Plain HTTP is accepted only for the hosts `127.0.0.1`, `localhost` and
  `::1`, and a URL with credentials in it is refused outright, so the management key never crosses a network
  unencrypted; use HTTPS or an SSH tunnel. Proxy environment variables (`HTTP_PROXY` and friends) are ignored.
  `--key-file` defaults to `~/.config/cliproxy/secrets.env` and accepts either that file's `CLIPROXY_MANAGEMENT_KEY=`
  line or a file holding only the key. `HOME` must be set.

### kd cli-proxy-api monitor enable | disable | restart

- `enable` installs `~/.config/systemd/user/kd-cli-proxy-api-monitor.service`, which runs `monitor run` with no flags
  from the absolute path of the `kd` binary that ran `enable`, so the daemon uses the default key file. It reloads the
  user manager, enables the unit, and restarts it. Rerunning it is how to point the unit at a different binary. The unit
  restarts the monitor 60 seconds after any exit, indefinitely.
- `enable` turns on linger for the user when it is off, so the monitor starts at boot and survives logout. `disable`
  leaves linger alone.
- `enable` refuses, changing nothing, when no systemd user manager is reachable: no `systemctl` (macOS, most containers;
  run `monitor run` under another supervisor there), or no user session bus (a `su` or `sudo -u` shell; log in as the
  user directly instead). The message quotes systemctl's own error.
- `enable` also changes nothing when turning on linger fails; linger is handled before the unit is installed.
- `restart` restarts the monitor after `kd cargo scode update` (or any upgrade of `kd` in place), so it runs the new
  binary; that is the upgrade path. It reloads the user manager first, so an edited unit file is what restarts. It
  refuses, naming the unit path it checked, unless the unit is installed and enabled: it never starts a monitor that was
  never set up or that was disabled by hand. Like `enable`, it refuses when no systemd user manager is reachable. It
  never rewrites the unit. When the unit file's `ExecStart` line does not run the `kd` invoking `restart`, it says so
  and points at `enable`, also as part of the error when the restart fails. Success means systemd started the binary;
  the report names the journal to check that it keeps running.
- `disable` stops and disables the unit and removes its file. With no unit file installed it reports that and does
  nothing else.
- The monitor's output goes to the journal: `journalctl --user -u kd-cli-proxy-api-monitor -f`.

### kd cli-proxy-api burn EMAIL | --clear

NOTE: This is the manual escape hatch for draining one account out of order, typically to use up its week before
pressing a banked limit reset on it, which restores the weekly limit without moving the account's weekly schedule.
Whether that is worth it depends on the week ahead, which only the user knows.

- `burn EMAIL` makes the monitor give the Claude account with that email (any letter case) the highest priority until
  that account's next weekly reset, or for a week from now if its weekly window has not started. At most one account is
  burned at a time; a new `burn` replaces the previous one and says so. Once it ends, the account falls back into reset
  order on its own.
- `burn --clear` removes the override. Clearing when none is set is not an error.
- The override is stored in `~/.config/kd/cli-proxy-api-monitor.toml`, which the monitor reads on every wake and
  watches, so a change takes effect within seconds. Hand edits are honoured the same way (`until` is a quoted RFC 3339
  time); a file that does not parse, including one with an unknown key, is reported by the monitor and ignored.
- `burn EMAIL` reads the monitor's latest log record and does not contact CLIProxyAPI. It refuses, changing nothing,
  when the log has no record, when the latest record is more than 30 minutes old (the monitor appears not to be running,
  and the expiry would come from stale data), when the latest pass failed before seeing the accounts (it says why), when
  the email names no account in it, names an account that is disabled or not a Claude account, or names one whose usage
  lookup failed in that record. The reported end time is in local time.
- Burning only changes priorities; how established sessions follow them is up to CLIProxyAPI's routing. With session
  affinity on, a session already bound to another account may stay there, so the switch can lag until sessions turn
  over.

### kd cli-proxy-api overview [--recent]

- Shows the pool's state from the monitor's log and burn override, without contacting CLIProxyAPI: when the monitor last
  ran, the last pass's error or pause, the burn override, and for each enabled Claude account its priority, weekly and
  5-hour usage with reset times, and flags. A failed usage lookup (often a dead login, which blocks all priority writes)
  is called out on its account. Disabled Claude accounts are listed by email.
- When the latest pass saw no accounts (paused, or failed before listing them), the accounts and charts come from the
  newest pass that did, and the output says when that was. A priority is shown as planned only when that pass finished
  without error; otherwise it is the value the pass found.
- Warns when the latest log record is more than 30 minutes old, since the monitor then appears to have stopped.
- Charts each account's weekly-quota consumption, in percent of that account's own weekly quota, one bar per bucket. By
  default each account's chart covers its current weekly window, from the rollover that started it to the one that ends
  it, plus about 21 hours (an eighth of a week, as close as the grid allows) on either side, in 4-hour buckets on the
  local clock (starting at midnight, 04:00, and so on, also across daylight-saving changes). Bars widen when the
  terminal has room. When it is too narrow for the whole range, the chart is cut so that now stays on it: the end of the
  range is kept when now is within reach of it, otherwise the chart ends a little after now. An account whose week has
  not started, or whose recorded reset has already passed (the accounts come from an older pass), shows the last week
  and 42 hours ahead. `--recent` instead fills the width with 15-minute buckets ending now. Local midnights, and every
  third hour in `--recent`, are marked under the chart where the labels fit.
- In the default view, both rollovers are marked by periwinkle vertical lines and now by a thin white one, each with a
  tick on the axis and, on a line of their own below the dates, a label whose marker glyph sits in the same column. A
  label is shortened when it would run into the next marker. When now shares a column with a rollover, the rollover's
  line is drawn and the labels are joined. Markers are drawn only where the chart is empty, so no bar is hidden. The
  bucket in progress is drawn white: a thick white bar is use in progress, the thin line on the dotted baseline means
  none yet. Buckets after now are blank. `--recent` has no markers.
- To the right of each chart, gauges show the account's current weekly and 5-hour usage as bars with the percentage
  spelled out, yellow from 80% and red from 95%; only an exhausted window draws a full bar. A reading whose window has
  reset since it was taken shows as `?`. The gauges start in the same column for every account, and are left out when
  the terminal is too narrow for them beside a whole week with its margins (below 94 columns), in both views; the
  account's header line carries the same numbers. In the default view all accounts share one bucket width.
- Consumption is derived from utilization snapshots. A weekly rollover or a pressed limit reset (utilization falling
  while the reset time stays) starts a new window rather than counting as negative use. A bucket's consumption is the
  difference of cumulative consumption at its two edges, each interpolated linearly between the last snapshot at or
  before the edge and the first after it, so a snapshot falling just inside or outside a bucket shifts it only
  proportionally. A bucket with an edge before the history starts, or inside a gap of more than 40 minutes between
  snapshots (the monitor was down), has no data and is left blank, while observed buckets sit on a dotted baseline (`·`)
  where too little was used to draw a bar. After the last snapshot, while it is under 30 minutes old, nothing new has
  been observed, so the bucket in progress shows the consumption seen so far. Consumption between the last snapshot of a
  week and its reset is not observed.
- Both the usage lookups (whole percents) and CLIProxyAPI's quota signals (two decimals, refreshed only when the account
  serves traffic) feed the chart.
- Only the last eight days of the log are read.
- `--privacy` names accounts "Account 1", "Account 2", and so on, numbered in the order the output shows them, instead
  of by email, for screenshots and shared screens. It covers every place an account appears, including auth file names
  in quoted error messages, matching addresses whole and ignoring case. Any other address is shown as `<email>`, and the
  home directory as `~`.
- Output is colored only on a terminal and when `NO_COLOR` is unset or empty; otherwise it is plain text at 100 columns.

## kd devbox

NOTE: This is a solo-developer convenience for bootstrapping disposable environments and moving a stateful instance. The
box can be anything that runs Ubuntu, can be reinstalled out of band, and comes back reachable over SSH with a public
key you supplied (a hosted VM with a reinstall button is the typical case, but nothing depends on that). It is
deliberately not a provisioning framework. The deterministic code is kept small on purpose, and mechanical work on the
target is done by a Codex agent running on that target; see `SPEC_impl.md` for the division of labor. This section
describes only what the user sees.

`kd` never wipes anything. Create or reinstall machines by hand. Hermes is currently the only migrated application
state. Repositories are cloned from GitHub, not copied: local files, uncommitted changes, unpushed commits, Docker
volumes, and other application state are not backed up. OpenCode and Muse credentials come from the controller. Codex
and Claude on the target have no login of their own and reach models only through the target's routers; the controller's
Codex login is lent to bootstrap's setup agent for the length of a run and taken back afterwards.

`suspend → backup → resume` returns the services to operation and leaves a new archive.
`suspend → backup → bootstrap
--restore NAME` moves the instance to an explicitly selected target, leaving the source
suspended. Bootstrap never contacts or suspends the source, so the operator must keep it suspended to avoid two active
copies.

Terms used below:

- The **controller** is the machine `kd devbox` runs on, in practice your laptop. It is the one machine that survives
  the reinstall, so it is where Hermes archives land, where the agent CLI credentials bootstrap copies or lends to the
  devbox come from, and where prompts are answered. It is never the box being rebuilt.
- An **instance** is the stateful application described by a named profile. Its current machine is the **source**. The
  **target** is the explicit SSH destination bootstrap writes to. A target need not replace any existing machine. A
  **rehearsal** is an explicit `--rehearsal` restore that leaves restored services disabled and stopped.

### Profiles

- `backup`, `suspend`, and `resume` require `--profile <name>`, even when only one exists. Scratch bootstrap needs only
  shared settings; `--restore NAME` selects a stateful profile when restoring.
- Profiles live in `$XDG_CONFIG_HOME/kd/devboxes.toml`, falling back to `~/.config/kd/devboxes.toml`. The file holds
  identity only and no secrets, so its permissions are not checked. Shared settings and optional named instances:

  ```toml
  [bootstrap]
  user = "scode" # default intended user on a target; source login default too
  public_key = "~/.ssh/id_ed25519.pub" # controller key to authorize on the box; ~ is expanded
  repos = ["scode/kd", "scode/voice"] # GitHub owner/name, each cloned to ~/git/<name>

  [devbox.NAME]
  host = "203.0.113.5" # current source for backup, suspend and resume
  hostname = "devbox" # archive identity and default hostname when restoring
  backup_dir = "~/devbox-backups" # controller archive directory; ~ is expanded
  # user = "other" # optional source login override
  ```

- Nothing privacy-sensitive (IPs, hostnames, usernames, key material) is compiled into `kd`; package and tool
  preferences are. Two things are deliberately in the second group even though they look like identity, and should not
  be "fixed" into profile fields: the target timezone (`America/Los_Angeles`), and the two repos `scode/dotfiles` and
  `scode/voice`, which are always cloned whether or not `repos` lists them because the dotfiles installer is what
  configures the box. This tool has one user.
- Move `user`, `public_key`, and `repos` from the old per-box format into `[bootstrap]`; remove per-box `public_key` and
  `repos`. Unknown fields fail rather than silently changing their meaning. No local config is migrated automatically.

### kd devbox backup --profile NAME [--yes]

- Checks the profile and creates its backup directory if needed. Agent credentials are not required.
- Prints a read-only preflight from the devbox — running agent processes, tmux sessions, and which `~/git/*` repos are
  dirty or have unpushed work — then asks "ok to proceed?". `--yes` skips the question but still prints the report. That
  question is the whole attestation; nothing is enumerated or waived item by item.
- Takes a full `hermes backup`, pulls the archive into the profile's backup directory, checks that its SHA-256 matches
  the one computed on the devbox, sets it to mode `0600`, and deletes the copy on the devbox. An incomplete archive is a
  failure, not a warning.
- Never stops or starts services, including on failure. Suspend first for a consistent migration backup. A live backup
  can fail if Hermes reports an incomplete archive (including skipped live sockets); suspend and retry rather than
  treating that archive as a complete move. `--keep-running` is removed because state preservation is unconditional.
- Prints the archive path and source `hermes --version`. It does not imply that the source is suspended or safe to wipe.
- `kd` never deletes, rotates, or prunes archives on the controller.

### kd devbox suspend --profile NAME

- Stops the Hermes gateway and dashboard without taking a backup. Already-stopped services are acceptable, but a
  surviving process or failure to verify suspension is an error. This suspends current operation; it does not disable
  service startup after a reboot. Keep the source stopped and do not reboot it during a move.

### kd devbox resume --profile NAME

- Starts the Hermes gateway and dashboard on the source again. This is the inverse of `suspend`, not a restore command
  or a required step after successful bootstrap.

### kd devbox bootstrap --target [USER@]HOST [--hostname NAME] [--restore PROFILE] [--rehearsal] [--plain-ssh] [--enroll-tailscale]

- Starting state, which is the premise of the whole command: a minimal Ubuntu LTS install that is already up, has
  outbound internet, and accepts an SSH connection from the controller, either as `root` or as the intended user with
  passwordless `sudo`. That is what a provider's reinstall or a freshly created ubiworker leaves behind, and it is all
  bootstrap assumes. Bootstrap does not install the OS, does not create or power on the machine, and does not need the
  intended user, hostname, packages, or anything else to exist yet. Everything from that state to a working devbox is
  bootstrap's job.
- Configures that target from shared settings: real user with passwordless sudo, full OS upgrade (rebooting if the
  upgrade asks for it), timezone `America/Los_Angeles`, SSH hardening (key-only, no root, no passwords), default-deny
  inbound firewall with SSH and the Tailscale interface allowed, unattended security updates without automatic reboot,
  the development toolchain and CLIs, every repo in the shared manifest cloned as a colocated Jujutsu repo,
  `scode/dotfiles` installed via its own installer, passwordless key-based `ssh localhost`, the four agent CLIs
  installed (OpenCode and Muse authenticated from the controller's caches, Codex and Claude wired to the local routers
  with no login of their own), and `gh` authenticated. From scratch no archive is required or placed, and no Hermes
  components are installed or probed. `--hostname` is required from scratch; a restore defaults to the profile hostname,
  with an explicit override allowed. Archive selection always uses the source profile hostname.
- `kd` itself is installed for the user with `cargo install --locked --git https://github.com/scode/kd`, tracking the
  repository's default branch rather than a release and building the dependency versions in its committed `Cargo.lock`.
  `kd cargo scode update` then updates kd to the latest commit on that branch. Rust tools installed this way are a
  compiled-in list, like the other package choices.
- Tensorlake's standalone CLI (`tl`) is installed with its official shell installer and available on the login shell's
  PATH. Bootstrap does not log in to Tensorlake or copy its credentials; the probe checks `tl --version` without
  requiring cloud access.
- The target is required and never inferred from a source profile. A bare host uses `[bootstrap].user`; an explicit user
  overrides it. `root` cannot be the intended user; bootstrap falls back to root to create a missing account. SSH
  aliases and `ssh://USER@HOST:PORT` destinations are supported. Existing SSH authentication must work; the shared
  public key is authorized during seeding, not forced as an SSH identity file.
- A tailnet peer uses `tailscale ssh`; otherwise, or with `--plain-ssh`, use ordinary SSH. Scratch bootstrap and
  rehearsals use the user's SSH configuration and host-key handling. A non-rehearsal restore over ordinary SSH asks for
  console confirmation of the destination's SHA256/MD5 fingerprint and uses a temporary per-run known-hosts file, since
  a replacement may reuse an address with an old key. SSH aliases and ports are resolved before scanning. Restore
  destinations using a proxy must also be directly reachable by `ssh-keyscan`. The completion reminder names
  `ssh-keygen -R`; the user handles any stale key in their own known-hosts file. Tailscale authenticates its own peers.
- `--rehearsal` requires `--restore` and conflicts with `--enroll-tailscale`. Like every bootstrap, it first tries the
  intended user and falls back to root if that login fails, provisioning the user, key and passwordless sudo. An
  existing user login needs passwordless sudo for setup. Hermes and its dashboard are restored without enabling or
  starting them, so they cannot compete with the source. It has no kd prompts; SSH may still require authentication or
  host-key acceptance.
- If `gh` on the target is unauthenticated, a rehearsal copies the controller's `gh auth token`; other runs prompt for a
  new classic token using the prefilled URL (scopes `repo`, `workflow`, `read:org`, `gist`). Authenticated reruns skip
  token collection. The controller's Codex, OpenCode and Muse credentials must exist locally before connecting. Claude's
  is not needed.
- The controller's Codex login (`~/.codex/auth.json`, a ChatGPT login) is lent to the target only for bootstrap's own
  agent runs and probe, then written back if the target refreshed it and deleted from the target. Its refresh token is
  single-use, so two live copies eventually break each other, which has already broken a controller's login once.
  Bootstrap therefore refuses to start when the login's access token expires within 24 hours, since Codex refreshes only
  near expiry and that margin keeps both copies from refreshing mid-run. The fix is `codex login` on the controller. If
  a run fails, bootstrap still takes the login back when the target is reachable; otherwise the next run does, before
  lending it again. The target's copy is written back only when it belongs to the same account and its access token was
  issued after the controller's, so a `codex login` on the controller during the run wins. Only the tokens are copied
  back, never the rest of the target's file. Keep Codex sessions on the target and the controller closed during
  bootstrap, like Claude sessions.
- `--enroll-tailscale` opts into installation, enrollment and its probe check. Existing enrollment is preserved. Before
  the agent phases, an unenrolled target prompts to free the intended hostname if replacing a stale device. At the end
  it prints the browser login URL and waits up to ten minutes. Enrollment is untagged, non-ephemeral and without
  Tailscale SSH. Without the flag, bootstrap neither installs nor changes Tailscale enrollment.
- A running Hermes gateway on the target means a live devbox that was not reinstalled. A non-rehearsal restore asks
  before continuing, because a previous attempt may already have restored Hermes; a rehearsal or scratch bootstrap
  refuses outright. Failure to check for a process is an error. Directory existence is never a guard: every phase is
  idempotent, so the recovery for any failure is "fix or ignore, then rerun the whole command". There is no partial
  resume.
- Idempotent reruns still execute setup and may perform upgrades or expensive agent work. A restore rerun also reimports
  application state as described below; it is not a way to preserve work accumulated on the target.
- The GitHub token and the agent auth files are placed on the target as mode `0600` files for the agent to consume; the
  token file is deleted once `gh` has it. They are never passed as arguments or logged. A claude.ai login left on the
  target by an older bootstrap (`~/.claude/.credentials.json`) is deleted, including one created there by hand.
- Bootstrap reads the controller's global Git `user.name` and `user.email`, including global config includes, from
  outside the invoking repository. Both must be nonempty single-line values; a missing value or read failure aborts
  before SSH. Only these two fields are copied to the target user's global Git config, replacing existing defaults.
  Other Git settings and repository-local identities are preserved. No identity is inferred from GitHub login.
- After wiring Claude to CLIProxyAPI, bootstrap verifies that Claude reports itself authenticated with the proxy token
  and marks first-run onboarding complete on the target. Authentication alone does not prevent interactive startup from
  asking for login again. Existing settings and project trust decisions are preserved; the controller's global Claude
  settings are not copied. Malformed or symlinked target configuration is refused rather than overwritten. Keep
  interactive Claude sessions closed during bootstrap so they cannot race the configuration update. Authentication or
  configuration errors in this step fail bootstrap.
- Codex uses the official shell installer, and the login shell must run that installation. This is a deliberate
  feature-compatibility choice: QR-code remote control requires Codex to be running from the official installation;
  Homebrew is not an equivalent substitute. Bootstrap reruns the installer even when a Codex binary already exists, so
  rerunning bootstrap migrates the old direct-download installation too. The probe reports when another Codex
  installation takes precedence on PATH.
- Every bootstrap installs two local subscription routers as Docker Compose services and makes them the only way plain
  `codex` and `claude` on the target reach a model: codex-lb for Codex and CLIProxyAPI for Claude. A target where Docker
  is not usable by the user fails bootstrap, since without the routers neither CLI would work. Both listen on loopback
  only, on fixed ports: codex-lb on 2455 (dashboard and proxy) with its ChatGPT OAuth callback on 1455, CLIProxyAPI on
  8317 (proxy and management UI) with its Claude OAuth callback on 54545. The ports never change between runs, so a
  controller-side tunnel script can hardcode them. A fresh target ends with healthy routers that hold no accounts;
  bootstrap does not log accounts in. It ends by printing the SSH tunnel command forwarding all four ports and where to
  log in. Until accounts exist, plain `codex` and `claude` requests on the target fail, and there is no native fallback.
  Bootstrap's own setup agent and the probe's Codex request bypass codex-lb with `codex -c 'model_provider="openai"'`
  and the lent login.
- Router client wiring changes only what it needs. Claude gets `env.ANTHROPIC_BASE_URL`, `env.ANTHROPIC_AUTH_TOKEN` and
  `promptCacheTtl = "1h"` in `~/.claude/settings.json` (created if missing, then mode `0600` because it holds the proxy
  key). The one-hour main-conversation cache TTL is set on every bootstrap, replacing any existing value while
  preserving unrelated settings. Codex gets `model_provider = "codex-lb"` and a `[model_providers.codex-lb]` table in
  `~/.codex/config.toml` (created if missing), with `requires_openai_auth = false` so Codex does not ask for a local
  ChatGPT login that codex-lb would ignore anyway. Codex is configured to discover current model metadata through the
  router once accounts are available, rather than relying only on the catalog bundled with its installation. Reruns
  remove the old `model_catalog_json` file override; the referenced file is left alone. Model and context limits are not
  hardcoded by bootstrap. Its static `http_headers` include `x-openai-actor-authorization = "codex-lb"` so Codex keeps
  native image generation and editing eligible with that login-skipping provider. This marker is not a secret, login
  credential or image entitlement. Existing headers are preserved; a matching actor header keeps its casing and value,
  and an empty value is repaired. A different nonempty actor value, a non-string value or multiple case-insensitive
  matches fail bootstrap rather than being overwritten. Existing provider bearer credentials, environment-key settings
  or command authentication are preserved. Header-only Authorization credentials cannot be migrated automatically
  without overriding authentication; bootstrap refuses that configuration before writing and asks the user to configure
  provider authentication explicitly. When an existing Codex config changes, its previous contents are saved to
  `~/.codex/config.toml.kd-backup` with mode `0600`; an unchanged config leaves the backup alone. Other settings,
  including the Codex model and reasoning effort, are preserved. If `~/.config/cliproxy/secrets.env` is lost while the
  `cliproxy-data` volume keeps its config, bootstrap fails and says how to recover rather than generating keys the proxy
  would reject. Symlinked or unmergeable files fail bootstrap rather than being replaced. OpenCode and Hermes are not
  pointed at the routers.
- Reruns keep router state: accounts, settings and history in the `codex-lb-data` and `cliproxy-data` volumes,
  CLIProxyAPI's `config.yaml`, and its generated keys in `~/.config/cliproxy/secrets.env`. Compose files and image pins
  are kd's and are rewritten on every run, so a rerun with a newer kd can upgrade a router. codex-lb database migrations
  may make that one-way. Router state is not backed up or migrated; a new box needs its accounts logged in again.
- Timezone setup uses `America/Los_Angeles` zoneinfo, including daylight-saving transitions, rather than a fixed UTC
  offset. `/etc/localtime` must match that zone's data, and `/etc/timezone`, when present, must name the same zone.
  Releases that no longer use `/etc/timezone` need not create it. A running systemd host must report the same timezone;
  its query failures cannot be hidden by falling back to a text file. The probe also reports an inherited `TZ` value
  other than `America/Los_Angeles`, including an explicitly empty value. Bootstrap does not silently rewrite existing
  user timezone overrides. Application-specific and container timezone settings are outside the host setup contract.
- Bootstrap sets `fs.inotify.max_user_instances=1024` immediately and persistently across reboots so development tools
  can open more inotify instances per user. Hosts that prevent applying the setting are reported in the system phase's
  Workarounds section; persistent configuration is still written where possible.
- With `--restore`, Hermes is restored from the newest archive in the backup directory whose name carries this profile's
  hostname, so two profiles can share a backup directory. A rerun re-imports that archive and discards whatever Hermes
  state the previous attempt accumulated. Outside a rehearsal, its gateway and loopback-only dashboard are enabled and
  started.
- Ends with a probe report printed as is: hostname, timezone, `gh auth status`, repo count against the manifest,
  `ssh localhost`, Docker as the user, Tensorlake CLI availability, kd installed from its GitHub repository, Claude's
  onboarding flag, one real request through Codex (past codex-lb, on the lent login) and Muse (Claude has no login to
  test before router accounts exist; OpenCode is installed but not probed), router health, loopback-only router
  listeners, CLIProxyAPI's client-key check, and the Codex and Claude router wiring (including the Codex actor marker
  and login-skipping and model-discovery settings). It does not check router accounts, fetch a live model catalog or
  generate or edit images. Restores additionally check Hermes gateway state and, outside rehearsals, dashboard
  reachability. Tailscale is checked only with `--enroll-tailscale`. Probe failures are reported, never fatal: bootstrap
  exits 0 once the probe has run. After the probe, each agent phase's final message is printed whole, which is where the
  agent lists anything it had to work around, even when the run succeeded.
- After a rehearsal the worker is left running for inspection with a reminder that it holds real credentials (the GitHub
  login, OpenCode's, Muse's and Hermes's); `kd` does not destroy it.
- Manually starting restored services after a rehearsal leaves the rehearsal's safety conditions. If the source is still
  active, both copies can process work and diverge; rehearsal provides no isolation for that concurrent operation.
- Logging goes to stderr. There are no log files, receipts, or run records.
- The old bootstrap `--profile` and `--no-hermes` flags are removed. Restore is explicitly opt-in with `--restore`.
- If there is no terminal, the GitHub token is read as one plain line from stdin instead of the hidden prompt, so a
  scripted real run can pipe `y` for the fingerprint and then the token.
- Not in scope: triggering the reinstall through a provider API, Hermes version pinning or same-version restore, archive
  retention, deleting Tailscale devices, migrating anything beyond the Hermes archive and the OpenCode and Muse auth
  files, logging router accounts in, backing up router state.

## kd nomac

`kd nomac instructions` prints the bundled Markdown runbook to stdout. It requires no checkout, credentials or network
access and never starts a session.

Put the NoMac API key in `~/.config/kd/nomac.key`. No vendor tools are needed. [NoMac](https://nomac.app/docs/api)
charges for ready time, including gaps between commands.

- `kd nomac start` starts a disposable Mac without attaching a persistent drive. By default NoMac stops it after
  `--max-duration 60m` or `--idle-timeout 10m`. Use `--spend-cap-cents` for a per-session dollar limit expressed in
  cents. Once ready, stdout contains just the session ID. Save it for later commands. If the wait is interrupted,
  recover the ID from stderr or `kd nomac list`. Starting again requests another Mac.
- `kd nomac start --drive NAME` mounts a writable 20 GB drive at `~/drive`, creating it empty on first use. A busy drive
  is an error. Session summaries include the attached drive name (`drive.name` in JSON). Stop waits for this Mac's save
  before reporting success. Files elsewhere on the Mac are lost. Drives expire after 30 days of inactivity.
- `kd nomac start --from NAME` mounts an independent copy of the last completed save. It cannot be combined with
  `--drive`. A missing or unverified copy is an error. Stop preserves the copy. To free it, get the task's `drive.name`
  from status, stop the Mac and run `kd nomac drive delete COPY_NAME`. Never delete the source.
- For tests of first-launch behavior, use `--ask-prompts --gatekeeper on`. For unattended tests, use e.g.
  `--permission com.example.App=accessibility,automation` or `--permission com.example.App=all`, once per bundle. These
  settings apply only to this Mac.
- `kd nomac list` shows elapsed and billable time for sessions across the account. `kd nomac status ID` inspects one
  session.
- `kd nomac stop ID` destroys the Mac and waits for confirmed cleanup. Retrieve results first. If NoMac requires
  confirmation because another key used the Mac, kd reports the conflict and leaves the decision to the operator.
- All four commands accept `--json` for a session summary (an array for `list`).

### kd nomac exec

`kd nomac exec ID [--cwd DIR] [--env NAME=VALUE]... [--timeout 10m] -- COMMAND [ARG]...` runs one foreground job. The
Mac receives each argument literally. Use an explicit shell for shell syntax. The default timeout is five minutes, and
the service limits a job to one hour.

After the job ends, kd writes its retained stdout and stderr separately and returns the remote exit code. The service
keeps up to 8 MiB and a 64 KiB tail per stream when it discards output. kd reports missing output on stderr. For
complete large logs, redirect to a file on the Mac. A timeout or an API failure is a kd error.

### Desktop

`kd nomac screenshot ID FILE` saves the Mac desktop as a JPEG. A successful capture replaces the local file. Use
coordinates from that image at its original size for `kd nomac input ID click X Y`.

`kd nomac input ID type 'some text'` types into the focused control. Use `type -- '-example'` for text starting with a
dash. `kd nomac input ID key cmd+a` sends a key chord. A failed input command can mean the reply was lost after the Mac
received the action. Check a fresh screenshot before repeating it.

### File transfers

`kd nomac push ID LOCAL REMOTE` uploads a file or the contents of a directory to the named path on the Mac. Use a fresh
remote destination. Existing files may be overwritten, and a push doesn't promise to remove stale files. To omit files
and entire subtrees by exact name at any depth, use e.g. `--exclude .git --exclude target`. Exclude symlinks and special
files. Regular file uploads carry the executable flag.

`kd nomac pull ID REMOTE LOCAL` downloads a file or directory to a new local path with an existing parent. Use a named
remote path, e.g. `results`. A directory lands directly at LOCAL. Downloads reject archive symlinks. Directory downloads
restore executable files where the archive provides Unix permissions. Individual file downloads carry no mode
information.

NoMac transfer links support up to 2 GiB per transfer. Directory uploads must fit including tar headers. Directory
downloads must fit both compressed and unpacked. Allow local temporary space for the archive.

### NoMac drives

`kd nomac drives` lists account drives, usage and capacity in bytes, attached session, version, save activity and
expiration. Use `--json` for an array of summaries. Drives can belong to other users of the account.

`kd nomac drive delete NAME` clears one drive by its current name. Verify the name first. Deletion is destructive. NoMac
refuses deletion while a Mac is using the drive. A new named drive created under the same name starts empty.
