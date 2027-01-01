//! What the providers that register a command in a JSON hooks file share.

use std::{
    fs,
    io::{ErrorKind, Write},
    path::Path,
};

use anyhow::{Context, Result};
use log::warn;
use serde_json::Value;
use tempfile::NamedTempFile;

/// Reads a JSON file, or None when there is none.
pub(crate) fn read_json(path: &Path) -> Result<Option<Value>> {
    let data = match fs::read_to_string(path) {
        Ok(data) => data,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("Unable to read {}", path.display())),
    };

    serde_json::from_str(&data)
        .map(Some)
        .with_context(|| format!("Unable to parse JSON data in {}", path.display()))
}

pub(crate) fn write_json(path: &Path, json: &Value) -> Result<()> {
    let mut content = serde_json::to_string_pretty(json).context("Failed to serialize hooks")?;
    content.push('\n');
    write_text(path, &content)
}

/// Writes a file in one step, so that a tool starting at the same time does not
/// read half of it. Creates the directory if needed, and follows a link to the
/// file rather than replacing it.
pub(crate) fn write_text(path: &Path, content: &str) -> Result<()> {
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = target
        .parent()
        .with_context(|| format!("{} has no parent directory", target.display()))?;
    fs::create_dir_all(dir).with_context(|| format!("Unable to create {}", dir.display()))?;

    let mut temp = NamedTempFile::new_in(dir)
        .with_context(|| format!("Unable to create a file in {}", dir.display()))?;
    temp.write_all(content.as_bytes())
        .and_then(|()| temp.as_file().sync_all())
        .with_context(|| format!("Unable to write {}", temp.path().display()))?;
    if let Ok(metadata) = fs::metadata(&target) {
        fs::set_permissions(temp.path(), metadata.permissions())
            .with_context(|| format!("Unable to set permissions for {}", target.display()))?;
    }

    match temp.persist(&target) {
        Ok(_) => Ok(()),
        // It is mounted on its own, in a container: it can only be written in place
        Err(e) if e.error.kind() == ErrorKind::ResourceBusy => {
            warn!("Unable to replace {}: {e}", target.display());
            fs::write(&target, content)
        }
        Err(e) => Err(e.error),
    }
    .with_context(|| format!("Unable to write {}", target.display()))
}

/// The command that runs `program callback` in a POSIX shell.
pub(crate) fn sh_command(program: &Path, callback: &str) -> String {
    let program = program.display().to_string();
    let is_plain = program
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-+".contains(c));
    if is_plain {
        format!("{program} {callback}")
    } else {
        format!("'{}' {callback}", program.replace('\'', r"'\''"))
    }
}

/// The command that runs `program callback` in `cmd.exe`, started with the whole
/// command in another pair of quotes, as Codex does.
pub(crate) fn cmd_command(program: &Path, callback: &str) -> String {
    let program = program.display().to_string();
    // Such as `&` and `(`, which can be in the name of a user
    let is_plain = program
        .chars()
        .all(|c| c.is_alphanumeric() || r"\/:._-+~".contains(c));
    if is_plain {
        format!("{program} {callback}")
    } else {
        format!("\"{program}\" {callback}")
    }
}

/// The command that runs `program callback` in `PowerShell`.
pub(crate) fn powershell_command(program: &Path, callback: &str) -> String {
    let program = program.display().to_string();
    format!("& '{}' {callback}", program.replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_quoted_when_the_path_needs_it() {
        let plain = Path::new("/home/jo/.local/bin/viberails");
        assert_eq!(
            sh_command(plain, "x-callback"),
            "/home/jo/.local/bin/viberails x-callback"
        );

        let special = Path::new("/home/jo o'neil/bin/viberails");
        assert_eq!(
            sh_command(special, "x-callback"),
            r"'/home/jo o'\''neil/bin/viberails' x-callback"
        );
        assert_eq!(
            powershell_command(special, "x-callback"),
            "& '/home/jo o''neil/bin/viberails' x-callback"
        );
    }

    #[test]
    fn cmd_commands_are_quoted_when_the_path_needs_it() {
        for (program, expected) in [
            (r"C:\Users\jo\viberails.exe", r"C:\Users\jo\viberails.exe x"),
            (
                r"C:\Users\Zoé\viberails.exe",
                r"C:\Users\Zoé\viberails.exe x",
            ),
            (
                r"C:\Users\R&D\viberails.exe",
                r#""C:\Users\R&D\viberails.exe" x"#,
            ),
            (r"C:\Users\jo (2)\v.exe", r#""C:\Users\jo (2)\v.exe" x"#),
        ] {
            assert_eq!(cmd_command(Path::new(program), "x"), expected);
        }
    }

    #[cfg(windows)]
    #[test]
    fn cmd_runs_a_program_whatever_its_path() {
        use std::{os::windows::process::CommandExt, process::Command};

        let dir = tempfile::tempdir().unwrap();
        for name in ["plain", "R&D", "a (b)", "x^y", "it's, here; a=b"] {
            let program = dir.path().join(name).join("script.cmd");
            fs::create_dir_all(program.parent().unwrap()).unwrap();
            fs::write(&program, "@echo ran %1\r\n").unwrap();

            let output = Command::new("cmd.exe")
                .arg("/C")
                .raw_arg(format!("\"{}\"", cmd_command(&program, "x-callback")))
                .output()
                .unwrap();

            let stdout = String::from_utf8_lossy(&output.stdout);
            assert_eq!(stdout.trim(), "ran x-callback", "{name}: {output:?}");
        }
    }

    #[test]
    fn missing_file_is_not_an_error_and_damaged_file_is() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hooks.json");
        assert!(read_json(&file).unwrap().is_none());
        fs::write(&file, "{").unwrap();
        assert!(read_json(&file).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn writing_keeps_the_link_and_the_permissions() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("dotfiles.json");
        let link = dir.path().join("hooks.json");
        fs::write(&real, "{}").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o644)).unwrap();
        symlink(&real, &link).unwrap();

        write_json(&link, &serde_json::json!({ "version": 1 })).unwrap();

        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(read_json(&real).unwrap().unwrap()["version"], 1);
        assert_eq!(
            fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }
}
