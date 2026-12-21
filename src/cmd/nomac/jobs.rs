//! A foreground command is one NoMac job, even if it outlives the first HTTP request.
//! Once we have its ID every request is a read. Repeating the command to recover lost
//! logs could repeat side effects on the Mac.

use super::api::{Api, session, valid_id};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use clap::Args;
use serde_json::{Value, json};
use std::io::{self, Write};

#[derive(Args)]
pub struct ExecArgs {
    /// Session ID returned by start.
    id: String,

    /// Working directory on the Mac.
    #[arg(long)]
    cwd: Option<String>,

    /// Set a remote environment variable. Repeat to set several.
    #[arg(long, value_name = "NAME=VALUE", value_parser = assignment)]
    env: Vec<(String, String)>,

    /// Remote job timeout, e.g. 30s or 10m (default 5m, maximum 1h).
    #[arg(long, value_parser = timeout)]
    timeout: Option<u32>,

    /// Executable and arguments. Use an explicit shell for pipelines and redirections.
    #[arg(last = true, required = true, num_args = 1.., value_name = "COMMAND")]
    argv: Vec<String>,
}

/// NoMac caps REST jobs at one hour regardless of the session lifetime.
fn timeout(value: &str) -> Result<u32, String> {
    let seconds = super::duration_seconds(value)?;
    if seconds > 3600 {
        return Err("NoMac jobs can run for at most 1h".into());
    }
    Ok(seconds)
}

/// Values can be empty or contain additional '=' characters.
fn assignment(value: &str) -> Result<(String, String), String> {
    let (name, value) = value
        .split_once('=')
        .filter(|(name, _)| !name.is_empty())
        .ok_or("expected NAME=VALUE")?;
    Ok((name.to_owned(), value.to_owned()))
}

impl ExecArgs {
    /// Preserve argv boundaries and leave optional defaults up to the service.
    fn body(self) -> Value {
        let mut body = json!({"argv": self.argv});
        if let Some(cwd) = self.cwd {
            body["cwd"] = cwd.into();
        }
        if let Some(seconds) = self.timeout {
            body["timeout_seconds"] = seconds.into();
        }
        if !self.env.is_empty() {
            let mut env = json!({});
            for (name, value) in self.env {
                env[name] = value.into();
            }
            body["env"] = env;
        }
        body
    }
}

/// Preserve the remote exit status without turning a failing test into an anyhow
/// error. A failure to submit or read the job still goes through kd's error path.
pub(super) fn run(api: &Api, args: ExecArgs) -> Result<()> {
    let jobs = format!("{}/jobs", session(&args.id)?);
    let first = api.post_once(&format!("{jobs}?wait=30"), &args.body())?;
    let code = follow(
        &jobs,
        first,
        |path| api.get(path),
        &mut io::stdout(),
        &mut io::stderr(),
    )?;
    if code != 0 {
        std::process::exit(code.into());
    }
    Ok(())
}

/// Long polling can return a still-running job. Keep reading the original job,
/// including after a nonzero exit so test failures retain their diagnostics.
fn follow(
    jobs: &str,
    mut job: Value,
    mut get: impl FnMut(&str) -> Result<Value>,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> Result<u8> {
    let id = job["id"]
        .as_str()
        .filter(|id| valid_id(id))
        .context("missing or invalid NoMac job ID")?;
    let path = format!("{jobs}/{id}");
    while matches!(
        job["state"].as_str(),
        Some("queued" | "running" | "starting")
    ) {
        job = get(&format!("{path}?wait=30"))?;
    }
    let out_gap = output(&job, &path, "stdout", stdout, &mut get)?;
    let err_gap = output(&job, &path, "stderr", stderr, &mut get)?;
    stdout.flush()?;
    stderr.flush()?;
    if out_gap || err_gap {
        writeln!(
            stderr,
            "kd: NoMac did not retain all job output. Missing bytes were skipped."
        )?;
    }
    ensure!(job["reason"] != "timeout", "NoMac job timed out");
    job["exit_code"]
        .as_u64()
        .and_then(|code| u8::try_from(code).ok())
        .context("NoMac job ended without a valid exit status")
}

/// Use the inline preview only when it accounts for every byte and UTF-8
/// decoding was lossless. Otherwise read from byte zero. A preview can end in
/// the middle of a character, so using its string length as a cursor is unsafe.
/// Returns true if the service discarded bytes between the prefix and tail.
fn output(
    job: &Value,
    path: &str,
    stream: &str,
    to: &mut impl Write,
    get: &mut impl FnMut(&str) -> Result<Value>,
) -> Result<bool> {
    let size = job["output_bytes"][stream].as_u64();
    if size == Some(0) {
        return Ok(false);
    }
    if let Some(text) = job[stream].as_str().filter(|text| {
        Some(text.len() as u64) == size && !text.contains(char::REPLACEMENT_CHARACTER)
    }) {
        to.write_all(text.as_bytes())?;
        return Ok(false);
    }
    let mut cursor = 0;
    loop {
        let page = get(&format!("{path}/output?stream={stream}&cursor={cursor}"))?;
        let data = STANDARD.decode(
            page["data_base64"]
                .as_str()
                .context("missing NoMac output data")?,
        )?;
        let next = page["next_cursor"]
            .as_u64()
            .context("missing NoMac output cursor")?;
        ensure!(
            next.checked_sub(cursor) == Some(data.len() as u64),
            "inconsistent NoMac output cursor"
        );
        to.write_all(&data)?;
        cursor = next;
        let truncated = page["truncated"] == true;
        ensure!(
            !data.is_empty() || page["eof"] == true || truncated,
            "stalled NoMac output cursor"
        );
        if page["eof"] == true || data.is_empty() {
            let mut gap = false;
            // The last 64 KiB may overlap the retained prefix. Never replay
            // those bytes even when only a small part of the tail is new.
            if let Some(tail) = page["tail_base64"].as_str() {
                let offset = page["tail_offset"]
                    .as_u64()
                    .context("missing NoMac tail offset")?;
                let bytes = STANDARD.decode(tail)?;
                gap = offset > cursor;
                let skip = cursor.saturating_sub(offset).min(bytes.len() as u64);
                to.write_all(&bytes[skip as usize..])?;
                cursor = cursor.max(offset.saturating_add(bytes.len() as u64));
            }
            return Ok(gap || size.map_or(truncated, |n| n > cursor));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    /// Mirror kd's global verbosity flag. After '--' it belongs to the remote program.
    #[derive(Parser)]
    struct Cli {
        #[arg(short = 'v', global = true)]
        verbose: bool,
        #[command(flatten)]
        args: ExecArgs,
    }

    /// Sending one joined command line would reinterpret spaces and shell metacharacters
    /// in a caller's data. Only options before '--' may change the job's settings.
    #[test]
    fn argv_is_literal() {
        let cli = Cli::try_parse_from([
            "exec",
            "mac",
            "--env",
            "A=x=y",
            "--env",
            "B=",
            "--timeout",
            "2m",
            "--cwd",
            "a folder",
            "--",
            "example",
            "-v",
            "a b",
            "$HOME",
            "",
            "--cwd",
        ])
        .unwrap();
        assert!(!cli.verbose);
        assert_eq!(
            cli.args.body(),
            json!({
                "argv": ["example", "-v", "a b", "$HOME", "", "--cwd"],
                "cwd": "a folder", "timeout_seconds": 120, "env": {"A":"x=y", "B":""}
            })
        );
    }

    /// A mistaken local option should fail before submitting a billable job.
    #[test]
    fn reject_invalid_settings_and_missing_commands() {
        for options in [
            ["--env", "A"],
            ["--env", "=x"],
            ["--timeout", "61m"],
            ["--timeout", "0s"],
        ] {
            assert!(
                Cli::try_parse_from(["exec", "mac", options[0], options[1], "--", "true"]).is_err()
            );
        }
        assert!(Cli::try_parse_from(["exec", "mac", "--"]).is_err());
    }

    /// The command may already have produced a partial preview when a wait
    /// expires. Only the complete output belongs on the caller's descriptors.
    #[test]
    fn follow_one_job_and_reconstruct_binary_output() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = follow(
            "/jobs",
            json!({"id":"job_test","state":"running","stdout":"a"}),
            |path| {
                Ok(match path {
                    "/jobs/job_test?wait=30" => {
                        json!({"state":"exited","exit_code":9,"stdout":"ab",
                    "stderr":"err","output_bytes":{"stdout":3,"stderr":3}})
                    }
                    "/jobs/job_test/output?stream=stdout&cursor=0" => {
                        json!({"next_cursor":2,"data_base64":"YWI=","eof":false})
                    }
                    "/jobs/job_test/output?stream=stdout&cursor=2" => {
                        json!({"next_cursor":3,"data_base64":"/w==","eof":true})
                    }
                    _ => panic!("unexpected request {path}"),
                })
            },
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(code, 9);
        assert_eq!(out, b"ab\xff");
        assert_eq!(err, b"err");
    }

    /// An output retention gap must be visible without inserting warning
    /// bytes into the payload an agent might redirect to a binary file.
    #[test]
    fn report_missing_middle_and_keep_tail() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        follow(
            "/jobs",
            json!({"id":"job_test","state":"exited","exit_code":0,
            "stderr":"","output_bytes":{"stdout":12,"stderr":0}}),
            |_| {
                Ok(json!({"next_cursor":2,"data_base64":"YWI=","eof":true,
                "tail_offset":10,"tail_base64":"eXo="}))
            },
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(out, b"abyz");
        assert!(!err.is_empty());
    }

    /// The tail can fill in every byte lost from a truncated prefix. In
    /// that case a warning would pollute an otherwise empty error stream.
    #[test]
    fn overlapping_tail_completes_the_stream() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        follow(
            "/jobs",
            json!({"id":"j","state":"exited","exit_code":0,
            "output_bytes":{"stdout":3,"stderr":0}}),
            |_| {
                Ok(json!({"next_cursor":2,"data_base64":"YWI=","eof":true,
                "truncated":true,"tail_offset":1,"tail_base64":"YmM="}))
            },
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(out, b"abc");
        assert!(err.is_empty());
    }

    /// A stalled cursor is a bad response, not a reason to read forever.
    #[test]
    fn reject_non_advancing_data() {
        assert!(
            output(&json!({}), "/job", "stdout", &mut Vec::new(), &mut |_| Ok(
                json!({"next_cursor":0,"data_base64":"YWI=","eof":false})
            ))
            .is_err()
        );
    }
}
