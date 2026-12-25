//! The boatpool epoch: how scripts and saved pools notice that kd changed.
//!
//! kd has no releases; everyone installs the latest main. So a script written
//! against `kd boatpool`, or a pool opened before kd was updated, needs some
//! other way to tell whether this kd still understands it. That is the epoch,
//! a number that covers only `boatpool` and is unrelated to the crate version.
//!
//! When to change it:
//!
//! - Raise [`EPOCH`] by one on any change a caller or a saved pool could
//!   notice, additions included. Without that, a script that needs the
//!   addition cannot ask for a kd that has it.
//! - Raise [`OLDEST_SUPPORTED`] to the new epoch only when the change breaks
//!   something older.
//!
//! The test in `interface.rs` fails when the command line or the record
//! format changes, as a reminder. It cannot see a change in behavior behind
//! an unchanged interface.

use anyhow::bail;

pub const EPOCH: u32 = 1;
pub const OLDEST_SUPPORTED: u32 = 1;

/// Check the epoch a script says it was written against (`--epoch`).
pub fn check_caller(wanted: u32) -> anyhow::Result<()> {
    if wanted > EPOCH {
        bail!(
            "this kd is too old for its caller, which needs boatpool epoch {wanted} (this kd has \
             {EPOCH}): update it with `kd cargo scode update`"
        );
    }
    if wanted < OLDEST_SUPPORTED {
        bail!(
            "the caller of kd is too old: it was written for boatpool epoch {wanted}, and this kd \
             supports {OLDEST_SUPPORTED} to {EPOCH}. Update the calling script, not kd"
        );
    }
    Ok(())
}

/// Check the epoch recorded in a saved pool.
pub fn check_pool(recorded: u32) -> anyhow::Result<()> {
    if recorded > EPOCH {
        bail!(
            "the pool was last used by a newer kd (boatpool epoch {recorded}, this kd has \
             {EPOCH}): update with `kd cargo scode update`, or close the pool"
        );
    }
    if recorded < OLDEST_SUPPORTED {
        bail!(
            "the pool is from an older kd (boatpool epoch {recorded}, this kd supports \
             {OLDEST_SUPPORTED} to {EPOCH}): close it and open a new one"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two failures need opposite fixes (update kd, or update the
    /// script), so each message must name the right one.
    #[test]
    fn a_caller_outside_the_range_is_told_which_side_to_update() {
        check_caller(EPOCH).unwrap();
        check_caller(OLDEST_SUPPORTED).unwrap();
        let newer = check_caller(EPOCH + 1).unwrap_err().to_string();
        assert!(newer.contains("kd cargo scode update"), "{newer}");
        let older = check_caller(OLDEST_SUPPORTED - 1).unwrap_err().to_string();
        assert!(older.contains("Update the calling script"), "{older}");
    }
}
