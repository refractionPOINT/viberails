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

/// Of the requests to authorize a tool use.
const STATE_FILE_NAME: &str = "cloud_outage.json";

/// Of the notifications. They can be large, and time out on a slow connection
/// that still lets authorizations through: they must not turn those off.
const NOTIFY_STATE_FILE_NAME: &str = "cloud_outage_notify.json";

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
    /// Where this kind of request is kept track of. None when there is no usable
    /// data directory: every call then tries the cloud.
    file: Option<PathBuf>,
    /// The state of the authorizations, which a notification also goes by.
    authorizations: Option<PathBuf>,
}

impl Outage {
    pub(crate) fn of_authorizations() -> Self {
        Self::in_dir(data_dir().as_deref(), STATE_FILE_NAME)
    }

    pub(crate) fn of_notifications() -> Self {
        Self::in_dir(data_dir().as_deref(), NOTIFY_STATE_FILE_NAME)
    }

    fn in_dir(dir: Option<&Path>, file_name: &str) -> Self {
        Self {
            file: dir.map(|dir| dir.join(file_name)),
            authorizations: dir.map(|dir| dir.join(STATE_FILE_NAME)),
        }
    }

    /// Fails while the cloud is known to be unresponsive.
    pub(crate) fn check(&self) -> Result<()> {
        let now = now();
        let left = [&self.file, &self.authorizations]
            .into_iter()
            .filter_map(|file| load(file.as_deref()?))
            .map(|state| pause_left(&state, now))
            .max()
            .unwrap_or_default();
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

        let now = now();
        let started = now.saturating_sub(elapsed.as_secs());
        let state = after_failure(load(file).unwrap_or_default(), started, now);
        warn!("The cloud did not respond ({} in a row)", state.failures);
        let written = serde_json::to_string(&state)
            .map_err(anyhow::Error::from)
            .and_then(|s| fs::write(file, s).map_err(anyhow::Error::from));
        if let Err(e) = written {
            warn!("Unable to write {}: {e}", file.display());
        }
    }
}

fn data_dir() -> Option<PathBuf> {
    project_data_dir()
        .inspect_err(|e| warn!("Unable to keep track of cloud outages: {e}"))
        .ok()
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

fn after_failure(previous: State, started: u64, now: u64) -> State {
    let Some(age) = now.checked_sub(previous.last_failure) else {
        // Dated in the future
        return State {
            failures: 1,
            last_failure: now,
        };
    };

    // AI tools run several tools at once. Requests that waited at the same time
    // saw the same moment of the cloud, so together they are one failure.
    if started < previous.last_failure {
        return previous;
    }

    State {
        failures: if age <= FORGET_SECS {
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

    /// As if the first of two timeouts was 10 seconds ago.
    fn fail_twice(outage: &Outage) {
        let first = state(1, now() - 10);
        let file = outage.file.as_deref().unwrap();
        fs::write(file, serde_json::to_string(&first).unwrap()).unwrap();
        outage.record(false, Duration::from_secs(5));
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
        let failures = |previous| after_failure(previous, NOW - 5, NOW).failures;
        assert_eq!(failures(state(1, NOW - 5)), 2);
        assert_eq!(failures(state(1, NOW - FORGET_SECS - 1)), 1);
        assert_eq!(failures(state(5, NOW + 60)), 1);
        assert_eq!(failures(State::default()), 1);
    }

    #[test]
    fn requests_that_waited_at_the_same_time_are_one_failure() {
        let first = after_failure(State::default(), NOW - 5, NOW);
        let second = after_failure(first, NOW - 5, NOW);
        let third = after_failure(second, NOW - 3, NOW + 2);
        assert_eq!((third.failures, third.last_failure), (1, NOW));

        // This one started after the first failure
        assert_eq!(after_failure(third, NOW + 1, NOW + 6).failures, 2);
    }

    #[test]
    fn slow_notifications_do_not_pause_authorizations() {
        let dir = tempfile::tempdir().unwrap();
        let authorizations = Outage::in_dir(Some(dir.path()), STATE_FILE_NAME);
        let notifications = Outage::in_dir(Some(dir.path()), NOTIFY_STATE_FILE_NAME);

        fail_twice(&notifications);
        assert!(notifications.check().is_err());
        assert!(authorizations.check().is_ok());

        notifications.record(true, Duration::from_millis(3));
        assert!(notifications.check().is_ok());

        // There is no point in waiting to notify a cloud that answers nothing
        fail_twice(&authorizations);
        assert!(authorizations.check().is_err());
        assert!(notifications.check().is_err());
    }

    #[test]
    fn only_slow_failures_are_recorded_and_a_response_clears_them() {
        let dir = tempfile::tempdir().unwrap();
        let outage = Outage::in_dir(Some(dir.path()), STATE_FILE_NAME);

        outage.record(false, Duration::from_millis(3));
        outage.record(false, Duration::from_millis(3));
        assert!(outage.check().is_ok());

        outage.record(false, Duration::from_secs(5));
        assert!(outage.check().is_ok());
        fail_twice(&outage);
        assert!(outage.check().is_err());

        outage.record(true, Duration::from_millis(3));
        assert!(outage.check().is_ok());
    }

    #[test]
    fn damaged_state_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(STATE_FILE_NAME), "{").unwrap();
        let outage = Outage::in_dir(Some(dir.path()), STATE_FILE_NAME);
        assert!(outage.check().is_ok());
    }
}
