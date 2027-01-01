//! The version of an AI tool on this machine, for the hooks that need a recent one.

use std::{
    io::Read,
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use anyhow::{Result, bail};
use log::warn;
use semver::Version;

/// A tool use may be waiting, when this runs in a hook after an upgrade.
const TIMEOUT: Duration = Duration::from_secs(5);

/// Fails when the tool in the path is older than `min`.
///
/// A version that cannot be told is taken as recent enough: the tool may not have
/// a command, such as a desktop application, and the user asked for the hooks.
///
/// Parameters:
///   - `display_name`: The tool, for the error
///   - `program`: Its command
///   - `min`: The oldest version that is accepted
pub(crate) fn require(display_name: &str, program: &str, min: &Version) -> Result<()> {
    if !is_recent(display_name, program, min)? {
        warn!("Unable to tell the version of {display_name}, assuming {min} or later");
    }
    Ok(())
}

/// Like `require`, but also fails when the version cannot be told. For what the
/// user did not ask for, and that an older version would not start with.
pub(crate) fn require_known(display_name: &str, program: &str, min: &Version) -> Result<()> {
    if !is_recent(display_name, program, min)? {
        bail!("Unable to tell whether {display_name} is {min} or later");
    }
    Ok(())
}

/// Returns false when the version cannot be told, and fails when it is too old.
fn is_recent(display_name: &str, program: &str, min: &Version) -> Result<bool> {
    // On Windows, npm installs a script, which its bare name does not find
    let version = version_of(Path::new(program))
        .or_else(|| cfg!(windows).then(|| version_of(Path::new(&format!("{program}.cmd"))))?);

    match version {
        Some(version) if is_too_old(&version, min) => {
            bail!("{display_name} {version} is too old, upgrade it to {min} or later")
        }
        version => Ok(version.is_some()),
    }
}

/// Development builds have version 0.0.0, and are recent.
fn is_too_old(version: &Version, min: &Version) -> bool {
    (version.major, version.minor, version.patch) != (0, 0, 0) && version < min
}

fn version_of(program: &Path) -> Option<Version> {
    let mut command = Command::new(program);
    command.arg("--version");
    parse_version(&output_within(command, TIMEOUT)?)
}

/// Parses `1.19.6`, `opencode v2.7.0`, `codex-cli 0.180.0`, or
/// `GitHub Copilot CLI 1.0.129.` with more text after it.
fn parse_version(output: &str) -> Option<Version> {
    output
        .split_whitespace()
        .find_map(|word| Version::parse(word.trim_start_matches('v').trim_end_matches('.')).ok())
}

/// What a command prints, or None when it cannot be started or takes too long.
fn output_within(mut command: Command, timeout: Duration) -> Option<String> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;

    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut output = Vec::new();
        let _ = stdout.read_to_end(&mut output);
        let _ = sender.send(output);
    });
    let output = receiver.recv_timeout(timeout).ok();

    // Either it has nothing more to say, or it had its time
    let _ = child.kill();
    let _ = child.wait();

    Some(String::from_utf8_lossy(&output?).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: Version = Version::new(1, 3, 4);

    #[test]
    fn finds_the_version_in_what_the_tools_print() {
        for (output, expected) in [
            ("1.19.6\n", "1.19.6"),
            ("opencode v2.7.0\n", "2.7.0"),
            ("codex-cli 0.180.0\n", "0.180.0"),
            (
                "GitHub Copilot CLI 1.0.129.\nRun 'copilot update' to check for updates.\n",
                "1.0.129",
            ),
        ] {
            assert_eq!(parse_version(output).unwrap().to_string(), expected);
        }
        assert!(parse_version("").is_none());
        assert!(parse_version("unknown command").is_none());
    }

    #[test]
    fn only_old_releases_are_too_old() {
        for (version, too_old) in [
            ("2.7.0", false),
            ("1.3.4", false),
            ("1.3.3", true),
            ("0.15.31", true),
            ("0.0.0-dev-202612301234", false),
        ] {
            let version = Version::parse(version).unwrap();
            assert_eq!(is_too_old(&version, &MIN), too_old, "{version}");
        }
    }

    #[test]
    fn a_tool_that_is_not_in_the_path_is_only_accepted_on_request() {
        assert!(require("Tool", "viberails-no-such-program", &MIN).is_ok());
        assert!(require_known("Tool", "viberails-no-such-program", &MIN).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn runs_the_script_npm_installs() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("tool.cmd");
        std::fs::write(&script, "@echo 1.2.27\r\n").unwrap();
        assert_eq!(version_of(&script).unwrap().to_string(), "1.2.27");
    }

    #[cfg(unix)]
    #[test]
    fn does_not_wait_for_a_tool_that_hangs() {
        let start = std::time::Instant::now();
        let mut command = Command::new("sleep");
        command.arg("30");
        assert!(output_within(command, Duration::from_millis(50)).is_none());
        assert!(start.elapsed() < Duration::from_secs(10));
    }
}
