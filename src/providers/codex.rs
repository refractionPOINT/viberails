use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::{fs, io::ErrorKind};

use anyhow::{Context, Result, anyhow};
use log::{info, warn};
use semver::Version;
use serde_json::{Value, json};
use toml::de::{DeTable, DeValue};

use crate::common::{EXECUTABLE_NAME, PROJECT_NAME};
use crate::hooks::binary_location;
use crate::providers::discovery::{DiscoveryResult, ProviderDiscovery, ProviderFactory};
use crate::providers::hook_file::{cmd_command, read_json, sh_command, write_json, write_text};
use crate::providers::{HookEntry, LLmProviderTrait, host_version};

/// Supported hooks for Codex CLI
/// Based on <https://developers.openai.com/codex/hooks>
pub const CODEX_HOOKS: &[&str] = &["PreToolUse", "UserPromptSubmit", "Stop"];

const CALLBACK: &str = "codex-callback";

/// The first version where hooks are on by default, and see file changes.
const MIN_VERSION: Version = Version::new(0, 124, 0);

/// Discovery implementation for `OpenAI` Codex CLI.
pub struct CodexDiscovery;

impl CodexDiscovery {
    /// Get the Codex config directory path.
    fn codex_dir() -> Option<PathBuf> {
        // Check CODEX_HOME env var first, then default to ~/.codex
        std::env::var("CODEX_HOME")
            .ok()
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|h| h.join(".codex")))
    }
}

impl ProviderDiscovery for CodexDiscovery {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn display_name(&self) -> &'static str {
        "OpenAI Codex CLI"
    }

    fn discover(&self) -> DiscoveryResult {
        let codex_dir = Self::codex_dir();
        let detected = codex_dir.as_ref().is_some_and(|p| p.exists() && p.is_dir());
        let detected_path = codex_dir.filter(|p| p.exists());

        DiscoveryResult {
            id: self.id(),
            display_name: self.display_name(),
            detected,
            detected_path,
            detection_hint: Some(
                "Install Codex CLI from https://developers.openai.com/codex/quickstart/".into(),
            ),
            hooks_installed: false, // Will be set by discover_with_hooks_check
        }
    }

    fn supported_hooks(&self) -> &'static [&'static str] {
        CODEX_HOOKS
    }

    fn after_install(&self) -> Option<&'static str> {
        Some(
            "Codex does not run new hooks until you approve them: start codex, enter /hooks, and \
             trust the viberails ones.",
        )
    }
}

impl ProviderFactory for CodexDiscovery {
    fn create(&self) -> Result<Box<dyn LLmProviderTrait>> {
        Ok(Box::new(Codex::new()?))
    }
}

pub struct Codex {
    command_line: String,
    hooks_file: PathBuf,
    /// Where earlier versions installed: a program that Codex only runs at the
    /// end of a turn, when there is nothing left to block.
    config_file: PathBuf,
}

impl Codex {
    pub fn new() -> Result<Self> {
        // Always use the installed binary location (~/.local/bin/viberails) rather than
        // current_exe(), so the hook command is consistent regardless of where viberails
        // is run from. This prevents duplicate hooks when running from different locations.
        let exe = binary_location()?;
        Self::with_custom_path(exe)
    }

    pub fn with_custom_path<P: AsRef<Path>>(program: P) -> Result<Self> {
        let codex_dir = CodexDiscovery::codex_dir()
            .ok_or_else(|| anyhow!("Unable to determine Codex config directory"))?;
        Ok(Self::with_codex_dir(program, &codex_dir))
    }

    pub(crate) fn with_codex_dir<P: AsRef<Path>>(program: P, codex_dir: &Path) -> Self {
        Self {
            command_line: command_line(program.as_ref()),
            hooks_file: codex_dir.join("hooks.json"),
            config_file: codex_dir.join("config.toml"),
        }
    }

    /// Adds our hook, and returns whether that changed anything.
    ///
    /// Codex asks the user to approve each hook, and remembers it by its position
    /// and content. So ours goes last, where it does not move the others, and is
    /// left alone when it is already there.
    pub(crate) fn install_into(&self, hook_type: &str, json: &mut Value) -> Result<bool> {
        let groups = json
            .as_object_mut()
            .ok_or_else(|| {
                anyhow!(
                    "Expected root of {} to be a JSON object",
                    self.hooks_file.display()
                )
            })?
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

        let hook = json!({ "type": "command", "command": self.command_line, "timeout": 30 });

        // At most one: the binary may have moved since it was installed
        let ours = groups
            .iter_mut()
            .filter_map(|group| group.get_mut("hooks")?.as_array_mut())
            .flatten()
            .find(|h| is_our_hook(h));
        if let Some(ours) = ours {
            let changed = *ours != hook;
            *ours = hook;
            return Ok(changed);
        }

        groups.push(json!({ "hooks": [hook] }));
        Ok(true)
    }

    fn uninstall_hook(&self, hook_type: &str) -> Result<()> {
        info!(
            "Uninstalling {hook_type} from {}",
            self.hooks_file.display()
        );

        if let Some(mut json) = read_json(&self.hooks_file)?
            && uninstall_from(hook_type, &mut json)
        {
            if json == json!({ "hooks": {} }) {
                fs::remove_file(&self.hooks_file)
                    .with_context(|| format!("Unable to remove {}", self.hooks_file.display()))?;
            } else {
                write_json(&self.hooks_file, &json)?;
            }
        } else {
            warn!("No {hook_type} hook in {}", self.hooks_file.display());
        }
        Ok(())
    }

    /// Removes the `notify` program of earlier versions from `config.toml`.
    fn remove_notify(&self) -> Result<()> {
        let config = match fs::read_to_string(&self.config_file) {
            Ok(config) => config,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("Unable to read {}", self.config_file.display()));
            }
        };
        let Some(without) = without_our_notify(&config) else {
            return Ok(());
        };
        info!("Removing notify from {}", self.config_file.display());
        write_text(&self.config_file, &without)
    }
}

/// Codex runs the command with `cmd.exe` on Windows, and with the user's shell
/// everywhere else.
fn command_line(program: &Path) -> String {
    if cfg!(windows) {
        cmd_command(program, CALLBACK)
    } else {
        sh_command(program, CALLBACK)
    }
}

fn is_our_hook(hook: &Value) -> bool {
    hook.get("command")
        .and_then(Value::as_str)
        .is_some_and(|cmd| cmd.contains(PROJECT_NAME) && cmd.ends_with(CALLBACK))
}

/// Removes our hook for an event, and returns whether there was one.
pub(crate) fn uninstall_from(hook_type: &str, json: &mut Value) -> bool {
    let Some(events) = json.get_mut("hooks").and_then(Value::as_object_mut) else {
        return false;
    };
    let Some(groups) = events.get_mut(hook_type).and_then(Value::as_array_mut) else {
        return false;
    };

    let mut removed = false;
    groups.retain_mut(|group| {
        let Some(hooks) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
            return true;
        };
        let before = hooks.len();
        hooks.retain(|h| !is_our_hook(h));
        if hooks.len() == before {
            return true;
        }
        removed = true;
        !hooks.is_empty()
    });
    if removed && groups.is_empty() {
        events.remove(hook_type);
    }
    removed
}

/// Returns the configuration without its `notify` line, if that is ours. The rest
/// is the user's file, and keeps its comments and its layout.
pub(crate) fn without_our_notify(config: &str) -> Option<String> {
    let table = DeTable::parse(config)
        .inspect_err(|e| warn!("Unable to parse the Codex configuration: {e}"))
        .ok()?;
    let (key, value) = table.get_ref().get_key_value("notify")?;
    let DeValue::Array(args) = value.get_ref() else {
        return None;
    };
    let mut args = args.iter().map(|arg| arg.get_ref().as_str());
    let is_ours = args.next()??.ends_with(EXECUTABLE_NAME) && args.next()?? == CALLBACK;
    if !is_ours {
        return None;
    }

    let before = config.get(..key.span().start)?;
    let after = config.get(value.span().end..)?;
    let before = before
        .rfind('\n')
        .map_or("", |end| before.get(..=end).unwrap_or_default());
    let after = after.split_once('\n').map_or("", |(_, rest)| rest);
    Some(format!("{before}{after}"))
}

impl Display for Codex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Codex")
    }
}

impl LLmProviderTrait for Codex {
    fn check_host(&self) -> Result<()> {
        host_version::require("OpenAI Codex CLI", "codex", &MIN_VERSION)
    }

    fn install(&self, hook_type: &str) -> Result<()> {
        info!("Installing {hook_type} in {}", self.hooks_file.display());

        let mut json = read_json(&self.hooks_file)?.unwrap_or_else(|| json!({}));
        if self.install_into(hook_type, &mut json)? {
            write_json(&self.hooks_file, &json)?;
        }

        self.remove_notify()
    }

    fn uninstall(&self, hook_type: &str) -> Result<()> {
        // The one of an earlier version goes even if the hooks cannot be read
        let uninstalled = self.uninstall_hook(hook_type);
        self.remove_notify()?;
        uninstalled
    }

    /// Adds the hooks next to the `notify` program. That one stays until the next
    /// install, as it is all there is until the user approves the hooks.
    fn refresh(&self) -> Result<bool> {
        let has_notify = fs::read_to_string(&self.config_file)
            .is_ok_and(|config| without_our_notify(&config).is_some());
        if !has_notify {
            return Ok(false);
        }

        let mut json = read_json(&self.hooks_file)?.unwrap_or_else(|| json!({}));
        let mut changed = false;
        for hook_type in CODEX_HOOKS {
            changed |= self.install_into(hook_type, &mut json)?;
        }
        if changed {
            write_json(&self.hooks_file, &json)?;
        }
        Ok(changed)
    }

    fn list(&self) -> Result<Vec<HookEntry>> {
        let mut entries = Vec::new();

        // A damaged file must not hide the program of an earlier version, below
        let json = read_json(&self.hooks_file).unwrap_or_else(|e| {
            warn!("{e:#}");
            None
        });
        let json = json.unwrap_or_default();
        for (hook_type, groups) in json
            .get("hooks")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            for group in groups.as_array().into_iter().flatten() {
                let matcher = group.get("matcher").and_then(Value::as_str).unwrap_or("*");
                for hook in group
                    .get("hooks")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if let Some(command) = hook.get("command").and_then(Value::as_str) {
                        entries.push(HookEntry {
                            hook_type: hook_type.clone(),
                            matcher: matcher.to_string(),
                            command: command.to_string(),
                        });
                    }
                }
            }
        }

        // The one of an earlier version, for uninstall to find it
        if let Ok(config) = fs::read_to_string(&self.config_file)
            && without_our_notify(&config).is_some()
        {
            entries.push(HookEntry {
                hook_type: "notify".to_string(),
                matcher: "*".to_string(),
                command: self.command_line.clone(),
            });
        }

        Ok(entries)
    }

    /// Codex gives the response in the event, and does not document the format of
    /// its transcripts.
    fn enrich_stop_event(&self, mut value: Value) -> Value {
        if let Some(response) = value.get("last_assistant_message").cloned()
            && response.is_string()
            && let Some(event) = value.as_object_mut()
        {
            event.insert("assistant_response".to_string(), response);
        }
        value
    }
}
