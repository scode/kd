//! Session ownership lives at NoMac. A local process can disappear at
//! any point, so the server enforces the limits and confirms teardown.

use super::{
    api::{self, Api},
    duration_seconds,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::Args;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

#[derive(Args)]
pub struct Target {
    /// Session ID from start or list
    id: String,
    /// Print the session summary as JSON
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
pub struct Start {
    /// Maximum session duration (e.g. 30m or 2h)
    #[arg(long, default_value="60m", value_parser=duration_seconds)]
    max_duration: u32,
    /// Stop after this much inactivity (e.g. 5m)
    #[arg(long, default_value="10m", value_parser=duration_seconds)]
    idle_timeout: u32,
    /// Limit spending on this Mac in whole US cents
    #[arg(long, value_parser=clap::value_parser!(u32).range(1..))]
    spend_cap_cents: Option<u32>,
    /// Keep normal macOS permission prompts
    #[arg(long)]
    ask_prompts: bool,
    /// Override Gatekeeper for this session only
    #[arg(long, value_parser=["on","off"])]
    gatekeeper: Option<String>,
    /// Grant permissions before first launch, e.g. com.example.App=accessibility,automation or com.example.App=all (repeat per app)
    #[arg(long = "permission", value_name = "BUNDLE=PERMISSIONS")]
    permissions: Vec<String>,
    /// Print a JSON session summary instead of the bare ID
    #[arg(long)]
    json: bool,
}

impl Start {
    /// Omitting the drive attaches account storage. A disposable test
    /// must explicitly opt out or it can modify another run's files.
    fn body(&self) -> Result<Value> {
        let mut body = json!({
            "access":{"drive":"none"},
            "limits":{"max_duration_seconds": self.max_duration, "idle_timeout_seconds": self.idle_timeout}
        });
        if let Some(cents) = self.spend_cap_cents {
            body["limits"]["spend_cap_microunits"] = json!((u64::from(cents) * 10_000).to_string());
        }
        if self.ask_prompts {
            body["access"]["prompts"] = json!("ask");
        }
        if let Some(setting) = &self.gatekeeper {
            body["access"]["gatekeeper"] = json!(setting);
        }
        for grant in &self.permissions {
            let (bundle, names) = grant
                .split_once('=')
                .context("expected --permission BUNDLE=PERMISSIONS")?;
            ensure!(
                !bundle.is_empty() && names.split(',').all(|name| !name.is_empty()),
                "empty bundle or permission"
            );
            ensure!(
                body["permissions"][bundle].is_null(),
                "duplicate --permission for {bundle}"
            );
            body["permissions"][bundle] = if names == "all" {
                json!("all")
            } else {
                json!(names.split(',').collect::<Vec<_>>())
            };
        }
        Ok(body)
    }
}

/// Only these fields may reach stdout. In particular, --json should
/// never expose credentials added to a session response by the service.
#[derive(Deserialize, Serialize)]
struct Session {
    id: String,
    state: String,
    cleanup_confirmed: bool,
    created_at: String,
    shutdown_at: Option<String>,
    ready_at: Option<String>,
    cost: Cost,
}

#[derive(Deserialize, Serialize)]
struct Cost {
    billable_seconds: u64,
}

/// Elapsed time is a property of this observation, independent of the
/// provider's billing rules. All rows of a listing share the same clock.
#[derive(Serialize)]
struct Summary {
    #[serde(flatten)]
    session: Session,
    elapsed_seconds: i64,
}

impl Session {
    /// Serde diagnostics can quote a credential in an unexpected field.
    /// Discard the cause as well as the raw response for both endpoints.
    fn decode(value: Value) -> Result<Self> {
        serde_json::from_value(value).map_err(|_| anyhow!("invalid NoMac session summary"))
    }

    /// Require the server to report the same target throughout a wait.
    fn read(mut reply: Value, id: &str) -> Result<Self> {
        let session = Self::decode(reply["session"].take())?;
        ensure!(session.id == id, "NoMac returned a different session");
        Ok(session)
    }

    /// An HTTP success only acknowledges the operation. The Mac may
    /// still be provisioning or have files awaiting deletion.
    fn wait(mut self, goal: Goal, mut poll: impl FnMut() -> Result<Value>) -> Result<Self> {
        let started = Instant::now();
        loop {
            match goal {
                Goal::Ready => match self.state.as_str() {
                    "ready" => return Ok(self),
                    "queued" | "starting" | "provisioning" => (),
                    other => bail!("session {} did not become ready (state {other})", self.id),
                },
                Goal::Cleanup if self.cleanup_confirmed => return Ok(self),
                Goal::Cleanup => ensure!(
                    started.elapsed() < Duration::from_secs(600),
                    "cleanup unconfirmed after 10 minutes, check kd nomac status {}",
                    self.id
                ),
            }
            // The API may answer immediately when a Mac has stopped but
            // cleanup isn't confirmed yet. Don't spin on that response.
            let before = Instant::now();
            let previous_state = self.state.clone();
            self = Self::read(poll()?, &self.id)?;
            if self.state == previous_state && !self.cleanup_confirmed {
                std::thread::sleep(Duration::from_secs(1).saturating_sub(before.elapsed()));
            }
        }
    }

    /// Count queue and provisioning time too. Clamp local clock skew at
    /// zero and stop counting when the Mac shuts down.
    fn summary(self, now: Timestamp) -> Result<Summary> {
        let timestamp = |s: &str| {
            s.parse::<Timestamp>()
                .map_err(|_| anyhow!("invalid NoMac session timestamp"))
        };
        let created = timestamp(&self.created_at)?;
        let end = self
            .shutdown_at
            .as_deref()
            .map(timestamp)
            .transpose()?
            .unwrap_or(now);
        Ok(Summary {
            elapsed_seconds: created.duration_until(end).as_secs().max(0),
            session: self,
        })
    }
}

impl Summary {
    fn show(&self, json: bool) -> Result<()> {
        if json {
            println!("{}", serde_json::to_string(self)?);
        } else {
            println!(
                "{}\t{}\t{}s elapsed\t{}s billable\tcleanup confirmed: {}",
                self.session.id,
                self.session.state,
                self.elapsed_seconds,
                self.session.cost.billable_seconds,
                self.session.cleanup_confirmed
            );
        }
        Ok(())
    }
}

enum Goal {
    Ready,
    Cleanup,
}

/// Report the recovery handle before waiting. Scripts capture stdout and
/// must get an ID there only if the Mac can already accept commands.
pub(super) fn start(api: &Api, args: Start) -> Result<()> {
    let reply = api.post_once("/mac/sessions", &args.body()?)?;
    let id = reply["session"]["id"]
        .as_str()
        .context("missing session ID, check kd nomac list")?
        .to_owned();
    let path = api::session(&id)?;
    eprintln!("NoMac session {id}");
    let session =
        Session::read(reply, &id)?.wait(Goal::Ready, || api.get(&format!("{path}?wait=30")))?;
    if args.json {
        session.summary(Timestamp::now())?.show(true)?;
    } else {
        println!("{id}");
    }
    Ok(())
}

/// Include sessions started by other clients so a lost start response
/// doesn't strand a billable Mac outside the operator's view.
pub(super) fn list(api: &Api, json: bool) -> Result<()> {
    let mut reply = api.get("/mac/sessions")?;
    let now = Timestamp::now();
    let sessions = reply["sessions"]
        .as_array_mut()
        .context("invalid NoMac session list")?
        .iter_mut()
        .map(|value| Session::decode(value.take())?.summary(now))
        .collect::<Result<Vec<_>>>()?;
    if json {
        println!("{}", serde_json::to_string(&sessions)?);
    } else {
        for session in sessions {
            session.show(false)?;
        }
    }
    Ok(())
}

/// Return a snapshot even when provisioning or cleanup is still pending.
pub(super) fn status(api: &Api, args: Target) -> Result<()> {
    Session::read(api.get(&api::session(&args.id)?)?, &args.id)?
        .summary(Timestamp::now())?
        .show(args.json)
}

/// Poll only after NoMac accepts the stop. A refused DELETE must be
/// visible to the caller even if the session changes state independently.
pub(super) fn stop(api: &Api, args: Target) -> Result<()> {
    let path = api::session(&args.id)?;
    // A confirmation conflict indicates another API key used this Mac.
    // Leave the decision to the operator rather than escalating the DELETE.
    api.delete(&path)?;
    confirm_cleanup(&args.id, || api.get(&format!("{path}?wait=30")))?
        .summary(Timestamp::now())?
        .show(args.json)
}

/// Once DELETE succeeds, even loss of the very first GET leaves an
/// outstanding cleanup check. Identify it for callers stopping many Macs.
fn confirm_cleanup(id: &str, mut poll: impl FnMut() -> Result<Value>) -> Result<Session> {
    poll()
        .and_then(|reply| Session::read(reply, id))
        .and_then(|session| session.wait(Goal::Cleanup, poll))
        .with_context(|| format!("cleanup unconfirmed for session {id}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    /// Parse real CLI defaults so a change to clap can't silently remove
    /// either server-side bound from a Mac that outlives the local process.
    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        start: Start,
    }

    /// A bare start must never attach the account's default persistent drive.
    #[test]
    fn disposable_and_time_limited_by_default() {
        let start = Cli::parse_from(["start"]).start;
        assert_eq!(
            start.body().unwrap(),
            json!({
                "access":{"drive":"none"},
                "limits":{"max_duration_seconds":3600, "idle_timeout_seconds":600}
            })
        );
        for invalid in ["0m", "10", "0.5s", "999999999h"] {
            assert!(Cli::try_parse_from(["start", "--max-duration", invalid]).is_err());
        }
    }

    /// Keep spend limits in integer microdollars and grant only the
    /// requested permission set. Repeated bundles would lose a grant.
    #[test]
    fn session_overrides() {
        let mut start = Cli::parse_from([
            "start",
            "--spend-cap-cents",
            "23",
            "--gatekeeper",
            "on",
            "--ask-prompts",
            "--permission",
            "com.example.One=automation,accessibility",
            "--permission",
            "com.example.Two=all",
        ])
        .start;
        let body = start.body().unwrap();
        assert_eq!(body["limits"]["spend_cap_microunits"], "230000");
        assert_eq!(
            body["access"],
            json!({"drive":"none","gatekeeper":"on","prompts":"ask"})
        );
        assert_eq!(
            body["permissions"],
            json!({"com.example.One":["automation","accessibility"],"com.example.Two":"all"})
        );
        start.permissions.push("com.example.Two=automation".into());
        assert!(start.body().is_err());
    }

    /// Both pending and terminal states can exist before cleanup completes.
    /// The response also carries fields outside the public summary.
    fn reply(state: &str, confirmed: bool) -> Value {
        json!({"session":{"id":"mac-1","state":state,"cleanup_confirmed":confirmed,
            "created_at":"2026-01-01T00:00:00.000Z",
            "cost":{"billable_seconds":0},"internal":true},"extra":true})
    }

    /// Queue time counts toward elapsed time even before billing starts.
    /// Inspecting a finished session later must not extend its lifetime.
    #[test]
    fn elapsed_includes_queue_and_ends_at_shutdown() {
        let now = "2026-01-01T00:02:00Z".parse().unwrap();
        let pending = Session::read(reply("queued", false), "mac-1")
            .unwrap()
            .summary(now)
            .unwrap();
        let json = serde_json::to_value(pending).unwrap();
        assert_eq!(json["cost"]["billable_seconds"], 0);
        assert_eq!(json["elapsed_seconds"], 120);
        let mut stopped = reply("stopped", true);
        stopped["session"]["shutdown_at"] = json!("2026-01-01T00:01:00.000Z");
        assert_eq!(
            Session::read(stopped, "mac-1")
                .unwrap()
                .summary(now)
                .unwrap()
                .elapsed_seconds,
            60
        );
    }

    /// A malformed numeric field must not quote a sensitive value anywhere
    /// in the error chain printed by the CLI.
    #[test]
    fn decode_drops_sensitive_causes() {
        let mut bad = reply("ready", false);
        bad["session"]["cost"]["billable_seconds"] = json!("synthetic-credential");
        let error = Session::read(bad, "mac-1").err().unwrap();
        assert!(!format!("{error:#}").contains("synthetic-credential"));
    }

    /// Failed reads after an accepted DELETE must leave an actionable
    /// recovery handle, whether the first or a later GET failed.
    #[test]
    fn lost_cleanup_response_identifies_session() {
        for first in [None, Some(reply("stopping", false))] {
            let mut replies = first.into_iter();
            let error = confirm_cleanup("mac-1", || replies.next().context("lost response"))
                .err()
                .unwrap();
            assert!(
                error
                    .to_string()
                    .contains("cleanup unconfirmed for session mac-1")
            );
        }
    }

    /// An agent must never start a test on a queued Mac or treat a failed
    /// start as ready. JSON consumers get only the session summary.
    #[test]
    fn readiness_and_output() {
        let mut replies = [reply("provisioning", false), reply("ready", false)].into_iter();
        let session = Session::read(reply("queued", false), "mac-1")
            .unwrap()
            .wait(Goal::Ready, || Ok(replies.next().unwrap()))
            .unwrap();
        let output = serde_json::to_value(session).unwrap();
        assert_eq!(output["state"], "ready");
        assert!(output.get("internal").is_none());
        assert!(output.get("extra").is_none());
        assert!(
            Session::read(reply("failed", false), "mac-1")
                .unwrap()
                .wait(Goal::Ready, || panic!("terminal state"))
                .is_err()
        );
    }

    /// "Stopped" alone cannot tell the caller its files are gone. Reject
    /// even a confirmed response if it describes another session.
    #[test]
    fn cleanup_requires_confirmation_for_this_mac() {
        let pending = Session::read(reply("stopped", false), "mac-1").unwrap();
        let done = pending
            .wait(Goal::Cleanup, || Ok(reply("stopped", true)))
            .unwrap();
        assert!(done.cleanup_confirmed);
        assert!(Session::read(reply("stopped", true), "mac-2").is_err());
    }
}
