//! Desktop coordinates are pixels in the original screenshot. Keeping the JPEG
//! at its native size lets an agent use the same coordinates for a later click.

use super::api::{Api, session};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use clap::{Args, Subcommand};
use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Args)]
pub struct ScreenshotArgs {
    /// Session ID from `kd nomac start`.
    id: String,
    /// Local JPEG path. A successful capture replaces an existing file.
    file: PathBuf,
}

/// Capture the Mac desktop even if a Simulator window happens to be open.
pub(super) fn screenshot(api: &Api, args: ScreenshotArgs) -> Result<()> {
    let path = format!("{}/screenshot", session(&args.id)?);
    let reply = api.post(&path, &json!({"target": "screen"}))?;
    save_capture(&reply, &args.file)
        .with_context(|| format!("saving desktop screenshot to {}", args.file.display()))
}

/// Publish only complete writes. A failed capture must leave the previous
/// screenshot intact, and a new screenshot can contain private information.
fn save_capture(reply: &Value, file: &Path) -> Result<()> {
    let encoded = reply["image_base64"]
        .as_str()
        .context("missing desktop image")?;
    let jpeg = STANDARD
        .decode(encoded)
        .context("invalid desktop image encoding")?;
    ensure!(
        jpeg.starts_with(&[0xff, 0xd8]) && jpeg.ends_with(&[0xff, 0xd9]),
        "expected a JPEG screenshot"
    );
    let mut temp =
        tempfile::NamedTempFile::new_in(file.parent().context("missing output directory")?)?;
    temp.write_all(&jpeg)?;
    temp.persist(file)?;
    Ok(())
}

#[derive(Args)]
pub struct InputArgs {
    /// Session ID from `kd nomac start`.
    id: String,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Click at the given pixel in an unscaled desktop screenshot.
    Click { x: u32, y: u32 },
    /// Type literal text into the focused control. Use -- before text beginning with '-'.
    Type { text: String },
    /// Press one key or chord, e.g. cmd+a.
    Key {
        #[arg(value_parser = clap::builder::NonEmptyStringValueParser::new())]
        chord: String,
    },
}

impl Action {
    /// Ask only for the action. An agent can request a fresh screenshot
    /// once the app has had time to respond.
    fn body(&self) -> Value {
        match self {
            Self::Click { x, y } => json!({"action":"click", "x":x, "y":y, "screenshot":false}),
            Self::Type { text } => json!({"action":"type", "text":text, "screenshot":false}),
            // Each entry is a complete chord. Splitting at '+' would send
            // separate keystrokes instead of holding the modifier down.
            Self::Key { chord } => json!({"action":"key", "keys":[chord], "screenshot":false}),
        }
    }
}

/// A failed request can mean the reply went missing after the Mac saw the
/// input. A retry could type twice or click a different control.
pub(super) fn input(api: &Api, args: InputArgs) -> Result<()> {
    let path = format!("{}/input", session(&args.id)?);
    api.post(&path, &args.action.body())
        .context("desktop input failed. Check the screen before repeating the action")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Input {
        #[command(flatten)]
        args: InputArgs,
    }

    /// The Mac interprets coordinates in screenshot pixels. Text must survive
    /// clap verbatim, including whitespace and a leading option-like word.
    #[test]
    fn desktop_actions_preserve_the_agents_arguments() {
        let body = |args: &[&str]| Input::try_parse_from(args).unwrap().args.action.body();
        assert_eq!(
            body(&["input", "mac", "click", "720", "450"]),
            json!({"action":"click", "x":720, "y":450, "screenshot":false})
        );
        let text = "--help\n  café";
        assert_eq!(
            body(&["input", "mac", "type", "--", text]),
            json!({"action":"type", "text":text, "screenshot":false})
        );
        assert_eq!(
            body(&["input", "mac", "key", "cmd+a"]),
            json!({"action":"key", "keys":["cmd+a"], "screenshot":false})
        );
        assert!(Input::try_parse_from(["input", "mac", "key", ""]).is_err());
    }

    /// Reusing a capture path should preserve the previous evidence if the
    /// service returns a missing, malformed or truncated image.
    #[test]
    fn screenshot_replaces_the_previous_capture_only_on_success() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("desktop.jpg");
        let bytes = [0xff, 0xd8, 0xff, 0xd9];
        save_capture(&json!({"image_base64":STANDARD.encode(bytes)}), &file)?;
        for bad in [
            json!({}),
            json!({"image_base64":"!"}),
            json!({"image_base64":STANDARD.encode(&bytes[..3])}),
        ] {
            assert!(save_capture(&bad, &file).is_err());
            assert_eq!(std::fs::read(&file)?, bytes);
        }
        Ok(())
    }
}
