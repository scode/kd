//! Disposable Macs for headed tests. Every command after provisioning
//! addresses its session explicitly, so agents can share a checkout.

mod api;
mod desktop;
mod jobs;
mod lifecycle;

use clap::Subcommand;

#[derive(Subcommand)]
pub enum Commands {
    /// Save the desktop as a JPEG
    Screenshot(desktop::ScreenshotArgs),
    /// Send mouse or keyboard input
    Input(desktop::InputArgs),
    /// Run a foreground job and return its exit code
    Exec(jobs::ExecArgs),
    /// Start a fresh Mac without a persistent drive and print its ID once ready
    Start(lifecycle::Start),
    /// Show sessions on the account, including those started by other clients
    List {
        /// Print an array of session summaries
        #[arg(long)]
        json: bool,
    },
    /// Inspect a single session
    Status(lifecycle::Target),
    /// Destroy a Mac and wait for confirmed cleanup. Download results first
    Stop(lifecycle::Target),
}

impl Commands {
    /// Load credentials only after parsing, so help works on an unconfigured machine.
    pub fn run(self) -> anyhow::Result<()> {
        let api = api::Api::new()?;
        match self {
            Self::Screenshot(args) => desktop::screenshot(&api, args),
            Self::Input(args) => desktop::input(&api, args),
            Self::Exec(args) => jobs::run(&api, args),
            Self::Start(args) => lifecycle::start(&api, args),
            Self::List { json } => lifecycle::list(&api, json),
            Self::Status(args) => lifecycle::status(&api, args),
            Self::Stop(args) => lifecycle::stop(&api, args),
        }
    }
}

/// NoMac limits are positive whole seconds. Reject fractions instead of
/// rounding a short timeout down to zero, which can disable a limit.
fn duration_seconds(value: &str) -> Result<u32, String> {
    value
        .parse::<jiff::SignedDuration>()
        .ok()
        .filter(|d| d.subsec_nanos() == 0 && d.as_secs() > 0)
        .and_then(|d| u32::try_from(d.as_secs()).ok())
        .ok_or_else(|| {
            "expected a positive whole number of seconds with units, e.g. 30s, 10m or 1h".into()
        })
}
