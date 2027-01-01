//! Brings the integrations installed by an earlier version up to date.

use std::{env, fs, path::Path};

use anyhow::Result;
use log::{info, warn};

use super::install::binary_location;
use crate::{
    common::{PROJECT_VERSION, project_data_dir},
    providers::ProviderRegistry,
};

const STATE_FILE_NAME: &str = "hooks_version";

/// Updates what an earlier version installed in the AI tools.
///
/// An upgrade replaces the binary, but not the files that are in the tools. This
/// runs after each command, hooks included, and does something once per version.
/// It only updates what is installed: it never adds viberails to a tool.
///
/// Parameters: None
///
/// Returns: the names of the tools whose integration was updated
pub fn refresh_hooks() -> Result<Vec<&'static str>> {
    // Another binary, such as a development build, is not what the tools run.
    if binary_location()? != env::current_exe()? {
        return Ok(Vec::new());
    }

    refresh_once(&project_data_dir()?.join(STATE_FILE_NAME), refresh_all)
}

fn refresh_once<T: Default>(state: &Path, refresh: impl FnOnce() -> T) -> Result<T> {
    if fs::read_to_string(state).is_ok_and(|version| version.trim() == PROJECT_VERSION) {
        return Ok(T::default());
    }

    // Recorded first, as failing again after each command would help no one.
    fs::write(state, PROJECT_VERSION)?;
    Ok(refresh())
}

fn refresh_all() -> Vec<&'static str> {
    let registry = ProviderRegistry::new();
    let mut updated = Vec::new();

    for factory in registry.all() {
        match factory.create().and_then(|provider| provider.refresh()) {
            Ok(true) => {
                info!("Updated the {} integration", factory.display_name());
                updated.push(factory.display_name());
            }
            Ok(false) => {}
            Err(e) => warn!(
                "Unable to update the {} integration: {e:#}",
                factory.display_name()
            ),
        }
    }

    updated
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refreshes_once_per_version() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join(STATE_FILE_NAME);

        assert_eq!(refresh_once(&state, || 1).unwrap(), 1);
        assert_eq!(refresh_once(&state, || 1).unwrap(), 0);

        fs::write(&state, "0.0.1").unwrap();
        assert_eq!(refresh_once(&state, || 1).unwrap(), 1);
        assert_eq!(refresh_once(&state, || 1).unwrap(), 0);
    }
}
