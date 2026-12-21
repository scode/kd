//! NoMac sessions and drives. Every destructive command names its
//! target explicitly, so agents can share a checkout.

mod api;
mod desktop;
mod drives;
mod files;
mod jobs;
mod lifecycle;

use clap::Subcommand;

#[derive(Subcommand)]
pub enum Commands {
    /// Print the offline guide to using NoMac with kd
    Instructions,
    /// List account drives, including copies left by stopped Macs
    Drives {
        /// Print an array of drive summaries
        #[arg(long)]
        json: bool,
    },
    /// Manage one drive by name
    #[command(subcommand)]
    Drive(drives::Command),
    /// Upload a file or a directory tree
    Push(files::PushArgs),
    /// Download to a new local path
    Pull(files::PullArgs),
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
    /// Only live commands need credentials. The guide must work before setup.
    pub fn run(self) -> anyhow::Result<()> {
        match self {
            Self::Instructions => {
                print!("{}", include_str!("../../../docs/nomac.md"));
                Ok(())
            }
            Self::Drives { json } => drives::list(&api::Api::new()?, json),
            Self::Drive(command) => command.run(&api::Api::new()?),
            Self::Push(args) => files::push(&api::Api::new()?, args),
            Self::Pull(args) => files::pull(&api::Api::new()?, args),
            Self::Screenshot(args) => desktop::screenshot(&api::Api::new()?, args),
            Self::Input(args) => desktop::input(&api::Api::new()?, args),
            Self::Exec(args) => jobs::run(&api::Api::new()?, args),
            Self::Start(args) => lifecycle::start(&api::Api::new()?, args),
            Self::List { json } => lifecycle::list(&api::Api::new()?, json),
            Self::Status(args) => lifecycle::status(&api::Api::new()?, args),
            Self::Stop(args) => lifecycle::stop(&api::Api::new()?, args),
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
