//! Remembers that the cloud stopped responding, so that each tool call does not
//! wait for the timeout again: every hook is a new process.

use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, bail};
use log::{debug, warn};
use serde::{Deserialize, Serialize};

use crate::common::project_data_dir;

const STATE_FILE_NAME: &str = "cloud_outage.json";

/// Failures in a row before the cloud is left alone.
const MAX_FAILURES: u32 = 2;

/// How long the cloud is left alone before it is tried again.
const PAUSE_SECS: u64 = 30;

/// A failure older than this is not part of the same outage.
const FORGET_SECS: u64 = 300;

/// Only failures that made the tool wait count. A refused connection costs
/// nothing to try again, and trying again is what gets the tool call checked.
const SLOW_FAILURE: Duration = Duration::from_secs(1);

#[derive(Default, Serialize, Deserialize)]
struct State {
    failures: u32,
    last_failure: u64,
}

pub(crate) struct Outage {
    /// None when there is no usable data directory: every call then tries the cloud.
    file: Option<PathBuf>,
}

impl Outage {
    pub(crate) fn new() -> Self {
        let file = match project_data_dir() {
            Ok(dir) => Some(dir.join(STATE_FILE_NAME)),
            Err(e) => {
                warn!("Unable to keep track of cloud outages: {e}");
                None
            }
        };
        Self { file }
    }

    /// Fails while the cloud is known to be unresponsive.
    pub(crate) fn check(&self) -> Result<()> {
        let Some(state) = self.file.as_deref().and_then(load) else {
            return Ok(());
        };
        let left = pause_left(&state, now());
        if left > 0 {
            bail!("The cloud is not responding. Next attempt in {left}s");
        }
        Ok(())
    }

    /// Takes the result of a request into account.
    pub(crate) fn record(&self, responded: bool, elapsed: Duration) {
        let Some(file) = self.file.as_deref() else {
            return;
        };

        if responded {
            if file.exists() {
                debug!("The cloud is responding again");
                if let Err(e) = fs::remove_file(file) {
                    warn!("Unable to remove {}: {e}", file.display());
                }
            }
            return;
        }

        if elapsed < SLOW_FAILURE {
            return;
        }

        let state = after_failure(&load(file).unwrap_or_default(), now());
        warn!("The cloud did not respond ({} in a row)", state.failures);
        let written = serde_json::to_string(&state)
            .map_err(anyhow::Error::from)
            .and_then(|s| fs::write(file, s).map_err(anyhow::Error::from));
        if let Err(e) = written {
            warn!("Unable to write {}: {e}", file.display());
        }
    }
}

fn load(file: &Path) -> Option<State> {
    serde_json::from_str(&fs::read_to_string(file).ok()?).ok()
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Seconds left before the cloud may be tried again.
///
/// A failure dated in the future (the clock was set back) is ignored, as it
/// could otherwise turn the checks off for a long time.
fn pause_left(state: &State, now: u64) -> u64 {
    if state.failures < MAX_FAILURES {
        return 0;
    }
    now.checked_sub(state.last_failure)
        .map_or(0, |age| PAUSE_SECS.saturating_sub(age))
}

fn after_failure(previous: &State, now: u64) -> State {
    let same_outage = now
        .checked_sub(previous.last_failure)
        .is_some_and(|age| age <= FORGET_SECS);
    State {
        failures: if same_outage {
            previous.failures.saturating_add(1)
        } else {
            1
        },
        last_failure: now,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn state(failures: u32, last_failure: u64) -> State {
        State {
            failures,
            last_failure,
        }
    }

    #[test]
    fn one_failure_does_not_pause() {
        assert_eq!(pause_left(&state(1, NOW), NOW), 0);
    }

    #[test]
    fn failures_in_a_row_pause_for_a_while() {
        assert_eq!(pause_left(&state(2, NOW), NOW), PAUSE_SECS);
        assert_eq!(pause_left(&state(2, NOW - 10), NOW), PAUSE_SECS - 10);
        assert_eq!(pause_left(&state(2, NOW - PAUSE_SECS), NOW), 0);
    }

    #[test]
    fn failure_in_the_future_does_not_pause() {
        assert_eq!(pause_left(&state(9, NOW + 1), NOW), 0);
    }

    #[test]
    fn failures_far_apart_are_not_in_a_row() {
        assert_eq!(after_failure(&state(1, NOW - 5), NOW).failures, 2);
        assert_eq!(
            after_failure(&state(1, NOW - FORGET_SECS - 1), NOW).failures,
            1
        );
        assert_eq!(after_failure(&state(5, NOW + 60), NOW).failures, 1);
        assert_eq!(after_failure(&State::default(), NOW).failures, 1);
    }

    #[test]
    fn only_slow_failures_are_recorded_and_a_response_clears_them() {
        let dir = tempfile::tempdir().unwrap();
        let outage = Outage {
            file: Some(dir.path().join(STATE_FILE_NAME)),
        };

        outage.record(false, Duration::from_millis(3));
        outage.record(false, Duration::from_millis(3));
        assert!(outage.check().is_ok());

        outage.record(false, Duration::from_secs(5));
        assert!(outage.check().is_ok());
        outage.record(false, Duration::from_secs(5));
        assert!(outage.check().is_err());

        outage.record(true, Duration::from_millis(3));
        assert!(outage.check().is_ok());
    }

    #[test]
    fn damaged_state_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(STATE_FILE_NAME);
        std::fs::write(&file, "{").unwrap();
        assert!(Outage { file: Some(file) }.check().is_ok());
    }
}
