//! The reminder to think about the epoch: a checked-in description of what
//! scripts and saved pools depend on, compared with the real thing.

use super::state::tests::{boat, lease, pool};
use super::{Boatpool, epoch};
use clap::Args;

/// One line per command and argument. Help texts are left out: rewording one
/// breaks nobody.
fn describe(command: &clap::Command, path: &str, lines: &mut Vec<String>) {
    for arg in command.get_arguments() {
        let name = match arg.get_long() {
            Some(long) => format!("--{long}"),
            None => format!("<{}>", arg.get_id()),
        };
        let values: Vec<_> = arg
            .get_possible_values()
            .iter()
            .map(|value| value.get_name().to_owned())
            .collect();
        let defaults: Vec<_> = arg.get_default_values().iter().collect();
        lines.push(format!(
            "{path} {name} required={} takes_value={} values={values:?} default={defaults:?}",
            arg.is_required_set(),
            arg.get_action().takes_values(),
        ));
    }
    for sub in command.get_subcommands() {
        let path = format!("{path} {}", sub.get_name());
        lines.push(path.clone());
        describe(sub, &path, lines);
    }
}

/// Fails when the command line or the saved record changes without the
/// checked-in copy. That is the moment to decide about the epoch: a script
/// that needs the change has to be able to ask for it, and an old pool must
/// be read correctly or refused.
#[test]
fn the_interface_changes_only_together_with_its_copy() {
    let mut lines = vec![format!(
        "epoch {} (oldest supported {})",
        epoch::EPOCH,
        epoch::OLDEST_SUPPORTED
    )];
    describe(
        &Boatpool::augment_args(clap::Command::new("boatpool")),
        "boatpool",
        &mut lines,
    );
    let mut boat = boat("a");
    boat.tree = Some("/w/a".into());
    boat.packages = Some("hash".into());
    boat.setup = Some("hash".into());
    let mut sample = pool(vec![boat], vec![lease("0123456789ab-1", &["a"], 100)]);
    sample.epoch = 0; // the real one is on the first line
    lines.push(serde_json::to_string_pretty(&sample).unwrap());
    let actual = lines.join("\n") + "\n";
    assert!(
        actual == include_str!("interface.txt"),
        "The boatpool command line or its saved record changed. Decide about the epoch (see \
         epoch.rs): raise EPOCH if a caller or a saved pool could notice, and OLDEST_SUPPORTED \
         if it breaks them. Then replace src/cmd/boatpool/interface.txt with:\n\n{actual}"
    );
}
