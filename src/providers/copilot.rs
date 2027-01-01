use std::fmt::Display;
use std::io::{BufWriter, Stdout, Write};
use std::{
    env, fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow};
use log::{debug, info, warn};
use semver::Version;
use serde_json::{Value, json};

use crate::common::PROJECT_NAME;
use crate::hooks::binary_location;
use crate::providers::discovery::{DiscoveryResult, ProviderDiscovery, ProviderFactory};
use crate::providers::hook_file::{powershell_command, read_json, sh_command, write_json};
use crate::providers::{HookAnswer, HookDecision, HookEntry, LLmProviderTrait, host_version};

/// Supported hooks for GitHub Copilot CLI
/// Based on <https://docs.github.com/en/copilot/reference/hooks-configuration>
///
/// Copilot accepts each event under two names, and the name selects the format
/// of the payload. With these ones it is the format of Claude Code, tool names
/// included, so that the same rules apply to both.
///
/// `PostToolUse` is not one of them: it was sent to the cloud as a second request
/// to authorize a tool that had already run.
pub const COPILOT_HOOKS: &[&str] = &["PreToolUse", "UserPromptSubmit"];

const CALLBACK: &str = "copilot-callback";

/// The first version with this format of the payload, for hooks of the user.
const MIN_VERSION: Version = Version::new(1, 0, 21);

/// Discovery implementation for GitHub Copilot CLI.
pub struct CopilotDiscovery;

impl CopilotDiscovery {
    /// Get the Copilot directory: `$COPILOT_HOME`, or `~/.copilot`.
    fn copilot_dir() -> Option<PathBuf> {
        env::var_os("COPILOT_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|h| h.join(".copilot")))
    }
}

impl ProviderDiscovery for CopilotDiscovery {
    fn id(&self) -> &'static str {
        "copilot"
    }

    fn display_name(&self) -> &'static str {
        "GitHub Copilot CLI"
    }

    fn discover(&self) -> DiscoveryResult {
        let copilot_dir = Self::copilot_dir();
        let detected = copilot_dir
            .as_ref()
            .is_some_and(|p| p.exists() && p.is_dir());
        let detected_path = copilot_dir.filter(|p| p.exists());

        DiscoveryResult {
            id: self.id(),
            display_name: self.display_name(),
            detected,
            detected_path,
            detection_hint: Some(
                "Install GitHub Copilot CLI from https://docs.github.com/en/copilot/using-github-copilot/using-github-copilot-in-the-command-line".into(),
            ),
            hooks_installed: false, // Will be set by discover_with_hooks_check
        }
    }

    fn supported_hooks(&self) -> &'static [&'static str] {
        COPILOT_HOOKS
    }
}

impl ProviderFactory for CopilotDiscovery {
    fn create(&self) -> Result<Box<dyn LLmProviderTrait>> {
        Ok(Box::new(Copilot::new()?))
    }
}

pub struct Copilot {
    program: PathBuf,
    /// Our own file among the user's hooks, which apply to every repository.
    hooks_file: PathBuf,
    /// Where earlier versions installed: a file of the repository, shared with
    /// everyone who works on it.
    repo_hooks_file: Option<PathBuf>,
}

impl Copilot {
    pub fn new() -> Result<Self> {
        // Always use the installed binary location (~/.local/bin/viberails) rather than
        // current_exe(), so the hook command is consistent regardless of where viberails
        // is run from.
        let exe = binary_location()?;
        Self::with_custom_path(exe)
    }

    pub fn with_custom_path<P: AsRef<Path>>(program: P) -> Result<Self> {
        let hooks_file = CopilotDiscovery::copilot_dir()
            .ok_or_else(|| anyhow!("Unable to determine the Copilot directory"))?
            .join("hooks")
            .join(format!("{PROJECT_NAME}.json"));
        debug!("Copilot hooks file: {}", hooks_file.display());

        Ok(Self {
            program: program.as_ref().to_path_buf(),
            hooks_file,
            repo_hooks_file: env::current_dir()
                .ok()
                .map(|dir| Self::repo_hooks_file(&dir)),
        })
    }

    /// Create a Copilot provider with explicit paths.
    /// Used for testing only.
    #[cfg(test)]
    pub fn with_test_paths<P: AsRef<Path>>(
        program: P,
        hooks_file: PathBuf,
        repo_hooks_file: Option<PathBuf>,
    ) -> Self {
        Self {
            program: program.as_ref().to_path_buf(),
            hooks_file,
            repo_hooks_file,
        }
    }

    /// The file earlier versions installed in when they were run in `dir`: at the
    /// root of the git repository, or in `dir` itself outside of one.
    ///
    /// `.git` may be a directory (normal repo) or a file (submodule / linked worktree);
    /// either one marks the working tree root, which is what we want.
    pub(crate) fn repo_hooks_file(dir: &Path) -> PathBuf {
        dir.ancestors()
            .find(|dir| dir.join(".git").exists())
            .unwrap_or(dir)
            .join(".github")
            .join("hooks")
            .join("hooks.json")
    }

    /// Our hook, for each shell Copilot may run it with.
    fn hook(&self) -> Value {
        json!({
            "type": "command",
            "bash": sh_command(&self.program, CALLBACK),
            "powershell": powershell_command(&self.program, CALLBACK),
            "comment": format!("{PROJECT_NAME} security hook"),
        })
    }

    pub(crate) fn install_into(&self, hook_type: &str, json: &mut Value) -> Result<()> {
        let root = json.as_object_mut().ok_or_else(|| {
            anyhow!(
                "Expected root of {} to be a JSON object",
                self.hooks_file.display()
            )
        })?;

        // Ensure version field exists
        root.entry("version").or_insert(json!(1));

        let hook_type_arr = root
            .entry("hooks")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .ok_or_else(|| {
                anyhow!(
                    "Expected 'hooks' field in {} to be an object",
                    self.hooks_file.display()
                )
            })?
            .entry(hook_type)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .ok_or_else(|| {
                anyhow!(
                    "Expected 'hooks.{hook_type}' field in {} to be an array",
                    self.hooks_file.display()
                )
            })?;

        // Replace ours, as the binary may have moved
        hook_type_arr.retain(|h| !is_our_hook(h));
        hook_type_arr.insert(0, self.hook());

        Ok(())
    }

    /// Removes our hooks from the file of the repository. This is not what makes
    /// the install or the uninstall succeed, so it only reports errors.
    fn clean_repository(&self) {
        let Some(file) = &self.repo_hooks_file else {
            return;
        };
        match remove_our_hooks(file, None) {
            Ok(false) => {}
            Ok(true) => eprintln!(
                "Removed the {PROJECT_NAME} hooks from {}. If this file is committed, commit the \
                 change too: those hooks block every Copilot command of anyone who does not have \
                 {PROJECT_NAME} at the same path.",
                file.display()
            ),
            Err(e) => eprintln!("Unable to look for old {PROJECT_NAME} hooks: {e:#}"),
        }
    }
}

fn hook_command(hook: &Value) -> Option<&str> {
    ["bash", "powershell", "command"]
        .iter()
        .find_map(|field| hook.get(field)?.as_str())
}

fn is_our_hook(hook: &Value) -> bool {
    hook_command(hook).is_some_and(|cmd| cmd.contains(PROJECT_NAME) && cmd.ends_with(CALLBACK))
}

/// Removes our hooks for one event, or for all of them, and returns whether
/// there were any.
pub(crate) fn uninstall_from(hook_type: Option<&str>, json: &mut Value) -> bool {
    let Some(hooks) = json.get_mut("hooks").and_then(Value::as_object_mut) else {
        return false;
    };

    let mut removed = false;
    for (name, entries) in hooks.iter_mut() {
        if hook_type.is_none_or(|wanted| wanted == name)
            && let Some(entries) = entries.as_array_mut()
        {
            let before = entries.len();
            entries.retain(|h| !is_our_hook(h));
            removed |= entries.len() != before;
        }
    }
    removed
}

/// Same as `uninstall_from` for a file, which is deleted if nothing is left in it.
fn remove_our_hooks(file: &Path, hook_type: Option<&str>) -> Result<bool> {
    let Some(mut json) = read_json(file)? else {
        return Ok(false);
    };
    if !uninstall_from(hook_type, &mut json) {
        return Ok(false);
    }

    if is_empty_hooks_file(&json) {
        fs::remove_file(file).with_context(|| format!("Unable to remove {}", file.display()))?;
    } else {
        write_json(file, &json)?;
    }
    Ok(true)
}

fn is_empty_hooks_file(json: &Value) -> bool {
    json.as_object().is_some_and(|root| {
        root.iter().all(|(key, value)| match key.as_str() {
            "version" => true,
            "hooks" => value.as_object().is_some_and(|hooks| {
                hooks
                    .values()
                    .all(|entries| entries.as_array().is_some_and(Vec::is_empty))
            }),
            _ => false,
        })
    })
}

fn entries(json: &Value) -> Vec<HookEntry> {
    let Some(hooks) = json.get("hooks").and_then(Value::as_object) else {
        return Vec::new();
    };

    hooks
        .iter()
        .filter_map(|(hook_type, entries)| Some((hook_type, entries.as_array()?)))
        .flat_map(|(hook_type, entries)| {
            entries.iter().filter_map(|hook| {
                Some(HookEntry {
                    hook_type: hook_type.clone(),
                    matcher: "*".to_string(),
                    command: hook_command(hook)?.to_string(),
                })
            })
        })
        .collect()
}

impl Display for Copilot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Copilot")
    }
}

impl LLmProviderTrait for Copilot {
    fn check_host(&self) -> Result<()> {
        host_version::require("GitHub Copilot CLI", "copilot", &MIN_VERSION)
    }

    fn install(&self, hook_type: &str) -> Result<()> {
        info!("Installing {hook_type} in {}", self.hooks_file.display());

        let mut json = read_json(&self.hooks_file)?.unwrap_or_else(|| json!({}));
        self.install_into(hook_type, &mut json)?;
        write_json(&self.hooks_file, &json)?;

        self.clean_repository();
        Ok(())
    }

    fn uninstall(&self, hook_type: &str) -> Result<()> {
        info!(
            "Uninstalling {hook_type} from {}",
            self.hooks_file.display()
        );

        if !remove_our_hooks(&self.hooks_file, Some(hook_type))? {
            warn!("No {hook_type} hook in {}", self.hooks_file.display());
        }

        self.clean_repository();
        Ok(())
    }

    fn list(&self) -> Result<Vec<HookEntry>> {
        let mut hooks = read_json(&self.hooks_file)?
            .as_ref()
            .map_or_else(Vec::new, entries);

        // The ones of an earlier version, for uninstall to find them
        if let Some(file) = &self.repo_hooks_file
            && let Ok(Some(mut json)) = read_json(file)
            && let Some(events) = json.get_mut("hooks").and_then(Value::as_object_mut)
        {
            for entries in events.values_mut().filter_map(Value::as_array_mut) {
                entries.retain(is_our_hook);
            }
            hooks.extend(entries(&json));
        }

        Ok(hooks)
    }

    /// Copilot denies a tool use when its hook exits with an error, which must not
    /// happen unless the user asked to fail closed.
    fn report_failure(&self, error: anyhow::Error) -> Result<()> {
        eprintln!("{PROJECT_NAME}: {error:#}");
        Ok(())
    }

    /// Override `write_answer` for Copilot's permission decision format.
    /// Copilot CLI expects `permissionDecision`/`permissionDecisionReason` instead
    /// of the default `decision`/`reason` format used by Claude Code and Cursor.
    fn write_answer(&self, writer: &mut BufWriter<Stdout>, answer: HookAnswer) -> Result<()> {
        match answer.decision {
            HookDecision::Approve => {
                // No output on approve -- exit 0 with no output means "allow"
                info!("decision: approve (no output, exit 0)");
                Ok(())
            }
            HookDecision::Block => {
                // Copilot expects: {"permissionDecision":"deny","permissionDecisionReason":"..."}
                let copilot_response = json!({
                    "permissionDecision": "deny",
                    "permissionDecisionReason": answer.reason.as_deref()
                        .unwrap_or("Blocked by viberails policy")
                });

                let resp_string = serde_json::to_string(&copilot_response)
                    .context("Failed to serialize Copilot hook response")?;

                info!("decision json: {resp_string}");

                writer
                    .write_all(resp_string.as_bytes())
                    .context("Failed to write hook response to stdout")?;
                writer.flush().context("Failed to flush hook response")?;

                Ok(())
            }
        }
    }
}
