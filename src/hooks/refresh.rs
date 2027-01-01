//! Brings the integrations installed by an earlier version up to date.

use std::{fs, path::Path, time::Duration};

use anyhow::Result;
use log::{info, warn};

use super::install::{binary_location, is_current_executable};
use crate::{
    common::{PROJECT_VERSION, project_data_dir},
    providers::ProviderRegistry,
};

const STATE_FILE_NAME: &str = "hooks_version";

/// Follows the version in the state file when a tool could not be updated.
const INCOMPLETE: &str = " incomplete";

/// How long to wait before trying these tools again.
const RETRY_AFTER: Duration = Duration::from_secs(3600);

/// Updates what an earlier version installed in the AI tools.
///
/// An upgrade replaces the binary, but not the files that are in the tools. This
/// runs after each command, hooks included, and does something once per version,
/// or once an hour for as long as a tool cannot be updated.
/// It only updates what is installed: it never adds viberails to a tool.
///
/// Parameters: None
///
/// Returns: the names of the tools whose integration was updated
pub fn refresh_hooks() -> Result<Vec<&'static str>> {
    // Another binary, such as a development build, is not what the tools run.
    if !is_current_executable(&binary_location()?) {
        return Ok(Vec::new());
    }

    refresh_once(&project_data_dir()?.join(STATE_FILE_NAME), refresh_all)
}

/// Parameters:
///   - `state`: the file that remembers what was done
///   - `refresh`: returns its result, and whether everything could be updated
fn refresh_once<T: Default>(state: &Path, refresh: impl FnOnce() -> (T, bool)) -> Result<T> {
    if !is_due(state) {
        return Ok(T::default());
    }

    // Recorded first, as failing again after each command would help no one.
    fs::write(state, format!("{PROJECT_VERSION}{INCOMPLETE}"))?;
    let (result, complete) = refresh();
    if complete {
        fs::write(state, PROJECT_VERSION)?;
    }
    Ok(result)
}

fn is_due(state: &Path) -> bool {
    let Ok(content) = fs::read_to_string(state) else {
        return true;
    };
    match content.trim().strip_prefix(PROJECT_VERSION) {
        Some("") => false,
        Some(INCOMPLETE) => fs::metadata(state)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_none_or(|age| age >= RETRY_AFTER),
        _ => true,
    }
}

fn refresh_all() -> (Vec<&'static str>, bool) {
    let registry = ProviderRegistry::new();
    let mut updated = Vec::new();
    let mut complete = true;

    for factory in registry.all() {
        match factory.create().and_then(|provider| provider.refresh()) {
            Ok(true) => {
                info!("Updated the {} integration", factory.display_name());
                updated.push(factory.display_name());
            }
            Ok(false) => {}
            Err(e) => {
                complete = false;
                warn!(
                    "Unable to update the {} integration: {e:#}",
                    factory.display_name()
                );
            }
        }
    }

    (updated, complete)
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;

    #[test]
    fn refreshes_once_per_version() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join(STATE_FILE_NAME);

        assert_eq!(refresh_once(&state, || (1, true)).unwrap(), 1);
        assert_eq!(refresh_once(&state, || (1, true)).unwrap(), 0);

        for earlier in ["0.0.0", "0.0.0 incomplete", "", "damaged"] {
            fs::write(&state, earlier).unwrap();
            assert_eq!(refresh_once(&state, || (1, true)).unwrap(), 1);
            assert_eq!(refresh_once(&state, || (1, true)).unwrap(), 0);
        }
    }

    #[test]
    fn a_failure_is_tried_again_later() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join(STATE_FILE_NAME);
        let an_hour_passes = || {
            fs::File::options()
                .write(true)
                .open(&state)
                .and_then(|file| file.set_modified(SystemTime::now() - RETRY_AFTER))
                .unwrap();
        };

        assert_eq!(refresh_once(&state, || (1, false)).unwrap(), 1);
        assert_eq!(refresh_once(&state, || (1, true)).unwrap(), 0);

        an_hour_passes();
        assert_eq!(refresh_once(&state, || (1, true)).unwrap(), 1);

        an_hour_passes();
        assert_eq!(refresh_once(&state, || (1, true)).unwrap(), 0);
    }
}
