# SPEC_impl.md

This file records implementation choices that are deliberate and easy to "fix" into something worse. `SPEC.md` is the
user-facing contract; this is the how and the why behind it. Both are binding on agents working in this repo.

## kd gh pr list

GitHub fails silently in several ways here, and each defense below exists because the failure was seen against the live
API. They are easy to "simplify" back into the bug.

Activity is fetched unfiltered, in batches of 10 PRs, separately from the search, and each timeline is checked against
its `totalCount`. When one GraphQL query loads too many timelines, GitHub silently drops event-type entries (merges,
closes, force-pushes, and so on) while leaving comments and commits in place, and returns no error. This was observed
with 20 or more PRs per `nodes(ids:)` request and with 40 or more per search page carrying timelines; the threshold
depends on how busy the timelines are, so a fixed smaller batch alone does not guarantee completeness. Filtering with
`itemTypes` looks cheaper but defeats detection: `filteredCount` (and `pageCount`) drop along with the missing entries,
while `totalCount` holds. So any tail shorter than `min(totalCount, 100)` is refetched alone, and one still short after
that is reported as `?` rather than guessed. `totalCount` is not a perfect reference: it leaves out some entry types (a
rust-lang PR returned 84 timeline entries against a `totalCount` of 46, most of the difference subscription events), so
more entries than `totalCount` is normal and accepted, and a degraded response that happens to stay at or above the
undercount would get through. Whether a tail is partial comes from `pageInfo.hasPreviousPage` instead, which is exact.

Reviews come from the `reviews` connection, dated by `submittedAt`, not from the timeline's `PullRequestReview` entries.
The timeline leaves many reviews out (on a rust-lang PR, 5 of 8, all of them review-thread replies), and it dates a
review by when it was started rather than submitted, so a review drafted over days read as days old on submission.

The first column is an age rather than a "new since you last acted" flag. An earlier version had the flag; it was
replaced because the flag raises the question of how to mark something read, and the only answers are stored state or
acting on the PR. An age needs neither, and the reader can compare it against their own memory. Do not reintroduce a
read/unread notion without the user asking for it.

The PR search uses the REST search API, not GraphQL search, even though everything else is GraphQL. GitHub's search
times out under load and returns partial results; REST marks those with `incomplete_results`, GraphQL search has no such
field and presents the partial result as complete. That was seen in practice as a PR missing from one run and back on
the next. REST results are sorted by creation time so that a PR updated mid-pagination cannot move to an already-read
page. Open and recently closed PRs are one query, `(is:open OR closed:>=DATE)`, which needs `advanced_search=true`; two
separate searches could each miss a PR that changed state between them.

The own-repo exclusion is the search qualifier `-user:LOGIN` rather than a client-side filter, so an account with many
PRs on its own repos does not page through them all to discard them.

The `closed:>=` qualifier takes only a date, and GitHub does not document which timezone it reads the date in. The
search therefore asks for one extra day and the exact 7-day cutoff is applied client-side to `closed_at`. Narrowing the
search date to the cutoff day would risk missing PRs closed in the first hours of the window.

GitHub's API also fails loudly now and then: during development one GraphQL request took about 10 seconds and came back
as an HTML error page instead of JSON. `gh` exits non-zero on that, so the command fails with an error and a rerun
succeeds. That is transient GitHub behavior, not a bug to chase in this code, and nothing retries it.

A GraphQL response with `errors` makes `gh api graphql` exit non-zero even when the errors are only per-node
`NOT_FOUND`s (a PR that became inaccessible after the search). The transport therefore hands on any JSON body regardless
of exit status, and `query_data` tolerates `NOT_FOUND` while failing on any other error.

## kd boatpool

- Locks are kernel `flock`s and never files holding a pid. The kernel releases them however the holder dies, while a pid
  has to be judged alive later and may have been reused. Lock files are not unlinked while the pool exists, or two
  processes could each lock a different inode under one name. The pool lock comes first and boat locks are only tried,
  never waited for, because a process holding a boat lock may be waiting for the pool lock. The starts lock, which all
  pools share, comes last.
- `FrozenPool` is all that `list` and `close` need, and its fields and the lock paths never change, whatever the epoch.
  A pool nobody can close leaves boats billing.
- `remote.sh` is passed to `bash -c` on every call and not installed on the boat. An installed copy could differ from
  the kd using it, for example after an update in the middle of a session.
- A sync deletes what an earlier sync shipped, from a manifest on the boat, and nothing else. Do not replace this with
  `rsync --delete` and a list of directories to protect: any list misses some project's build output, and `.gitignore`
  cannot stand in for one, because nested ignore files name things that are tracked elsewhere.
- rsync compares content and copies no times. Local times say nothing about the last build on the boat, and with them a
  changed file can look older than the output built from its predecessor.
- `boat exec` always gets `--timeout 0`, and a stream without the exit frame is never a result. Do not count on the
  client to stop the remote command. Observed with boat CLI 1.0.200: on SIGTERM, SIGINT or SIGHUP it exits 130 at once,
  without an exit frame, and the remote command was still there 0.4 s later. So kd stops the command's systemd scope
  (`kd-boatpool-*`) itself, and every step does that first, for the case that the kd before it was killed.
- The steps of `remote.sh` take turns through a lock on the boat, because one can outlive its kd. The lock must not
  reach the command, or anything a step starts: whatever keeps it open would block the boat for good. It does not keep
  the order either, so each call also writes its name to `turn` before it waits, and does nothing unless it is still the
  latest afterwards. Otherwise a sync left over from a dead kd can put an old tree back under a newer command.
- `prepare` in `remote.sh` removes all containers. Tests run the script on the local machine, so they put stand-ins for
  `docker`, `podman`, `sudo`, `systemctl`, `systemd-run` and `apt-get` first in its `PATH`. Never run it here without
  them. That once removed a developer's own containers.
- Absence from `boat list` does not drop a boat from the record, because the listing is one page. Only boat's not-found
  answer or a final state does.

## kd boatworker

- The first-boot script is the shared `worker_bootstrap::init_script::render_init_script` that ubiworkers run, called
  unchanged, with a prelude in front that re-runs the file under `sudo -n /bin/sh "$0"`. Do not fork the script into a
  boat-specific copy to drop the prelude, and do not edit the shared renderer to run its commands under `sudo` instead:
  the point is one enrollment and bootstrap sequence for both fleets, and a re-exec leaves the shared script exactly as
  Ubicloud runs it. Boat runs a setup file as `bash <relative path>` from `/home/user` (observed with boat CLI 1.0.97);
  `sudo` keeps the working directory, so the relative `$0` still resolves. `-n` makes a missing sudo grant fail instead
  of hanging on a password prompt.
- The script travels as a file (`--setup-file` pointing at a `tempfile::NamedTempFile`, mode 0600, removed when it
  drops), never as an argument. Passing the content inline would put the auth key in argv, the exposure SPEC.md notes
  for `kd ubiworker create`. Once running as root, the prelude deletes the setup file, which boat would otherwise leave
  on the sandbox readable by every local account with the auth key in it.
- `boat` is invoked without `--no-update`. Boat updates its own CLI on invocation unless told not to, and kd leaves that
  to the user (`BOAT_NO_UPDATE=1`); an update has not been seen to disturb `--json` output. Revisit if it does.
- `boat ... --json` calls go through `read_boat_json`, not xshell's `read`. With `--json`, boat prints its errors to
  stdout, and `read` discards stdout on a non-zero exit, which hides boat's message (such as "run `boat login`") and
  breaks SPEC.md's promise that boat's own error passes through.

## kd tlworker

- The `tl` login is used by reading `tl`'s credentials file (a TOML table keyed `["https://api.tensorlake.ai"]` with
  `token`, `organization` and `project`) and sending the token as a bearer token with `X-Forwarded-Organization-Id` and
  `X-Forwarded-Project-Id`, which is what `tl` 0.5.125 sends (the header names were found in its binary). Tensorlake
  documents only API keys for its REST API. Do not "fix" this into shelling out to `tl` for the token: `tl` has no
  command that prints it, and kd does not run `tl`. An API key is sent without the two headers, since the key carries
  its own project.
- The HTTP client is ureq with `http_status_as_error(false)`, so a non-2xx reply is read and its text (a plan limit, a
  taken name) reaches the user, redacted of the secret and cut to one bounded line. ureq's default turns the status into
  an error and discards the body. Every request also has an explicit timeout, because ureq 3 has none by default.
- Tests cover pure functions only (credential resolution with the file read and environment injected, reply decoding,
  rendering). There is no stub HTTP server or fake API layer; live behavior is checked against Tensorlake itself.
- `destroy` matches snapshots to workers by the snapshot's `sandbox_id` against the IDs it terminated in that run, never
  by name. Names are reused, and a snapshot of an unrelated sandbox (a template, say) must survive. Matching after the
  fact by name, or deleting every snapshot of any `tlworker-` sandbox, would be the "simpler" fix that deletes someone's
  template.
- `destroy` waits for each sandbox to reach `terminated` (or 404) before the sweep, polling `GET /sandboxes/{id}` once a
  second for up to 30 seconds, the same bound farhelm uses before its own sweep. Removing the wait makes `destroy`
  faster and lets it miss a snapshot a suspend was still writing, while still exiting 0.
- A 404 from `DELETE /sandboxes/{id}` or `DELETE /snapshots/{id}` counts as success: the thing is already gone, which is
  what the caller asked for. IDs taken from Tensorlake's replies go into URL paths only if they are plain
  `[A-Za-z0-9_-]`; anything else is refused rather than encoded, since an ID containing `/` or `..` would name a
  different resource.
- `create` runs the shared `worker_bootstrap::init_script::render_init_script` unchanged, behind a tlworker prefix that
  deletes the script file and waits for systemd. Do not fold that wait into the shared renderer: Ubicloud and boat do
  not need it, and the shared script is what all three fleets run. Do not replace the stdin-into-`mktemp` delivery with
  `sh` reading the script from stdin: a command in the script that reads stdin would eat the rest of it. The file API
  was the other option. It cannot set a mode, so it would need a mode-0700 directory made first and a separate delete;
  that works, but it is two more calls for the same result. The script runs under `sudo -n` as the image's default user.
  The process API's `user` field might run it as root directly, but that was not tried, and passwordless sudo for
  `tl-user` is what the live runs confirmed.
- The process API is reached at `https://<sandbox-id>.sandbox.tensorlake.ai`, built from the ID, because the create
  reply does not carry the sandbox URL; every sandbox observed (November 2026) reported exactly that `sandbox_url`.
- `POST /sandboxes` gets a 600-second timeout (farhelm's), not the 30-second timeout of the other calls, because with
  `wait` the request stays open until the sandbox runs. `max_pending_secs` is 480, below that timeout, so Tensorlake
  normally gives up on placement before kd gives up on the request. Only a 4xx reply counts as "nothing was created";
  treating a timeout or a 5xx the same way would hide a sandbox that may be billing.

- Without `--wait`, `create` returns once the script's process has started and its stdin is closed. That is safe because
  the process belongs to the sandbox, not to kd's HTTP connection: a live run (November 2026) saw the worker join the
  tailnet about 16 seconds after kd had exited.
- `--wait` relays the script's `kd:` lines by content, remembering which it has logged, not by counting lines already
  seen. Every read of the process output returns all of it, but not as an append-only list: in a live run the combined
  view put newer stdout lines ahead of older stderr ones, and position-based deduplication logged the same lines
  repeatedly. Each `kd:` line is distinct within a run (the enrollment attempts are numbered), so content works.

## kd cli-proxy-api

Why strict priority by weekly reset, rather than weights: using the soonest-expiring quota first never wastes more than
any other order, and CLIProxyAPI's cooldown-plus-failover already handles an account hitting its 5-hour or weekly limit.
Weights proportional to remaining quota over time to reset were considered and dropped as unnecessary. A CLIProxyAPI
scheduler plugin was rejected too: the plugin scheduler runs before, and bypasses, the built-in selector that implements
session affinity, so a plugin would have to reimplement stickiness to protect the prompt cache, and it would run as
native code inside the proxy.

API surface, all under `/v0/management` with `Authorization: Bearer <management key>`, checked against v7.3.17:

- `GET /auth-files` lists credentials with `name`, `auth_index`, `provider`, `priority`, `disabled`, `unavailable`,
  `cooldowns[{scope, model_key, reason, retry_at, http_status}]` (`null` in CLIProxyAPI's home mode),
  `next_retry_after`, `recent_requests`, and `quota` (`observed_at` plus `signals`, the `Anthropic-Ratelimit-Unified-*`
  headers CLIProxyAPI last saw on a response for the account, with two-decimal utilization fractions). Cooldowns have
  scope `credential` or `model`. Quota cooldowns carry reason `quota` or `credential_quota` (a 429 always maps to one of
  those); other reasons come from errors, such as a 12-hour per-model cooldown after an unsupported model, and are
  ignored by the flags. Per-model quota cooldowns are kept on purpose, because #5770 was reported per model. The
  disk-only listing CLIProxyAPI serves when its auth manager is unavailable has no `provider`, and kd treats it as a
  parse error rather than an empty pool. A missing `priority` is CLIProxyAPI's 0; higher wins (`highestPriorityAuths`).
- `POST /api-call` with
  `{auth_index, method: GET, url: https://api.anthropic.com/api/oauth/usage, header:
  {Authorization: "Bearer $TOKEN$", anthropic-beta: oauth-2025-04-20}}`
  is the call the web panel's Quota Management page makes. For Claude credentials CLIProxyAPI substitutes the stored
  access token without refreshing it (`resolveTokenForAuth` falls through to `tokenValueForAuth`), so the lookup changes
  nothing on the proxy. The response wraps the upstream `status_code` and `body`. The body's `five_hour` and `seven_day`
  objects carry `utilization` (percent, 0-100) and `resets_at` (RFC 3339, or `null` before the window starts). The
  endpoint is undocumented and its other fields are internal codenames, so only those two windows are parsed and the
  rest is ignored. A missing `seven_day` object is an error, because guessing would misplace the account.
- `PATCH /auth-files/fields` with `{name, priority}` updates the routing attribute before answering
  (`syncAuthFilePriorityAttribute`) and then persists the credential file, ignoring persistence errors
  (`Manager.Update`). It is the only write. The file write triggers CLIProxyAPI's watcher, which rebuilds the account
  from the file. Whether auth-level runtime state (a live cooldown) survives that rebuild is unverified; that is one
  reason writes happen only when the order is wrong.
- `GET /usage-queue` is never called: reading it removes items, so it must have a single consumer.

The fail-safe rule (any failed lookup means no writes) trades stale priorities for never acting on a partial picture;
the error names the failing accounts because one dead login freezes the pool until someone acts. Verification after
writing is a cheap end-to-end check that the value the proxy reports is the one written; it cannot detect the
persistence failure CLIProxyAPI swallows, which would surface as a reordered pool after a restart and be fixed by the
next pass. The `cooldown_outlives_reset` flag targets upstream issue #5770 (Claude accounts kept in a days-long cooldown
after quota recovery until a restart); it compares the latest quota-cooldown retry time with the moment Anthropic says
the quota is back, plus 15 minutes of margin so a cooldown ending around the reset is not reported. "Back" is the reset
of the last exhausted window (a spent 5-hour window is back at its 5-hour reset even while the week runs on, which is
exactly when a cooldown parked until the weekly reset is wrong), or the later of the two resets when neither is
exhausted. A window that has not started (`resets_at: null`, the state a stuck account ends up in because it serves
nothing) counts as available now. Flags never change the plan: acting on them (a restart clears the stuck state)
interrupts live streams, which is the operator's call.

`monitor enable` points the unit at the canonicalized path of the running binary rather than at `kd` on some PATH,
because a systemd user manager's PATH rarely includes `~/.cargo/bin`. `ExecStart` passes no flags so the daemon always
uses the default key file and URL, the setup `burn` and `overview` assume, and so no user-supplied argument has to
survive systemd's quoting rules. `RestartSec=60` exists because systemd's default 100 ms restart delay plus its
start-rate limit (five starts in ten seconds) would mark a monitor that fails at startup permanently failed within a
second. `Type=exec` makes `systemctl restart` fail when the binary cannot be executed, so `enable` reports a moved or
deleted binary instead of claiming success. The binary path is quoted with `\`, `"` and `%` escaped; `$` is not, because
systemd expands variables only in arguments, never in the program path. Linger is checked with `loginctl show-user`
before `loginctl enable-linger`, so a user who already lingers never meets a polkit prompt, and both happen before the
unit is written, so a linger failure leaves nothing installed. Every external command goes through an injected runner,
so tests pin the exact `systemctl` and `loginctl` sequence without touching the host's systemd.

`monitor restart` deliberately does less than `enable`: it never rewrites the unit, so a restart after an upgrade cannot
repoint a working setup at whichever `kd` happened to run it. "Enabled" means systemd reports the unit enabled, not just
that the file exists, so a monitor switched off by hand stays off. It runs `daemon-reload` before restarting so the unit
file and what systemd runs agree; the "runs another binary" hint compares only the file's `ExecStart` line, in the exact
form `enable` writes, so a drop-in override or a hand-reformatted line can make the hint wrong in either direction. Each
restart forgets a rejected management key (the monitor keeps it in memory only) and spends one more strike toward
CLIProxyAPI's ban if the key is still bad; restarts are rare enough that persisting the key was not worth it.

The `burn` override is a file rather than state inside the daemon so that setting it needs no IPC and survives restarts.
The monitor watches the file's directory with the `notify` crate rather than the file, because `burn` (and most editors)
replace the file by renaming a new one over it, and a watch on the old inode never fires. Events for other names are
filtered out, and a short settle delay folds the burst from one write into one pass. Access events are filtered out too:
notify's inotify backend reports every open of the file, the monitor opens it on every wake, and waking on that would
make the loop wake itself back to back for as long as a burn file exists. Passes are also spaced at least 10 seconds
apart, because other writers (an editor's autosave, a sync tool, repeated `burn` calls) can produce change events at any
rate and every pass costs a usage lookup per account. If the watch cannot be set up, or stops working because the
directory was deleted and recreated, the loop picks the change up at its next wake, since the file is re-read every
time. The burned account gets a tier of its own, keyed separately from reset minutes, so it never ties with an account
that happens to share its reset.

`burn` reads the monitor's log rather than calling CLIProxyAPI. Every record already holds each account's email, enabled
state, and weekly reset; reading it means `burn` needs no `--url` or key file that would have to match the daemon's,
cannot add a strike toward the bad-key ban while the monitor is paused, and doubles as a liveness check (a record older
than two intervals means the monitor is not running). It reads only the log's last megabyte, since the log is never
trimmed and only its newest record matters. The expiry is fixed when the burn is set: deriving it in the monitor instead
would end a burn of an account whose week had not started on the very next pass, because burning starts that week. A
burn is not cleared from the file when it expires; the monitor reports it as expired and ignores it, so the file never
has two writers.

`overview` reads only the log and the override file, never CLIProxyAPI, so it works while the monitor is paused or the
proxy is down and never adds load or ban strikes. It builds a cumulative-consumption series per account before
bucketing, because utilization resets to zero at each weekly rollover and at a pressed limit reset; differencing raw
utilization would show those as negative use. A new window is recognised by its reset time moving by more than five
minutes (reset times jitter by fractions of a second and the two sources round them differently), a pressed reset by
utilization falling more than two points within one window. Smaller drops are rounding differences between the whole
percents of the usage lookup and the two-decimal quota signals, and are absorbed by never letting the series decrease.
Quota signals are re-logged unchanged on every pass while an account is idle, so readings are de-duplicated by the
moment CLIProxyAPI observed them. A signal observed before a rollover can be logged after it, naming the old window;
weekly reset times only move forward, so a reading naming an older window than the newest seen is skipped rather than
counted as a second rollover, and a signal without a parsable reset time is dropped. Interpolation refuses to bridge
readings more than 40 minutes apart, so an outage of the monitor shows as unknown buckets instead of smooth invented
use. Bucket edges are stepped on the local clock, not in absolute hours, so they stay on midnight and every fourth hour
after a daylight-saving change. Rendering is a pure function of the records, the override, the time, the time zone, the
width, and the style, so the tests pin exact output.

The HTTP timeout is 75 seconds because CLIProxyAPI's `api-call` waits up to 60 on the upstream; timing out first would
replace CLIProxyAPI's own error with a bare transport timeout. The HTTP agent ignores proxy environment variables (ureq
honours them by default, with no loopback exemption, so a proxy would receive the key in clear text) and keeps non-2xx
bodies, because CLIProxyAPI explains its refusals there: a bad `auth_index`, an upstream failure, or a 30-minute ban of
the caller's address after repeated bad keys all look alike by status code. Base URLs are parsed as URIs and any
userinfo is refused, because naive string splitting treats `http://localhost:8317@elsewhere/` as loopback.

The monitor is a plain foreground loop rather than a timer-driven one-shot so that it can wake right after a window
reset and, later, react to a changed config file without a scheduler in between. Its one piece of cross-wake state is
the last key the management API rejected, held in memory only. The key file is re-read on every wake instead of being
watched: a directory event would fire for unrelated files in `~/.config/cliproxy` and for a rewrite with the same bad
key, and each resulting retry would count toward CLIProxyAPI's five-strike ban. The cost is up to one interval before a
fixed key is used. Only a typed management-level 401 pauses the loop; an upstream 401 from Anthropic arrives inside a
200 `api-call` response and means a dead account login, which the fail-safe rule already handles. A failed pass never
exits the process, because under systemd an exit only restarts it and replays the same failing requests.

`quota.signals` are logged verbatim and never parsed by the monitor, so a change in their shape cannot fail a pass or
affect planning; `overview` does all interpretation. They are worth logging because the usage endpoint reports whole
percents, which is too coarse for 15-minute buckets, while the signals carry two decimals. They only refresh while an
account serves traffic, which is exactly when fine resolution matters.

Testing: planning, flags, parsing, and the wake rule are pure functions tested with literal data shaped like live
v7.3.17 responses. The orchestration runs against an in-memory fake for every failure path, including the 401 pause, and
the real HTTP client runs against a loopback stub server that records method, path, auth header and body, pinning the
wire format.

## kd devbox

The terms controller, devbox, and target are defined at the top of the `kd devbox` section in `SPEC.md` and mean the
same thing here. `--target` always names the destination. "Rehearsal" means `--restore PROFILE --rehearsal`; "real run"
means a bootstrap without `--rehearsal`, whether from scratch or restoring. The intended user comes from the explicit
target user or `[bootstrap].user`, never from the source profile. `--enroll-tailscale` is independent.

NOTE: The governing constraint is size. The whole of `kd` is a few thousand lines and `kd devbox` should not double
that. Anything that hardcodes an installer command, a package name, or a distro detail into Rust is a maintenance
liability that rots the next time Ubuntu or an upstream installer changes. The Codex agent absorbs that drift; Rust owns
only what an agent cannot or must not do.

### What Rust owns and what the agent owns

Rust owns: profile parsing, SSH transport, placing secrets, phase ordering, the reboot between phases, the live-devbox
guard, prompts, the probe script, and the router setup (see "Routers"). The agent owns everything else: package
installs, hardening, toolchains, cloning and `jj git init --colocate`, the dotfiles installer, `ssh localhost` setup,
Hermes install and import, the dashboard unit, and diagnosing whatever breaks along the way. The line is "does this
touch a secret, cross a reboot, or decide whether it's safe to write to this machine?". If not, it goes in the prompt.

Small deterministic exceptions cover initial agent installation and contracts that headless agent setup cannot reliably
verify. Rust installs Codex during seeding with the
[official shell installer](https://learn.chatgpt.com/docs/codex/cli):
`curl -fsSL https://chatgpt.com/codex/install.sh | sh`, run as the target user. The installer receives
`CODEX_NON_INTERACTIVE=1` to suppress prompts and `CODEX_INSTALL_DIR="$HOME/.local/bin"` to preserve the path used by
the agent runner before login PATH is configured. Bash pipefail and an explicit failure guard prevent a failed download
from being hidden by a successful shell; installation and the explicit-path version check must pass before credentials
are placed. Run the installer on every bootstrap, including reruns with an existing binary, so the old direct-download
layout is migrated. Upstream owns architecture selection, release layout and companion binaries. A lone Codex binary
previously left the command runner missing; maintaining that layout here is no longer necessary. The probe script
hardcodes one real request per probed agent CLI (see "Probe"). A rotted probe line shows up as a failed probe item,
never as a failed run.

Codex is an explicit exception to the Homebrew preference below. QR-code remote control is the feature that motivated
this choice: it requires running the official installation, not the Homebrew distribution. Both phase prompts forbid
replacing it and require `~/.local/bin` to precede Homebrew and npm on login PATH, including after dotfiles
installation. Existing package-manager installs need not be deleted; the command a fresh login shell resolves must be
the seeded installation. The probe compares file identity with `test -ef` so symlinks work and PATH shadowing is
reported.

Rust also completes Claude's first-run onboarding after the router wiring gives Claude a proxy token, and transfers only
the controller's global Git author defaults before and after the user-space phase. Headless Claude requests missed the
interactive onboarding gate; GitHub authentication did not supply a Git author. These narrow repairs preserve unrelated
settings and keep identity values out of prompts. They do not move general package or dotfiles installation into Rust.

The agent may not: modify repository contents (repos are data, not things to fix), touch controller state, read secrets
it doesn't need, or decide the target is safe. It reports failures and workarounds in its final message; it does not
declare success. The probe provides independent checks, but covers only the behavior it exercises. The controller
operator must inspect failures and workarounds, and test interactive behavior when relevant; a successful headless
request cannot establish that interactive onboarding works. Bootstrap's zero exit status does not mean every probe
passed.

### Agent invocation

Codex runs on the target as the user, not on the controller, so a yolo agent's filesystem reach is the machine it is
supposed to configure. Invocation, with the prompt on stdin:

```text
codex exec --dangerously-bypass-approvals-and-sandbox --skip-git-repo-check \
  -m <model> -c model_reasoning_effort=<effort> -o ~/.kd-agent-last-message.md
```

`--skip-git-repo-check` is required because a fresh `$HOME` is not a git repo. The actual command also passes
`-c 'model_provider="openai"'`: bootstrap makes codex-lb the default provider, and on a rerun that default points at a
router with no accounts, so every agent run names the built-in provider and uses the Codex login kd lends for the run
(see "Secrets"). Model and effort are two constants (currently `gpt-6-sol` and `high`) so a rename is a one-line change;
a fallback model is a config change, never a silent retry. These pin only the setup agent; the user's own Codex model is
never set.

There are exactly two agent runs per bootstrap: the system phase followed by a kd-driven reboot when
`/var/run/reboot-required` exists, and the user-space phase. The reboot sits between them because the agent cannot
survive it. kd places the remaining secrets between the two runs, so the system phase sees no secret beyond Codex's lent
auth file. Both prompts run as the user and use `sudo` for system changes. Agent output streams to the controller's
terminal as it happens.

Each prompt states the goal, where the agent may write (its own home, and system paths only through `sudo` for the items
listed), the package-source preference (apt for slow-moving system tools; Homebrew for any CLI with a Linux bottle, Rust
tools included; `cargo install` for Rust tools without a bottle or marked cargo; an upstream installer where that is the
supported path; npm only when nothing else is supported), that the agent must not modify repository contents, and that
its final message must end with a section listing every step that failed and how it was worked around, or "no
workarounds" if none. Both prompts also carry a router policy: routers and their client wiring from an earlier bootstrap
are kd's, must not be modified, stopped or recreated, and may have no accounts, so the agent tests Codex through the
bypass rather than "repairing" a failing default CLI. The same policy says Codex and Claude have no login of their own:
the agent must not copy or read the lent Codex login, run `codex login` or `codex logout`, log Claude in, or send Claude
requests, and checks Claude Code with `claude --version` only. An agent "verifying" Claude by logging it in would
recreate the copied logins this design removed. After each run kd reads `~/.kd-agent-last-message.md` back and keeps it
to print whole after the probe; there is no section parsing. Nonzero exit is phase failure: kd prints that file if it
exists, then the error, and stops.

### Phase contents

These lists are what the two prompts ask for. They are preferences, not identity, so they live in code; when the
inventory changes, edit the prompt and this section together. Exact package names and install commands are usually the
agent's problem; an explicitly chosen upstream installer overrides the general package preference.

**System phase**, as the user with `sudo`:

- `apt update` and `apt dist-upgrade`, waiting on the dpkg lock rather than failing if a boot-time upgrade is still
  running (ubiworkers do this).
- Hostname from `--hostname`, falling back to the restore profile; timezone `America/Los_Angeles`. Use `timedatectl`
  with running systemd, otherwise symlink `/etc/localtime` to the named zoneinfo file. When `/etc/timezone` exists,
  follow with noninteractive `dpkg-reconfigure tzdata` to synchronize the package configuration and legacy file. Ubuntu
  24.04 removed systemd's maintenance of that file
  ([upstream explanation](https://bugs.launchpad.net/ubuntu/+source/systemd/+bug/2103839)); repeating `timedatectl`
  alone cannot repair it. Do not create the legacy file on releases that no longer use it.
- SSH: key-only, `PermitRootLogin no`, `PasswordAuthentication no`. Validate with `sshd -t` before restarting.
- UFW: default deny inbound, allow OpenSSH, `ufw allow in on tailscale0`, enable.
- Unattended security upgrades with automatic reboot disabled.
- Inotify: persist `fs.inotify.max_user_instances=1024` in root-owned, mode 0644 `/etc/sysctl.d/99-kd-inotify.conf`,
  replacing the managed file on reruns. Resolve later overrides of this key without changing unrelated settings, apply
  the file immediately with `sudo -n sysctl -p`, and verify the live value with
  `sysctl -n fs.inotify.max_user_instances`. Development tools need more instances per user; a runtime-only write would
  lose the setting on reboot. If a restricted host prevents applying it, retain the persistent configuration where
  possible and report the runtime failure in Workarounds.
- Base packages: build tools, curl, git, jq, ripgrep, tmux, tree, shellcheck, unzip, ca-certificates, `emacs-nox`, `mg`.
- Media and browser dependencies: ImageMagick, ffmpeg, Xvfb, Playwright's system dependencies, GTK/WebKit runtime
  packages.
- Docker Engine and the Compose plugin, with the user in the `docker` group.
- Toolchains: rustup with stable, Node and npm, Bun, uv, Python 3, under the user's home; Homebrew at its standard Linux
  prefix `/home/linuxbrew/.linuxbrew`, because only that prefix gets prebuilt bottles (the first rehearsal's agent put
  it under `~` and everything brew touched built from source).

**User-space phase**, as the user, after kd has placed the secrets:

- CLIs: `gh`, `jj`, `cargo-dist`, `git-cliff`, `sccache`, `trunk`, `dioxus`, `dprint`, `herdr`, `vercel`, Claude Code
  (its own installer), OpenCode, Muse. The Rust tools come from Homebrew bottles where a formula exists (`cargo-dist`,
  `git-cliff`, `sccache`, `trunk`, `dprint`), not `cargo install`: the first ubiworker rehearsals spent about 20 of the
  user-space phase's 22 minutes compiling them from source. `dioxus` has no Homebrew formula (checked 2026-09-05; an
  agent guessing `dioxus-cli` fails too) and is `cargo install dioxus-cli`. Cargo stays the fallback for any Rust tool
  without a bottle, or one deliberately moved back to cargo later.
- Rust tools from a GitHub repository (`CARGO_GIT_PACKAGES`, currently only `scode/kd`):
  `cargo install --locked --git https://github.com/<owner>/<name>` with no `--branch`, `--tag` or `--rev`, never a
  same-named crates.io or Homebrew package. `cargo install` ignores a package's `Cargo.lock` unless given `--locked`,
  re-resolving every dependency to its newest compatible release; a dependency that raises its minimum Rust version in a
  minor release then breaks a build CI never saw. `--locked` builds what CI tested, and dependency updates arrive
  through the repository's own `Cargo.lock` updates. `kd cargo scode update` keeps them current, rerunning the same
  locked `cargo install` from the recorded source. cargo-update is deliberately not installed: nothing kd runs uses it,
  and its own update check cannot reach private repositories (see `kd cargo scode update` in SPEC.md). Each repository
  must hold a single binary package whose package name is the repository name: `cargo install --git` without a package
  name needs exactly one, and the probe keys on the package name.
- Tensorlake CLI (`tl`): if missing, run `curl -fsSL https://tensorlake.ai/install | sh` as the user, following
  [Tensorlake's CLI instructions](https://docs.tensorlake.ai/sandboxes/computer-use). Use the standalone installer, not
  the Python SDK. Verify `tl --version` in a fresh login shell, fixing PATH if needed. Do not run `tl login`; Tensorlake
  credentials are outside bootstrap's transfer contract.
- `gh auth login --with-token < ~/.kd-github-token`, then delete the token file with `unlink`, then `gh auth setup-git`.
  Skip the login if `gh auth status` already passes. `unlink` rather than `rm -f` because Codex's built-in command
  policy rejects any command containing `rm -f`, even under full-access mode.
- Clone `scode/voice` and `scode/dotfiles` into `~/git/<name>` (always, whether or not the manifest lists them), then
  run `cargo run -p dotfiles -- install` from `~/git/dotfiles` twice; the second run must report zero failures. `voice`
  goes first because the dotfiles installer links the voice skill only when `~/git/voice` exists.
- Clone every repo in the shared bootstrap manifest into `~/git/<name>` over HTTPS, then `jj git init --colocate` in
  each (including `voice` and `dotfiles`). Skip clones that already exist.
- `ssh localhost`: the contract is that plain `ssh -o BatchMode=yes localhost true` succeeds. Mechanism: generate
  `~/.ssh/id_ed25519_localhost` with no passphrase, append its public key to `~/.ssh/authorized_keys`, a
  `Host localhost` stanza in `~/.ssh/config` naming that IdentityFile, `ssh-keyscan` into `~/.ssh/known_hosts`, fix
  modes. The first rehearsal's agent verified only with `-i` and the plain command failed, hence the stanza.
- Hermes, only with `--restore`: official installer; stop the gateway first if one is running (a real-run rerun can find
  one); then `hermes import ~/.kd-hermes-backup.zip --force`, then `rm ~/.kd-hermes-backup.zip` since it contains
  `.hermes/.env`; then `hermes gateway install`. Pass the start flags explicitly, because the headless default is to
  start and enable, which a rehearsal must not do: on a real run `--start-now --start-on-login`, on a rehearsal
  `--no-start-now --no-start-on-login`.
- Dashboard, only with `--restore`: a user systemd unit at `~/.config/systemd/user/hermes-dashboard.service` that runs
  `hermes dashboard --host 127.0.0.1 --port 9119 --no-open`, loads `~/.hermes/.env`, restarts on failure, and starts at
  boot via `loginctl enable-linger`. That is the contract; the unit body is the agent's, because `hermes dashboard` may
  try to build the web UI on start and needs a PATH a bare unit does not have, and the right incantation is a
  Hermes-version detail. The unit on the current devbox is a working reference. On a real run, enable and start it; on a
  rehearsal, only write it.
- Tailscale, only with `--enroll-tailscale`: install with the official script if `tailscale` is missing. Enrollment
  itself stays with kd (see the sequence), because it needs the login URL relayed to the terminal.

### Routers

Every bootstrap installs codex-lb (Codex) and CLIProxyAPI (Claude) and makes them the only way plain `codex` and
`claude` reach a model. `docker info` must succeed as the user, or bootstrap fails. There used to be a degraded path
that skipped the routers and left the clients on their copied native logins; with no native login left on the target,
that path would leave neither CLI working, so it was removed. The usual causes are no systemd (the system phase did not
start Docker) and a session without the `docker` group yet (see "Known gaps"). Any router step failure aborts bootstrap.
This is Rust-owned, deterministic setup in `routers.rs`, run before Claude's onboarding repair, because the layout is a
security contract rather than a preference, and because it generates secrets:

- Host networking with the listener pinned to `127.0.0.1` (codex-lb by an explicit `--host` in its command, CLIProxyAPI
  by `host` in its `config.yaml`). Both upstreams document Docker `ports:` publishing, which binds every interface and
  bypasses UFW, putting the proxies on the public internet; do not "simplify" back to that. Host networking also makes
  SSH-forwarded requests look like loopback, which both management layers rely on. OAuth callbacks (1455, 54545) only
  listen during a login. CLIProxyAPI's binds every interface: UFW's default deny keeps it off the public interface (host
  networking does not bypass UFW), but the `tailscale0` allow rule leaves it reachable from tailnet peers during a
  login, and a host without UFW exposes it publicly for that window.
- Images pinned by digest. CLIProxyAPI released almost daily at the time of writing; floating `latest` with
  `pull_policy: always` (its upstream compose) would move a box onto whatever shipped that morning. kd owns both compose
  files under `~/.config/codex-lb/` and `~/.config/cliproxy/` and rewrites them every run; a pin bump plus a rerun is
  the upgrade path.
- The CLIProxyAPI v8.0.36 image was checked on amd64 and arm64 for Go 1.26.10 and all eight intermediate SPKI hashes
  blocked by that Go release after the eMudhra incident. Its Debian CA package remains older; the protection is in Go's
  verifier. The pinned codex-lb image still needs a corrected upstream build: its Python client combines system roots
  with an old certifi bundle, so correcting only the host's trust store does not repair it. See
  [router trust status](docs/router-trust.md) before treating a bootstrap as incident-remediated.
- Named volumes `codex-lb-data` and `cliproxy-data`, created by kd and marked `external`, so `docker compose down -v`
  cannot delete account logins. Everything accumulated inside them is left alone, including CLIProxyAPI's `config.yaml`,
  which is seeded only when absent because its management UI edits it in place. The seed sets
  `routing.session-affinity: true`: upstream defaults it off, which rotates accounts per request and discards Claude's
  per-account prompt cache on every turn.
- CLIProxyAPI's client key and management key are generated on the target into `~/.config/cliproxy/secrets.env` (0600)
  once and reused; the seeded config is built from them. New keys are written only after the seed step accepted them. If
  secrets.env is missing but the volume already has a config, the run fails with instructions instead of generating keys
  the proxy would reject (the client key wired into Claude would then 401 on every request, on every rerun). They reach
  the config, jq and curl through shell builtins, pipes and the environment, never argv.
- Boot start comes from Docker's enabled service plus `restart: unless-stopped`; there is no kd systemd unit. A
  deliberately stopped container stays stopped after a reboot.

Client wiring:

- Claude: `env.ANTHROPIC_BASE_URL`, `env.ANTHROPIC_AUTH_TOKEN` and `promptCacheTtl = "1h"` merged into
  `~/.claude/settings.json` with jq, creating the file when Claude never wrote one. settings.json rather than a shell
  profile, because it applies however Claude is launched. The file becomes 0600 because it now holds the key. The
  dotfiles installer's `JsonManaged` merges only its own paths into this file and preserves `env` and the file mode, so
  the two coexist. Same safety rules as the onboarding repair: symlinks, invalid JSON, a non-object root or a non-object
  `env` fail. The explicit TTL avoids
  [Claude's five-minute default for API-key authentication](https://code.claude.com/docs/en/prompt-caching#choose-the-ttl-yourself)
  through the proxy, keeping the main conversation cached across longer pauses and satisfying
  [idle compaction's one-hour TTL requirement](https://code.claude.com/docs/en/settings-reference#idlecompaction).
  Reruns replace any existing TTL; the no-op check requires both proxy credentials and the one-hour TTL, so
  already-wired boxes receive the setting too. A fully configured file is left byte-for-byte unchanged. The probe checks
  all three values.
- Codex: `model_provider = "codex-lb"` plus `[model_providers.codex-lb]` (`name = "openai"`,
  `http://127.0.0.1:2455/backend-api/codex`, `wire_api = "responses"`, `requires_openai_auth = false`, and static
  `http_headers` containing `x-openai-actor-authorization = "codex-lb"`). The target has no TOML writer, so kd reads the
  file over the transport, merges with `toml_edit`, and replaces the file with a rename only if it changed. Before
  replacing an existing config, kd saves its old contents to `~/.codex/config.toml.kd-backup` with mode `0600`; a no-op
  does not update that backup. The read is framed by a sentinel line, because the transport's `bash -lc` lets profile
  scripts write to stdout. Replaced values keep their spacing and trailing comments, so a wired file is a byte-identical
  no-op; an inline `model_providers = { ... }` is converted to a standard table. The display name stays `openai` because
  other names lost remote compaction through codex-lb during the manual setup. `model` and effort are untouched.
  `requires_openai_auth` is false although the [codex-lb README](https://github.com/Soju06/codex-lb) marks `true`
  "required for codex app": the desktop app does not run on these Linux targets. With `true`, Codex insists on its own
  ChatGPT login even though codex-lb (with API key auth off) ignores the token Codex sends, and a dead login drops the
  TUI to the sign-in screen; that happened on a manually configured host on 2026-09-28. `false` alone is not enough:
  Codex still loads an `auth.json` that exists and keeps trying to refresh it, so the file must be absent, which the
  lent-login lifecycle in "Secrets" guarantees. kd writes a comment above the key saying so, and replaces the key
  together with its old trailing comment when the value was anything else; an already-false key is left alone. Remote
  compaction with `false` has not been exercised. The static actor header keeps native image generation and editing
  eligible with the login-skipping provider; without it, text requests can work while Codex withholds the native image
  tool. This is a nonsecret compatibility marker, not authentication or image entitlement. The setup and manual
  generation/edit checks are recorded in the
  [native image host setup snippet](https://snippets.scode.org/s/codex-lb-native-imagegen-host-setup/). Merge
  `http_headers` whether it is an inline table or a standard table, preserving unrelated headers. Header names compare
  case-insensitively: preserve matching values and casing, repair empty or whitespace-only values, and reject any
  different nonempty actor value rather than changing its meaning. Compare the marker after trimming whitespace.
  Non-string values and multiple case-insensitive matches also fail, avoiding ambiguous or invalid outgoing headers. The
  comment on newly written or repaired markers explains why `requires_openai_auth = false` still needs this header. Live
  model discovery also needs `[features].api_key_model_discovery = true`, the provider's explicit
  `model_catalog_url = "http://127.0.0.1:2455/backend-api/codex/models"`, and `experimental_bearer_token = "codex-lb"`.
  With no local ChatGPT login, Codex skips ordinary remote discovery; the feature, URL and bearer value enable its
  API-key discovery path. The bearer is a nonsecret marker, ignored by LB with client authentication disabled, which is
  the router's default. Preserve an existing nonempty bearer string because it may be a real client credential for
  retained router authentication settings; missing or blank strings get the marker, and non-string values fail. Command
  authentication (`auth`) already enables discovery, so preserve it without adding a bearer; reject its incompatible
  combinations with a bearer or `env_key`. A nonblank string `env_key` also enables discovery and takes precedence over
  a bearer; preserve it without adding the marker, and leave credential resolution to Codex on the target. Reject
  non-string or blank `env_key` settings without printing their values. Before adding the marker, reject static or
  environment-backed Authorization headers case-insensitively: Codex applies provider bearer authentication after those
  headers, which would replace a retained client credential. The error directs the user to configure provider
  authentication explicitly, and does not print header values. Upstream authentication still belongs to LB's accounts.
  This bearer setting and the static actor header serve separate client eligibility gates. Merge the feature table
  without discarding other features, including inline and nested tables. Remove the top-level `model_catalog_json`
  override because it supersedes remote discovery, but leave the catalog file untouched. No model metadata or context
  limits are copied or pinned. Preserve user profiles; the probe retains its legacy profile-override checks, but these
  do not establish compatibility with current Codex profile semantics. Discovery was verified with Codex 0.160.1 and
  0.162.1. In 0.160.1 the discovery feature is under development and enabling it prints a startup warning; in 0.162.1 it
  is stable and enabled by default. Older clients may still use bundled metadata. The explicit provider catalog
  suppresses the bundled catalog in these verified versions. A valid provider cache can avoid a refresh. An attempted
  refresh that fails clears the provider catalog and invalidates its matching cache; an unresolved selected model can
  still use generic fallback metadata. Failed discovery does not necessarily stop inference. Both verified clients cap
  explicit catalog responses at 1 MiB (1,048,576 bytes). Model instructions contribute to that size; catalog growth can
  exceed the cap and make every refresh fail until the response shrinks or the client limit changes. This leaves generic
  fallback metadata rather than bundled metadata, and the configuration-only probe cannot detect it. Measure the actual
  response size and remaining headroom during live validation. See the
  [Codex 0.162.1 endpoint limit](https://github.com/openai/codex/blob/rust-v0.162.1/codex-rs/model-provider/src/models_endpoint.rs).
- OpenCode is not wired: a custom provider needs a hardcoded model catalog and default model, which is model pinning
  that rots. Hermes is not touched.

The Codex bypass, used by the agent phases and the probe, is `-c 'model_provider="openai"'` with the lent login; it was
verified on 2026-09-24 by confirming that no request reached the router. There is no Claude bypass any more, because
there is no native Claude login to bypass to. The onboarding check relies on the router wiring instead: with the proxy
token set, `claude auth status` reports `loggedIn: true` via `oauth_token`.

### Transport

One function runs a script on a destination with optional stdin. Output is inherited (streamed to the terminal) by
default; a capture variant returns it for checks such as `gh auth status`, `tailscale status`, the guard, and the
preflight script; a third variant streams remote stdout into a local file and exists only for the archive pull, so the
zip is never held in memory. The script itself goes in argv under `bash -lc`; stdin is reserved for data (file pushes,
the Codex prompt). That means a `pgrep -f` pattern inside a script is visible in the argv of the shell running it, so
every such pattern uses the `[h]ermes` bracket form, which matches the process but not its own literal text.

`backup`, `suspend` and `resume` talk to the source with plain `ssh` and the user's own config and `known_hosts`. A
non-rehearsal restore over plain SSH may reuse an address with a new host key, so it uses
`-o UserKnownHostsFile=<per-run temp file> -o StrictHostKeyChecking=yes`. That file is created in the controller's temp
directory for the run, filled from the `ssh-keyscan` line the user confirmed, and discarded afterwards. The user's
`~/.ssh/known_hosts` is never touched, which is why `SPEC.md` has the `ssh-keygen -R` reminder. Every ssh invocation
passes `-o ServerAliveInterval=30`.

For `--target` the transport is `tailscale ssh` when the target host appears as a peer in `tailscale status --json`
(matched against each peer's `HostName` and `DNSName`), for the same reasons `kd ubiworker ssh` uses it (see `SPEC.md`):
the tailnet authenticates the host, so there is nothing to prompt for. Otherwise, or when `--plain-ssh` is given, it is
plain `ssh` with the user's own config and `known_hosts`, which is how a non-tailnet box such as a cloud sandbox reached
through a local tunnel becomes a target. A missing `tailscale` binary counts as "not a peer". Selection does not imply
rehearsal or enrollment. `ssh -G` resolves the hostname and port before a restore's fingerprint scan; `ssh-keyscan`
still needs direct access to that endpoint (it does not use SSH proxies).

Remote commands run under `bash -lc` so tools under `~/.cargo/bin` and Linuxbrew are on `PATH` in a non-interactive
session. Files are pushed as `umask 077 && mkdir -p <dir> && cat > <path> && chmod 0600 <path>` fed on stdin over the
same transport, streamed rather than buffered since the Hermes archive can be large. `cat` works with both OpenSSH's
pipe stdin and Tailscale SSH's socket stdin; reopening `/dev/stdin` with `install` fails on the latter. No scp. A hash
check is only done on the archive pull in `backup`; ssh's transport is the integrity check for pushes.

### Secrets

NOTE: Codex and Claude logins are not copied to targets, and the one exception (the Codex login lent to bootstrap's own
agent runs) is taken back at the end of every run. Do not "simplify" this into leaving a copy behind. A ChatGPT login
carries a single-use refresh token that rotates on every refresh, so two copies of one login share a lineage and
whichever refreshes second fails with `refresh_token_reused`. Claude's OAuth login is assumed to behave the same way; I
have not verified that, and nothing on the target needs it anyway. On 2026-09-28 that broke a controller's Codex login
after its `auth.json` had been copied elsewhere; the other copy refreshed first and was never seen again. On the target,
codex-lb and CLIProxyAPI hold their own account logins and the CLIs need none.

Bootstrap preflight resolves the controller's credentials without printing them and fails before connecting if one is
missing or unusable. Backup and service control need no agent credentials:

- Codex: `~/.codex/auth.json`, file only, and it must be a ChatGPT login (`tokens.account_id`, JWTs in
  `tokens.access_token` and `tokens.id_token`, a `tokens.refresh_token`, and an RFC 3339 `last_refresh` when present;
  the same check applies to a target copy before any write-back, so a malformed one cannot break the controller). If it
  is missing the error says to set `cli_auth_credentials_store = "file"` in `~/.codex/config.toml` and log in again;
  Codex's keyring mode is not supported because it has never been observed on the controller and its Keychain item name
  is only documented, not verified. Preflight also decodes the access token's `exp` (signature not checked) and refuses
  a login that expires within 24 hours. Codex refreshes proactively only within five minutes of that expiry, or after a
  401 (`should_refresh_proactively` in `codex-rs/login/src/auth/manager.rs` at `22a3f6d5d8`, 2026-09-23), so the margin
  keeps both the controller and the target from refreshing during a run that takes hours. A fresh token lasts about ten
  days, and `codex login` gives one.
- OpenCode: `~/.local/share/opencode/auth.json`.
- Muse: `~/.config/muse/auth.json`, but not verbatim on macOS. Muse 1.0 writes schema 1 on Linux (secrets inline) and
  schema 2 on macOS (`"storage": "keychain"`, secrets in the Keychain item `ai.meta.dev.credentials`, account `meta`, as
  a small JSON with `api_key` and `access_token`), and a Linux Muse rejects schema 2 outright. kd merges the two back
  into a schema-1 file for the target; a schema-1 file on the controller passes through unchanged.

Claude's controller login is not read at all. OpenCode and Muse logins are still copied and stay on the target; they are
not routed, and neither has shown the rotating-token problem.

The Codex login's lifecycle is in `codex_login.rs`. It is lent right after seeding, because the system phase agent needs
it, and taken back after the probe, whose Codex request uses it. Everything between those two points runs in one closure
whose result is examined only after the take-back, so a failing phase still takes the login back when the target is
reachable. When it is not (the reboot never came back, the connection dropped), bootstrap warns and the next run takes
it back before lending it again. Interrupting kd skips the take-back the same way. Both lending and taking back first
reclaim whatever `~/.codex/auth.json` the target holds: if it parses as a ChatGPT login of the same account and its
access token expires later than the controller's, the target refreshed after a 401 and now holds the only live token, so
kd writes it back to the controller's file. Reclaiming reads only the file: Codex's default credential store is `file`
(`AuthCredentialsStoreMode` in codex-rs/config/src/types.rs), and nothing bootstrap installs changes that on the target.
Comparing `exp` rather than trusting either side's `last_refresh` works because every access token gets the same
lifetime. The write-back does not import the target's file: it takes the controller's own JSON and swaps in only the
three tokens and `last_refresh`, so a tampered target file cannot switch the controller to an API key or another auth
mode. It cannot stop a tampered file carrying another account's genuine tokens under this account's id, because kd does
not verify JWT signatures; a target able to do that already holds the GitHub, OpenCode and Muse logins. The write-back
goes through a 0600 temporary file and a rename in the same directory, refuses a symlinked controller file, and refuses
if the controller file changed since kd read it an instant earlier (the compare and the rename are not atomic together,
which leaves a microsecond window kd accepts rather than locks). A copy of another account or an older copy (a box
bootstrapped before this change) is not written back. A file that is not a ChatGPT login kd can parse stops the run and
stays on the target for a person to inspect, since kd cannot rule out that it holds the only live token. A reclaim
failure of any kind leaves the target's copy in place. The reclaim reads the target's file as base64 between begin and
end markers, so output a login profile prints before or after the script cannot end up in a credential, and refuses a
symlink there. The reclaim and the following delete or overwrite are two SSH commands; a Codex process on the target
refreshing in between would lose its token, which is one more reason interactive sessions on the target must be closed
during bootstrap. After the reclaim, taking back deletes the target's file; lending pushes the controller's current
file, which is gated again in case the reclaim replaced it.

OpenCode's and Muse's files and, on restores, the Hermes archive go to the target as `0600` files between the two agent
runs. The same step deletes `~/.claude/.credentials.json` on the target, which older bootstraps copied there; it would
also delete a login someone created on the box by hand, which is intended. The GitHub token goes with them only when
`gh auth status` on the target fails, on real runs and rehearsals alike, and the agent consumes it with
`gh auth login --with-token < file && rm file`, so a rerun that skips the login never leaves a token file behind. The
token touches disk on the target briefly; it never appears in argv or logs anywhere.

After the router wiring, a deterministic shell step checks `claude auth status` for `loggedIn: true`, then merges only
`hasCompletedOnboarding: true` into the target's `~/.claude.json`. Claude 2.1.263 gates interactive onboarding on that
flag independently of OAuth state: a successful `claude -p` request does not prove interactive readiness. This belongs
beside credential orchestration rather than in the agent prompt because the agent's headless checks missed the gate on a
real bootstrap. The probe also checks the flag so request success cannot stand in for first-run state. Do not copy the
controller's global config: it carries preferences and project trust decisions unrelated to this host. An
already-complete config is left byte-for-byte unchanged. Missing config starts as an empty object; invalid JSON,
non-object JSON and symlinks fail. An update uses a mode-0600 temporary file in the same directory and renames it over
the config. This prevents partial writes, not concurrent updates by Claude; interactive sessions must be closed during
bootstrap. The script's regression tests execute real bash and jq with an isolated home and a stub Claude CLI.

### Paths and names

On the target, all under the user's home:

- `~/.local/share/opencode/auth.json`, `~/.config/muse/auth.json`: the two copied auth files, at their CLIs' native
  locations.
- `~/.codex/auth.json`: the lent Codex login, present only during a run (and after a run whose take-back could not reach
  the target).
- `~/.claude/.credentials.json`: deleted by every bootstrap; the target has no claude.ai login.
- `~/.kd-github-token`: the GitHub token, deleted by the agent once `gh` has it.
- `~/.kd-hermes-backup.zip`: the archive to import.
- `~/.kd-agent-last-message.md`: the agent's final message, one per phase, overwritten.
- `~/.config/codex-lb/compose.yaml`, `~/.config/cliproxy/compose.yaml`: kd-owned, rewritten every run.
- `~/.config/cliproxy/secrets.env`: CLIProxyAPI's client and management keys, generated once, never regenerated.
- Docker volumes `codex-lb-data` and `cliproxy-data`: router state; not backed up.
- Fixed router ports on 127.0.0.1: codex-lb 2455 and OAuth 1455; CLIProxyAPI 8317 and Claude OAuth 54545.
- `~/.config/systemd/user/hermes-dashboard.service`: the dashboard unit restore writes. `suspend` and `resume` use
  `hermes gateway stop` / `hermes gateway start` for the gateway and `hermes dashboard --stop` to stop the dashboard,
  because the source may have a hand-written unit from before kd existed. Suspend also stops the known dashboard unit
  when present so Restart=always does not undo the CLI stop. It then requires pgrep to report no gateway/dashboard
  processes in a separate SSH command after the stop shell exits. Combining those scripts makes pgrep match the stop
  command's own argv. A process-check error or surviving process fails suspension. It does not disable boot-time
  startup. Starting the dashboard uses `systemctl --user start hermes-dashboard` when that unit exists, else
  `setsid -f hermes dashboard --host 127.0.0.1 --port 9119 --no-open`, because `hermes dashboard` runs in the foreground
  and would otherwise die with the ssh session.
- The dashboard listens on `127.0.0.1:9119`; the probe curls `/api/status` there (endpoint observed on the current
  devbox).

On the devbox during `backup`: `hermes backup -o ~/hermes-backup-kd.zip`, deleted after a verified pull.

On the controller:

- The archive lands in the profile's `backup_dir` as `hermes-<hostname>-<YYYYMMDDTHHMMSSZ>.zip`. "Newest archive" in
  `bootstrap` means the newest by mtime among `hermes-<hostname>-*.zip` in that directory, so a shared directory never
  picks another box's archive.
- The per-run known-hosts file lives in the system temp directory and is removed when the run ends.

### Bootstrap sequence

1. Controller preflight, cheap and with no connections: shared settings parse; target user and hostname validate;
   `public_key` is readable; the Codex login is a ChatGPT login with at least 24 hours left, and the OpenCode and Muse
   sources resolve. Only a restore resolves a named profile and selects its newest `hermes-<source-hostname>-*.zip`. A
   hostname override never changes archive selection. Scratch bootstrap does not read a backup directory or require any
   profile.
2. Non-rehearsal restore over plain SSH only: resolve `ssh -G <destination>`, then
   `ssh-keyscan -t ed25519 -p <port> <host>`, show the key's fingerprint in both SHA256 and MD5 forms (`ssh-keygen -lf`
   and `ssh-keygen -E md5 -lf`, consoles vary), ask the user to confirm it matches the console. On yes, write the
   keyscan line to the per-run known-hosts file; on no, exit.
3. Connect as the intended user; if that fails, try root at the same destination for seeding, including rehearsals.
   Guard: `pgrep -f '[h]ermes.*gateway'` over that first connection (any user; `hermes` itself may not be on PATH yet).
   If it matches, a non-rehearsal restore asks before continuing; scratch bootstrap and rehearsals refuse outright.
   Running, not enabled, is the test, and directories are never checked, because a rerun after a partial bootstrap must
   work: on a real run the previous attempt may already have restored Hermes, and on a rehearsal Hermes is installed
   without being started.
4. Seed, idempotently, since a rerun finds everything already in place: create the user with `/bin/bash` if missing,
   install the public key if missing, passwordless sudo, prove a second connection as that user. From here on every
   connection is as the user; the root connection, if there was one, is not used again. On a ubiworker the user exists
   and there is no root, so the same seed script uses its existing passwordless sudo without creating an account. Then,
   as the user, install Codex (the one Rust-owned installer, see above). Then lend the Codex login: reclaim any copy the
   target already holds, gate the controller's file again, push it. Everything from here through the probe runs in the
   closure described in "Secrets".
5. Decide whether a GitHub token is needed: `gh auth status` as the user fails (no `gh` counts as failing). If so, a
   real run prompts for it (hidden entry on a terminal; one plain line from stdin when there is none, so a real run can
   be scripted) and a rehearsal takes the controller's `gh auth token`; otherwise no token is fetched or placed. With
   `--enroll-tailscale` only: Tailscale device prompt (free the hostname if replacing an old node, wait for Enter)
   unless `tailscale status --json` on the target reports `BackendState` of `Running` (no `tailscale` binary counts as
   not running).
6. Agent: system phase. Then, if `/var/run/reboot-required` exists and `systemctl` is available, `sudo systemctl reboot`
   over ssh, ignoring that command's own exit status since the connection drops, and poll SSH every 10 seconds for up to
   10 minutes; give up with an error after that. The per-run known-hosts file is reused because the host key survives a
   reboot.
7. Place secrets, and delete an old copied Claude login.
8. Copy the controller's global Git `user.name` and `user.email` to the target user's global Git config, then run the
   user-space agent. Read those values during controller preflight with `git config --global --includes --get`, using
   the controller home as the working directory and clearing inherited `GIT_DIR`, `GIT_WORK_TREE` and `GIT_COMMON_DIR`
   so the invoking repository cannot select the identity. Set only those keys with `--replace-all`, shell-quoting values
   rather than placing them in a prompt. Repeat after the agent because dotfiles installation can replace Git config.
   Verify the effective global values after each transfer; a write or verification failure aborts bootstrap.
   Repository-local identities and unrelated Git settings are not changed.
9. Routers (service setup, Claude settings merge, Codex config merge), then the Claude onboarding repair, whose auth
   check needs the proxy token the settings merge wrote. Any failure aborts bootstrap.
10. Tailscale (only with `--enroll-tailscale`): the agent installed it in the user-space phase; kd runs
    `sudo tailscale up --timeout 10m` with output streamed so the login URL reaches the terminal. `tailscale up` blocks
    until the browser login completes or the timeout expires, which is the whole wait; a nonzero exit is an error. The
    hostname defaults to the OS hostname; no `--ssh`, no tags, not ephemeral. Skipped when `tailscale status --json`
    already reports `Running`: on an enrolled node `tailscale up` refuses unless every non-default flag from the
    original enrollment is repeated, which would fail every rerun.
11. Probe script over SSH, while the lent Codex login still exists.
12. Take the Codex login back (reclaim, then delete it from the target), on success and failure alike. Then print the
    probe output as is and both agents' final messages. A take-back failure after a successful run fails bootstrap at
    this point, after the reports, because the login may still be on the target. Otherwise print the router login
    instructions with the fixed tunnel ports. Exit 0.

### Probe

One shell script, rendered per run because it carries expected values, run as the user, printing one line per check in
the form `<name>: ok` or `<name>: FAIL (exit N)`. Pass is exit status 0 unless stated. Checks: `hostname` equals the
resolved target hostname; independent timezone checks described below; `gh auth status`; the count of `~/git/*`
directories equals the size of the manifest deduplicated with `scode/voice` and `scode/dotfiles`;
`ssh -o BatchMode=yes localhost true`; `docker ps`; `tl --version` (no cloud credentials needed); for each git-installed
Rust tool, `cargo install --list` showing it with its `https://github.com/<repo>#` source (a crates.io install of the
same name or a fork fails this); and, on restores, a gateway process check (absent on rehearsal, present otherwise) plus
`curl -fsS 127.0.0.1:9119/api/status` outside rehearsals. `tailscale status` is checked only with `--enroll-tailscale`.
One real request per probed agent CLI: `codex exec --skip-git-repo-check -c 'model_provider="openai"' "reply ok"`,
`muse exec ok`. OpenCode is not probed: it chooses its own default model from the copied credentials, and on recent
scratch bootstraps it chose one its provider rejected, a failure that said nothing about the box and kept every report
red. Codex bypasses codex-lb because a fresh box's routers have no accounts; that line checks the installed CLI on the
lent login, before kd takes it back. There is no Claude request: the target has no claude.ai login, and a request
through CLIProxyAPI would fail on every fresh box. Router checks: codex-lb `/health`; CLIProxyAPI returns 401 on
`/v1/models` without a key and succeeds with the client key (passed to curl as a config file on stdin); `ss` shows both
router ports listening and every listener on `127.0.0.1`; Claude settings carry the router URL and the current client
key from secrets.env; Codex's effective provider (after any active `profile`) is `codex-lb` and its `base_url` is the
router's. The same check requires `requires_openai_auth = false` and exactly one static actor header, matched
case-insensitively and equal to `codex-lb` after trimming. It also requires the live catalog URL, the nonsecret
discovery bearer value (the generated marker or a preserved client credential), a nonblank environment-key setting, or
command authentication without conflicting bearer/env_key settings, the discovery feature enabled after any active
profile override, and no top-level file-catalog override. These are configuration checks: a fresh router has no
accounts, so the probe does not fetch or establish the provenance of a live catalog. Account presence and native image
generation/editing are not checked. Every check is reported; none is fatal.

Timezone checks compare `/etc/localtime` with the named zoneinfo file using `cmp`, check `/etc/timezone` if present, and
query `timedatectl` when `/run/systemd/system` exists. None can mask another's failure. Comparing zoneinfo data covers
daylight-saving rules, rather than only the current offset. An inherited `TZ` must be unset or exactly
`America/Los_Angeles`; empty is an override too. Tests execute the shell checks against isolated files and a fake
`timedatectl`, without changing the controller's timezone or process environment.

A separate Codex installation check requires the `codex` found on PATH to refer to the same file as
`~/.local/bin/codex`; a successful request through another installation cannot mask this failure.

### Backup sequence

Controller preflight (profile parses, `backup_dir` created if missing; no agent credentials); read-only preflight script
on the devbox: `pgrep -af '[c]odex|[c]laude|[o]pencode|[m]use|[h]ermes'`, `tmux ls`, and the per-repo dirty and unpushed
check below; prompt unless `--yes`; `hermes backup -o ~/hermes-backup-kd.zip`; completeness check: exit status 0,
nonzero file size, and no line containing `incomplete` in stdout or stderr. The observed live backup was a ZIP-valid
archive that Hermes called incomplete because of sockets; that remains a failure, with the operator choosing whether to
suspend and retry. Then `sha256sum` on the source, pull, compare the local hash, mode `0600`, delete the remote copy,
and print the first line of `hermes --version`. Backup never calls service start or stop, on any path. Only `suspend`
and `resume` own those decisions.

The preflight script defines "dirty" as `git status --porcelain` non-empty and "unpushed" as
`git log --branches --not --remotes --oneline` non-empty, run in each `~/git/*` directory that has a `.git`. Both are
informational; colocated jj repos are just git repos for this purpose.

### Testing

Unit tests cover profile parsing, bootstrap plan selection, CLI constraints, transport command lines, service-control
scripts and conditional prompt/probe content. Full prompt snapshots are unnecessary; tests focus on mode boundaries.
Executable shell tests cover deterministic repairs using isolated files and child-process environments. The router
service script runs against a stub `docker` that records its arguments; the Claude settings merge runs with real jq; the
Codex merge and the probe's loopback check are tested against fixture configs and fake `ss` output. Manual integration
testing uses an explicitly authorized target; it need not be a ubiworker. Follow [DEVBOX_TESTING.md](DEVBOX_TESTING.md)
for commands and evidence expectations. Consistent backup testing suspends the source first; a live backup is a separate
best-effort case. Scratch bootstrap needs no source or backup.

Rerunning against an existing target tests convergence; a fresh target tests first-run assumptions. Both execute the
whole bootstrap, and a restore rerun reimports its archive. Running one exact generated script over SSH tests that
component, not the phase ordering or the complete bootstrap. Record which level was actually exercised.

### Known gaps

- Router setup was developed against a manually installed production host and verified there only by running the probe
  and a compose `--dry-run` (no container recreate); a scratch bootstrap is the first end-to-end run. Router accounts,
  failover and long sessions are outside what bootstrap validates.
- Router images come from ghcr.io and Docker Hub (anonymous pulls, rate limited). A registry failure aborts bootstrap
  before the probe; fix or wait, then rerun.
- If the controller's SSH config multiplexes connections (`ControlMaster`/`ControlPersist`) and no reboot happened, a
  master opened before the system phase added the user to `docker` keeps the old groups. `docker info` then fails, and
  so does bootstrap, with an error naming this cause; close the master and rerun.

- Test targets and destination providers may offer different Ubuntu releases. Record the release used; success on one
  image does not establish compatibility with another. The agent absorbs installer drift.
- A rehearsal changes the worker's OS hostname in the system phase. That does not rename the tailnet node mid-run only
  because `kd ubiworker create` pins `--hostname` at enrollment; if that ever changes, the rehearsal transport breaks.
- An hours-long SSH session from a laptop is the weakest link. `ServerAliveInterval` and running under `caffeinate -i`
  are the mitigation; idempotent reruns cover the rest. Running the agent under tmux with a done-file is not planned
  unless that proves insufficient.
- A scratch bootstrap exercised copied credentials with all four agent CLIs, and Claude's interactive onboarding was
  verified after its separate repair. That is evidence for those runs, not a guarantee about future credential formats,
  token lifetime, provider support, or every interactive flow. Test the affected CLI behavior on each relevant change.
- The lent-login design (no Codex or Claude login left on the target, `requires_openai_auth = false`, onboarding checked
  through the proxy token) is covered by unit and script tests only until a bootstrap exercises it. What a live run has
  to show: interactive `codex` and `claude` start to a prompt with no login screen, `~/.codex/auth.json` and
  `~/.claude/.credentials.json` are absent afterwards, and the controller's Codex login still works.
- The 24-hour expiry gate assumes Codex's proactive refresh window stays small. If a Codex release starts refreshing
  well before expiry, both copies can refresh during a run again; the write-back then recovers only when the target
  refreshes and the controller does not.
- Tailscale SSH may not create a logind session. If Hermes user-service setup fails, inspect lingering, the user bus and
  `XDG_RUNTIME_DIR` before changing units. Scratch bootstrap does not validate Hermes service startup.
- `hermes dashboard` may try to build the web UI on every start when `npm` is on PATH and complain when it is not;
  whether the installed version needs `--skip-build` or a PATH line must be checked on the target, which is why the unit
  body is left to the agent.
- Tailscale enrollment was exercised on a scratch target. That does not validate Hermes backup/import, service startup,
  or a complete move and move-back cycle. Keep verification claims specific to the flow actually tested.

## kd nomac

- Plain start sends `access.drive = "none"` explicitly. Omitting it lets the server attach account storage. For
  `--drive`, send the name and check that the ready session actually mounted it.
- Send `access.drive_from` without `access.drive` for copies. Verify a distinct mount and the source name and version in
  the session. Stop never deletes drives. Copy ancestry doesn't tell us whether another client intends to keep the
  drive, and deletion by name can't guard against reuse. Keep deletion explicit and stateless.
- Cleanup and drive saving can finish separately. Require the stopped session's own `saved` state and a saved version
  newer than its base. An account-wide version could come from another Mac. Bound both waits together.
- The session ID is the recovery handle. Announce it on stderr before the first long poll, and never infer a target from
  the last session in a shared checkout or account.
- Project session responses onto known summary fields even for `--json`. A provider adding credentials to a response
  must not silently put those credentials in command output.

### kd nomac exec

Follow the original job ID through long polls. Never submit a second job to recover expired output. The inline 64 KiB
previews can lose bytes at UTF-8 boundaries, and a polled reply can omit the previews altogether. For each incomplete or
lossy stream read the base64 output from cursor zero, without also printing the preview.

### Desktop input

NoMac input has no idempotency key. A second click may hit a different control if the first click changed the screen.
Send the request once even on a transient failure. Capture screenshots separately so the caller can wait for the UI to
settle.

### Transfer links

Only creation of a NoMac transfer link uses the API key. The links themselves are credentials, so use a separate
anonymous HTTPS client and keep URLs out of errors, including transport error chains. An uploaded object must reach
`placed` before the next job can use it. The PUT only takes it as far as object storage.

NoMac names a folder download after the folder with an extra `.zip` suffix. Check against the requested basename so a
regular ZIP file survives a pull unchanged. Extract into private staging without links. Never let a job choose a path
outside the download tree or supply privileged file modes.

### Drive management

The drive name in DELETE is a single path segment. Reject URL syntax and the special selectors `account` and `none`.
Send DELETE once. A lost reply can mean the name is already free for a different drive.
