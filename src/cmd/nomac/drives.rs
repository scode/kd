//! A drive can outlive the Mac that last used it. Selecting one for deletion
//! is always an explicit operation on the account's current drive name.

use super::api::Api;
use anyhow::{Result, anyhow};
use clap::Subcommand;
use serde::{Deserialize, Serialize};

#[derive(Subcommand)]
pub enum Command {
    /// Erase a drive's contents. Starting with that name again gives an empty drive.
    Delete {
        /// Exact drive name from 'kd nomac drives'
        #[arg(value_parser = name)]
        name: String,
    },
}

/// A name must identify a single drive both in a start request and as a
/// DELETE path segment. Reject special selectors and URL syntax before
/// contacting NoMac. A provider-assigned name like drive-2 is valid.
pub(super) fn name(value: &str) -> std::result::Result<String, String> {
    if ["none", "account"]
        .iter()
        .any(|s| value.eq_ignore_ascii_case(s))
        || value.is_empty()
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
        || matches!(value, "." | "..")
    {
        return Err("expected a drive name, e.g. project-base or drive-2".into());
    }
    Ok(value.to_owned())
}

impl Command {
    /// Let the service check for a live attachment at deletion time.
    /// An earlier inventory check could race another agent's start.
    pub(super) fn run(self, api: &Api) -> Result<()> {
        match self {
            Self::Delete { name } => {
                api.delete(&format!("/mac/drives/{name}"))?;
                Ok(())
            }
        }
    }
}

/// Keep human and machine output on the same allowlist. Don't forward
/// service messages, version history or additional fields inside in_use.
#[derive(Deserialize, Serialize)]
struct Drive {
    name: String,
    used_bytes: Option<u64>,
    size_bytes: u64,
    in_use: Option<Attachment>,
    copied_from: Option<Source>,
    version: u64,
    #[serde(deserialize_with = "saving")]
    saving: bool,
    delete_after: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Source {
    pub(super) name: String,
    pub(super) version: u64,
}

#[derive(Deserialize, Serialize)]
struct Attachment {
    session_id: String,
}

/// NoMac returns null between saves. Agents only need to know whether a
/// save is pending, independent of any progress fields in the object.
fn saving<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<bool, D::Error> {
    Ok(Option::<serde::de::IgnoredAny>::deserialize(d)?.is_some())
}

/// An empty array is valid. A missing array or malformed drive must not
/// trick a caller into believing a name is unused.
fn inventory(api: &Api) -> Result<Vec<Drive>> {
    #[derive(Deserialize)]
    struct Inventory {
        drives: Vec<Drive>,
    }
    serde_json::from_value::<Inventory>(api.get("/mac/drives")?)
        .map(|reply| reply.drives)
        .map_err(|_| anyhow!("invalid NoMac drive list"))
}

/// Give agents exact byte counts so they can compare the free space to
/// the size of a prospective upload without guessing at rounding.
pub(super) fn list(api: &Api, json: bool) -> Result<()> {
    let drives = inventory(api)?;
    if json {
        println!("{}", serde_json::to_string(&drives)?);
    } else {
        for drive in drives {
            let used = drive
                .used_bytes
                .map_or_else(|| "?".into(), |bytes| bytes.to_string());
            let session = drive.in_use.as_ref().map_or("-", |a| &a.session_id);
            let source = drive
                .copied_from
                .map_or_else(|| "-".into(), |s| format!("{}@{}", s.name, s.version));
            println!(
                "{}\t{}/{} bytes\tsession: {}\tfrom: {source}\tversion: {}\tsaving: {}\texpires: {}",
                drive.name,
                used,
                drive.size_bytes,
                session,
                drive.version,
                drive.saving,
                drive.delete_after.as_deref().unwrap_or("-")
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::nomac::{Commands, api::tests::serve};
    use clap::Parser;
    use serde_json::{Value, json};

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        command: Commands,
    }

    /// The endpoint takes a name in the URL. A selector, path or query
    /// must never make deletion target something else.
    #[test]
    fn require_explicit_drive_name() {
        assert!(Cli::try_parse_from(["nomac", "drives", "--json"]).is_ok());
        assert!(Cli::try_parse_from(["nomac", "drive", "delete"]).is_err());
        for invalid in [
            "", "none", "account", "ACCOUNT", "*", ".", "..", "a/b", "%2f", "?x", "#x",
        ] {
            assert!(Cli::try_parse_from(["nomac", "drive", "delete", invalid]).is_err());
        }
    }

    /// Construct loopback replies from synthetic data only. Don't depend
    /// on a configured account, even to test service errors.
    fn reply(status: &str, value: Value) -> Vec<u8> {
        let body = value.to_string();
        format!("{status}\r\nContent-Length: {}\r\n\r\n{body}", body.len()).into_bytes()
    }

    /// A conflict can mean another agent has just attached this drive.
    /// Never retry against the same name after that agent releases it.
    #[test]
    fn delete_only_the_requested_drive() {
        let (api, worker) = serve(|_| {
            vec![
                reply("409 Conflict", json!({"error":{"code":"drive_in_use"}})),
                reply("502 Bad Gateway", json!({"error":{"code":"lost_reply"}})),
                reply("200 OK", json!({})),
            ]
        });
        // A transient error can mean the first DELETE succeeded and the
        // name now belongs to another drive. Leave retries to the user.
        for (drive, error) in [
            ("project.base", Some("drive_in_use")),
            ("old-copy", Some("lost_reply")),
            ("drive-2", None),
        ] {
            let Commands::Drive(cmd) = Cli::parse_from(["nomac", "drive", "delete", drive]).command
            else {
                panic!("expected a drive command")
            };
            if let Some(code) = error {
                assert!(cmd.run(&api).unwrap_err().to_string().contains(code));
            } else {
                cmd.run(&api).unwrap();
            }
        }
        let requests = worker.join().unwrap();
        assert!(requests[0].starts_with("DELETE /mac/drives/project.base HTTP/"));
        assert!(requests[1].starts_with("DELETE /mac/drives/old-copy HTTP/"));
        assert!(requests[2].starts_with("DELETE /mac/drives/drive-2 HTTP/"));
    }

    /// During a save the previous version is still current. Preserve both
    /// pieces of information while stripping free-form provider metadata.
    #[test]
    fn list_only_known_fields() {
        let (api, worker) = serve(|_| {
            vec![
                reply(
                    "200 OK",
                    json!({"drives":[
                        {"name":"project", "size_bytes":2000, "used_bytes":500, "version":1,
                         "saving":{"message":"private"}, "delete_after":"later"},
                        {"name":"drive-2", "size_bytes":2000, "version":0, "saving":null,
                         "in_use":{"session_id":"mac1","unknown":"private"},
                         "copied_from":{"name":"project","version":1,"extra":"private"}}
                    ]}),
                ),
                reply(
                    "200 OK",
                    json!({"drives":[{"name":"private","size_bytes":"private"}]}),
                ),
                reply("200 OK", json!([])),
            ]
        });
        let drives = inventory(&api).unwrap();
        let json = serde_json::to_value(drives).unwrap();
        assert_eq!(json[0]["saving"], true);
        assert_eq!(json[0]["version"], 1);
        assert_eq!(json[0]["delete_after"], "later");
        assert_eq!(json[1]["saving"], false);
        assert_eq!(json[1]["in_use"]["session_id"], "mac1");
        assert_eq!(json[1]["copied_from"]["name"], "project");
        assert!(!json.to_string().contains("private"));
        let err = inventory(&api).err().unwrap();
        assert!(!format!("{err:#}").contains("private"));
        assert!(inventory(&api).is_err());
        assert!(worker.join().unwrap()[0].starts_with("GET /mac/drives HTTP/"));
    }
}
