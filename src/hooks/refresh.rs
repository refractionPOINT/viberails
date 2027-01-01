//! Brings the integrations installed by an earlier version up to date.

use std::{
    env, fs,
    hash::{DefaultHasher, Hash, Hasher},
    io::ErrorKind,
    path::Path,
    time::Duration,
};

use anyhow::Result;
use log::{info, warn};

use super::install::{binary_location, is_current_executable};
use crate::{
    common::{PROJECT_VERSION, project_data_dir},
    providers::ProviderRegistry,
};

const STATE_FILE_NAME: &str = "hooks_version";

/// The tools a hook updated, until there is someone to tell.
const NOTICE_FILE_NAME: &str = "hooks_updated";

/// What moves the configuration of a tool elsewhere. It may only be set in the
/// shell this tool is started from, so a hook of another one does not find it.
const LOCATION_VARIABLES: &[&str] = &["CODEX_HOME", "XDG_CONFIG_HOME"];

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
/// Parameters:
///   - `is_callback`: Whether an AI tool runs this, and no one sees what it prints
///
/// Returns: the names of the tools to tell the user about, as some have to be
/// restarted, or need an approval. What a hook updated is told by the next command.
pub fn refresh_hooks(is_callback: bool) -> Result<Vec<String>> {
    // Another binary, such as a development build, is not what the tools run.
    if !is_current_executable(&binary_location()?) {
        return Ok(Vec::new());
    }

    let dir = project_data_dir()?;
    let updated = refresh_once(&dir.join(state_file_name()), refresh_all)?;
    take_notice(&dir.join(NOTICE_FILE_NAME), updated, is_callback)
}

/// The state is kept for each place the tools can be configured in.
fn state_file_name() -> String {
    let locations: Vec<_> = LOCATION_VARIABLES.iter().map(env::var_os).collect();
    if locations.iter().all(Option::is_none) {
        return STATE_FILE_NAME.to_string();
    }
    let mut hasher = DefaultHasher::new();
    locations.hash(&mut hasher);
    format!("{STATE_FILE_NAME}_{:016x}", hasher.finish())
}

fn take_notice(file: &Path, updated: Vec<String>, is_callback: bool) -> Result<Vec<String>> {
    if is_callback && updated.is_empty() {
        return Ok(Vec::new());
    }

    let mut names = match fs::read_to_string(file) {
        Ok(names) => names.lines().map(String::from).collect(),
        Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    for name in updated {
        if !names.contains(&name) {
            names.push(name);
        }
    }

    if is_callback {
        fs::write(file, names.join("\n"))?;
        return Ok(Vec::new());
    }
    if file.exists() {
        fs::remove_file(file)?;
    }
    Ok(names)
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

fn refresh_all() -> (Vec<String>, bool) {
    let registry = ProviderRegistry::new();
    let mut updated = Vec::new();
    let mut complete = true;

    for factory in registry.all() {
        match factory.create().and_then(|provider| provider.refresh()) {
            Ok(true) => {
                info!("Updated the {} integration", factory.display_name());
                updated.push(factory.display_name().to_string());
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
    fn what_a_hook_updated_is_told_once_by_the_next_command() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(NOTICE_FILE_NAME);
        let notice = |updated: &[&str], is_callback| {
            let updated = updated.iter().map(ToString::to_string).collect();
            take_notice(&file, updated, is_callback).unwrap()
        };

        assert!(notice(&[], false).is_empty());
        assert!(notice(&["Codex"], true).is_empty());
        assert!(notice(&[], true).is_empty());
        assert!(notice(&["OpenClaw", "Codex"], true).is_empty());

        assert_eq!(
            notice(&["OpenCode"], false),
            ["Codex", "OpenClaw", "OpenCode"]
        );
        assert!(notice(&[], false).is_empty());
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
