# Use NoMac with kd

`kd nomac` gives you a disposable Mac. You can inspect the macOS environment, run a build, move files between machines,
or interact with the desktop. Run `kd nomac instructions` to read this guide offline. Use `kd nomac COMMAND --help` for
the options on any command.

## Before you start

- kd reads the [NoMac API key](https://nomac.app/docs/api) from `~/.config/kd/nomac.key`. Keep it private
  (`chmod 600 ~/.config/kd/nomac.key`). Never print the key or copy it to the Mac. No NoMac software is needed.
- A ready Mac costs money even between commands. Use `kd nomac start` with its defaults (one hour maximum, ten minutes
  idle) and stop the Mac when you're done. Only override the defaults or add a spending cap if the user or task
  specifies a limit.
- Plain start attaches no drive. Pull results before stopping the Mac. Only files under an attached `~/drive` persist.

## Keep tools across Macs

`kd nomac start --drive project-base` creates an empty drive on first use. Reopen the same name to update it. Use push
or exec to install under `$HOME/drive`. System installs and shell settings don't carry over. Never put secrets on a
template, even temporarily. Wait for `kd nomac stop ID` to finish saving before reuse.

- Keep reusable tools, dependencies and small expensive caches on the 20 GB drive. Aim for under 10 GB for faster cold
  starts. Drives expire after 30 days of inactivity. Check usage with `kd nomac drives`.
- Use the much larger local disk for checkouts, bulky build outputs and scratch files. One fresh Mac without a drive had
  about 119 GB total and 72 GB free (67 GiB). Space varies. Check `kd nomac exec ID -- df -h /System/Volumes/Data`.

### Use a drive as a project template

Here `setup.sh` installs the project tool into the directory you pass. Use the IDs printed by start for `BASE_ID` and
`TASK_ID`. The remote shell expands `$HOME` on the Mac. Start the task only after setup and save succeed. Even on
failure, stop each Mac you started and delete the verified task copy after confirmed stop.

```sh
kd nomac start --drive project-base
kd nomac push BASE_ID ./setup.sh setup.sh
kd nomac exec BASE_ID -- sh -c 'sh setup.sh "$HOME/drive"'
kd nomac stop BASE_ID

kd nomac start --from project-base
kd nomac status TASK_ID --json
kd nomac exec TASK_ID -- sh -c '"$HOME/drive/bin/tool" --version'
kd nomac stop TASK_ID
kd nomac drive delete COPY_NAME
```

`--from` makes an independent copy of the last completed save. **Stop destroys the Mac but leaves the task copy.** To
free it, use the task's `drive.name` from status as `COPY_NAME`. Verify the name in `kd nomac drives` before deleting.
Never pass the template name. Deletion clears the drive. Reopening that name creates an empty drive.

## Run one command on a fresh Mac

This Bash example prints the macOS version. The subshell stops the Mac on exit, including when the command fails.

```sh
(
  mac=$(kd nomac start) || exit 1
  trap 'kd nomac stop "$mac" >&2 || exit 1' EXIT
  kd nomac exec "$mac" -- sw_vers
)
```

## Work across multiple commands

To keep the Mac running between shell calls, start it separately. Start waits until the Mac is ready and prints the
session ID on stdout. Save it in your task notes and substitute it for `ID` below. There is no implicit current Mac.

```sh
kd nomac start
kd nomac status ID --json
kd nomac exec ID -- uname -m
```

Use `kd nomac start --help` before provisioning if you need per-app permissions, normal macOS prompts or Gatekeeper
settings. For scripts, `start`, `list`, `status` and `stop` all accept `--json`.

### Run commands and transfer files

Exec passes arguments literally after `--`. For shell syntax, invoke a shell on the Mac, e.g.
`kd nomac exec ID -- sh -c 'pwd && ls'`. Each invocation runs a separate job. Use `--cwd` and `--env NAME=VALUE` to set
its working directory and environment.

For example, to build a project with an executable `build.sh` that writes to `dist`, run these steps on the same Mac.
Confirm the files can be uploaded first. Push includes hidden files. Check for secrets and symlinks. Each `--exclude`
skips one exact name at every depth. Exclude symlinks or replace them with the intended files.

```sh
kd nomac push ID ./project project --exclude .git --exclude target
kd nomac exec ID --cwd project -- ./build.sh
kd nomac pull ID project/dist ./mac-build
```

Push and pull work with individual files and directories. Use a fresh remote destination to avoid overwriting files.
Pull needs a new local path with an existing parent.

Exec returns the remote exit code and prints output after the job finishes. Check stderr for kd errors or missing
output. Write large logs to a remote file and pull it. Even a failed command can leave useful logs and artifacts.

### Optional desktop app test

For a built app bundle, run `kd nomac exec ID --cwd project -- open ./Example.app` and wait for its window to appear.
Run these commands one at a time. Inspect the first JPEG at its original size and replace the example coordinates with
the target's pixel coordinates.

```sh
kd nomac screenshot ID before.jpg
kd nomac input ID click 620 290
kd nomac input ID key cmd+a
kd nomac input ID type 'desktop test'
kd nomac screenshot ID after.jpg
```

Inspect the result. If an input request fails, take a fresh screenshot before retrying. The Mac may already have
received the click or keystroke.

## Stop the Mac and confirm cleanup

Retrieve your files while the Mac is ready, then run `kd nomac stop ID --json`. Check that `cleanup_confirmed` is true.
If stop is interrupted, check `kd nomac status ID --json`. Cleanup can finish before a drive saves. Before reuse, verify
`drive.state` is `saved` and `drive.saved_version` exceeds `drive.base_version`. Report any cleanup conflict or
unconfirmed save separately with the session ID and drive name.

If start loses its reply, check stderr and `kd nomac list --json` before starting again. A second start requests another
billable Mac. The account may include other agents' sessions. Only stop a session you can identify as yours.
