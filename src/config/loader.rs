#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::{
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

use crate::tui::{ConfigEntry, ConfigView};
use anyhow::{Context, Result, ensure};
use bon::Builder;
use log::{debug, info, warn};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use uuid::Uuid;

use crate::{
    PROJECT_NAME,
    common::{project_config_dir, project_config_dir_path},
    hooks::{binary_location, install_binary},
    providers::write_text,
};

use colored::Colorize;

const CONFIG_FILE_NAME: &str = "config.json";

/// Keeps the install ID of a configuration that was written without one.
const INSTALL_ID_FILE_NAME: &str = "install_id";

#[derive(clap::Args)]
pub struct ConfigureArgs {
    /// Accept command on cloud failure
    #[arg(long)]
    fail_open: Option<bool>,

    /// Send tool use events to cloud for authorization
    #[arg(long)]
    audit_tool_use: Option<bool>,

    /// Send prompt/chat events to cloud for audit logging
    #[arg(long)]
    audit_prompts: Option<bool>,
}

#[derive(clap::Args)]
pub struct JoinTeamArgs {
    /// Team URL to join (obtained from init-team on another machine)
    pub url: String,
}

#[derive(Serialize, Deserialize, Builder)]
#[allow(clippy::struct_excessive_bools)]
#[serde(default)]
pub struct UserConfig {
    pub fail_open: bool,
    /// Send tool use events to cloud for authorization (default: true)
    #[builder(default = true)]
    pub audit_tool_use: bool,
    /// Send prompt/chat events to cloud for audit logging (default: true)
    #[builder(default = true)]
    pub audit_prompts: bool,
    /// Enable debug mode for verbose logging (default: false)
    #[builder(default = false)]
    pub debug: bool,
    /// Enable automatic upgrade checks on exit (default: true).
    ///
    /// When enabled, viberails performs a silent background check for updates
    /// before exiting (after command execution completes).
    ///
    /// Note: There is no CLI command to toggle this setting. To disable auto-upgrades,
    /// manually edit `~/.config/viberails/config.json` and set `"auto_upgrade": false`.
    #[builder(default = true)]
    pub auto_upgrade: bool,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LcOrg {
    pub oid: String,
    pub name: String,
    pub url: String,
}

impl LcOrg {
    #[must_use]
    pub fn authorized(&self) -> bool {
        !self.url.is_empty() && !self.oid.is_empty()
    }
}

impl Default for UserConfig {
    fn default() -> Self {
        Self {
            fail_open: true,
            audit_tool_use: true,
            audit_prompts: true,
            debug: false,
            auto_upgrade: true,
        }
    }
}

/// Settings that are left out have their default value.
#[derive(Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub user: UserConfig,
    /// Empty when it was left out, until `load` gives it a value.
    #[serde(default)]
    pub install_id: String,
    #[serde(default)]
    pub org: LcOrg,
}

fn new_install_id() -> String {
    Uuid::new_v4().to_string()
}

/// The ID in this file, which gets a new one if it does not exist. AI tools run
/// several hooks at once, and only the first one to create it chooses the ID.
fn shared_install_id(file: &Path) -> Result<String> {
    let dir = file.parent().context("No directory for the install id")?;
    let id = new_install_id();

    let mut temp = NamedTempFile::new_in(dir)?;
    temp.write_all(id.as_bytes())?;
    match temp.persist_noclobber(file) {
        Ok(_) => Ok(id),
        Err(e) if e.error.kind() == ErrorKind::AlreadyExists => {
            let id = fs::read_to_string(file)?.trim().to_string();
            ensure!(!id.is_empty(), "{} is empty", file.display());
            Ok(id)
        }
        Err(e) => Err(e.error.into()),
    }
}

impl Config {
    pub(crate) fn load_existing(config_file: &Path) -> Result<Self> {
        let config_string = read_config(config_file)?;

        let config: Config = serde_json::from_str(&config_string)
            .context("Unable to deserialize configuration data")?;

        Ok(config)
    }

    /// Gives an ID to this installation, and saves it: each hook is a new process,
    /// and would otherwise look like another installation to the cloud.
    pub(crate) fn add_install_id(&mut self, config_file: &Path) {
        self.install_id = shared_install_id(&config_file.with_file_name(INSTALL_ID_FILE_NAME))
            .unwrap_or_else(|e| {
                warn!("Unable to share the install id: {e:#}");
                new_install_id()
            });
        info!("install id: {}", self.install_id);

        // In one step, as other hooks may be reading the file
        let saved = serde_json::to_string_pretty(self)
            .map_err(anyhow::Error::from)
            .and_then(|config| write_text(config_file, &config));
        if let Err(e) = saved {
            warn!("Unable to save the install id: {e:#}");
        }
    }

    fn create_new() -> Self {
        let user = UserConfig::default();
        let install_id = new_install_id();
        let org = LcOrg::default();

        info!("install id: {install_id}");

        Self {
            user,
            install_id,
            org,
        }
    }

    /// Saves the configuration to disk with secure file permissions.
    ///
    /// On Unix systems, the config file is created with mode 0600 (owner read/write only)
    /// to protect sensitive data like install IDs and org credentials.
    ///
    /// Parameters: None (uses self)
    ///
    /// Returns: `Ok(())` on success, Err on serialization or I/O failure
    pub fn save(&self) -> Result<()> {
        let config_dir = project_config_dir()?;
        let config_file = config_dir.join(CONFIG_FILE_NAME);
        self.save_to_path(&config_file)
    }

    /// Saves the configuration to a specific path with secure file permissions.
    ///
    /// On Unix systems, the config file is created with mode 0600 (owner read/write only)
    /// to protect sensitive data like install IDs and org credentials.
    ///
    /// Parameters:
    ///   - `path`: Path to save the config file to
    ///
    /// Returns: `Ok(())` on success, Err on serialization or I/O failure
    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        let config_string =
            serde_json::to_string_pretty(self).context("Unable to serialize configuration data")?;

        let file_exists = path.exists();
        debug!(
            "Saving config to {} (exists={})",
            path.display(),
            file_exists
        );

        // Create file with secure permissions (0600 = owner read/write only on Unix)
        #[cfg(unix)]
        let mut fd = {
            use std::os::unix::fs::PermissionsExt;

            debug!("Creating config file with mode 0600");
            let fd = fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .create(true)
                .mode(0o600) // Set permissions atomically at file creation
                .open(path)
                .with_context(|| format!("Unable to write {}", path.display()))?;

            // Check and fix permissions if file already existed
            if file_exists && let Ok(metadata) = fs::metadata(path) {
                let current_mode = metadata.permissions().mode() & 0o777;
                if current_mode != 0o600 {
                    debug!(
                        "Fixing config file permissions (current={current_mode:o}, target=0600)"
                    );
                }
            }

            // Ensure permissions are correct even if file already existed
            let perms = fs::Permissions::from_mode(0o600);
            fs::set_permissions(path, perms).with_context(|| {
                format!(
                    "Unable to set permissions on config file: {}",
                    path.display()
                )
            })?;

            fd
        };

        #[cfg(not(unix))]
        let mut fd = fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .create(true)
            .open(path)
            .with_context(|| format!("Unable to write {}", path.display()))?;

        fd.write_all(config_string.as_bytes())
            .with_context(|| format!("Failed to write configuration to {}", path.display()))?;

        debug!("Config saved successfully to {}", path.display());
        Ok(())
    }

    /// Loads the configuration from disk, fixing permissions on existing files.
    ///
    /// On Unix, verifies and fixes config file permissions to 0600 (owner read/write only)
    /// for existing installations that may have been created with insecure permissions.
    ///
    /// Parameters: None
    ///
    /// Returns: Loaded config or new default config if file doesn't exist
    pub fn load() -> Result<Self> {
        let config_file = config_file()?;

        // Creates the directory, or makes it private. It can be used as it is when
        // it is read-only, or belongs to an administrator.
        if let Err(e) = project_config_dir() {
            warn!("{e:#}");
        }

        debug!("Loading config from {}", config_file.display());

        // Try to load existing config, create new one if file doesn't exist
        // This avoids TOCTOU race between exists() check and read
        match Config::load_existing(&config_file) {
            Ok(mut config) => {
                debug!("Config loaded successfully from {}", config_file.display());
                // Fix permissions on existing config files (lazy upgrade for old installations)
                // The settings were read, so not owning the file is no reason to ignore them
                if let Err(e) = fix_config_file_permissions(&config_file) {
                    warn!("{e:#}");
                }
                if config.install_id.is_empty() {
                    config.add_install_id(&config_file);
                }
                Ok(config)
            }
            Err(e) => {
                // Check if the error is due to file not existing
                if config_file.exists() {
                    // File exists but we couldn't load it - propagate the error
                    debug!("Config file exists but failed to load: {e}");
                    Err(e)
                } else {
                    // File doesn't exist - create new config
                    debug!("Config file not found, creating new config");
                    Ok(Config::create_new())
                }
            }
        }
    }
}

/// Fixes config file permissions to secure mode (0600 on Unix).
///
/// This ensures existing installations get upgraded to secure permissions
/// without requiring a config save operation.
///
/// Parameters:
///   - `path`: Path to the config file
///
/// Returns: `Ok(())` on success, Err on permission change failure
#[cfg(unix)]
pub(crate) fn fix_config_file_permissions(path: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    // Check current permissions before fixing
    if let Ok(metadata) = fs::metadata(path) {
        let current_mode = metadata.permissions().mode() & 0o777;
        if current_mode == 0o600 {
            debug!(
                "Config file permissions already secure: {} (mode=0600)",
                path.display()
            );
            return Ok(());
        }
        debug!(
            "Fixing config file permissions: {} (current={current_mode:o}, target=0600)",
            path.display()
        );
    }

    let perms = fs::Permissions::from_mode(0o600);
    fs::set_permissions(path, perms).with_context(|| {
        format!(
            "Unable to set secure permissions on config file: {}",
            path.display()
        )
    })?;

    debug!("Config file permissions fixed to 0600: {}", path.display());
    Ok(())
}

/// No-op on non-Unix systems.
#[cfg(not(unix))]
pub(crate) fn fix_config_file_permissions(_path: &std::path::Path) -> Result<()> {
    Ok(())
}

fn config_file() -> Result<PathBuf> {
    Ok(project_config_dir_path()?.join(CONFIG_FILE_NAME))
}

/// Whether a tool use that could not be checked must be blocked, for when the
/// configuration may be the reason it could not be.
///
/// A configuration that cannot be parsed still counts as failing closed when its
/// `fail_open` is visibly something other than `true`.
#[must_use]
pub fn blocks_unchecked_tools() -> bool {
    config_file()
        .and_then(|file| read_config(&file))
        .is_ok_and(|content| blocks_unchecked_tools_in(&content))
}

/// Reads a configuration file, which may have been written by hand: on Windows,
/// `PowerShell` and some editors save text as UTF-16, or as UTF-8 with a BOM.
fn read_config(config_file: &Path) -> Result<String> {
    fs::read(config_file)
        .map(|content| decode_config(&content))
        .with_context(|| format!("Unable to read {}", config_file.display()))
}

pub(crate) fn decode_config(content: &[u8]) -> String {
    let utf16 = |content: &[u8], unit: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = content.as_chunks().0.iter().copied().map(unit).collect();
        String::from_utf16_lossy(&units)
    };

    match content {
        [0xFF, 0xFE, content @ ..] => utf16(content, u16::from_le_bytes),
        [0xFE, 0xFF, content @ ..] => utf16(content, u16::from_be_bytes),
        [0xEF, 0xBB, 0xBF, content @ ..] | content => String::from_utf8_lossy(content).into_owned(),
    }
}

/// What a setting looks like in a configuration that cannot be parsed, or None
/// when it is not there. Anything other than `true` counts as false.
fn visible_setting(content: &str, name: &str) -> Option<bool> {
    let compact: String = content.split_whitespace().collect();
    let (_, value) = compact.split_once(&format!("\"{name}\":"))?;
    Some(value.starts_with("true"))
}

pub(crate) fn blocks_unchecked_tools_in(content: &str) -> bool {
    if let Ok(config) = serde_json::from_str::<Config>(content) {
        return config.user.audit_tool_use && !config.user.fail_open;
    }

    visible_setting(content, "fail_open") == Some(false)
        && visible_setting(content, "audit_tool_use") != Some(false)
}

/// Reads the debug flag from config without triggering permission fixes.
///
/// This is used during logging initialization to avoid a chicken-and-egg problem:
/// we need to know if debug mode is enabled to initialize logging, but `Config::load()`
/// generates debug messages that would be lost if logging isn't initialized yet.
///
/// Parameters: None
///
/// Returns: true if debug mode is enabled, false otherwise (including on any error)
#[must_use]
pub fn is_debug_mode_enabled() -> bool {
    // Get config directory path without creating/fixing permissions
    let Some(config_dir) = dirs::config_dir() else {
        return false;
    };
    let config_file = config_dir.join(PROJECT_NAME).join(CONFIG_FILE_NAME);

    // Try to read and parse config file directly
    let Ok(content) = read_config(&config_file) else {
        return false;
    };

    // Parse just enough to get the debug flag
    let config: Result<Config, _> = serde_json::from_str(&content);
    config.is_ok_and(|c| c.user.debug)
}

////////////////////////////////////////////////////////////////////////////////
// PUBLIC
////////////////////////////////////////////////////////////////////////////////

pub fn show_configuration() -> Result<()> {
    let config = Config::load()?;

    let title = format!(" {} {} ", PROJECT_NAME, crate::common::PROJECT_VERSION);
    let entries = vec![
        ConfigEntry::bool("Fail Open", config.user.fail_open),
        ConfigEntry::bool("Audit Tool Use", config.user.audit_tool_use),
        ConfigEntry::bool("Audit Prompts", config.user.audit_prompts),
        ConfigEntry::new("Install ID", &config.install_id),
        ConfigEntry::new("Organization", &config.org.name),
        ConfigEntry::new("Organization URL", &config.org.url),
    ];

    ConfigView::new(&title, entries).print();

    // Print "Other Settings" section with separator
    let other_settings = vec![
        ConfigEntry::bool("Debug Mode", config.user.debug),
        ConfigEntry::bool("Auto Upgrade", config.user.auto_upgrade),
    ];

    ConfigView::new("---- Other Settings", other_settings).print();

    Ok(())
}

/// Configure audit and behavior settings.
///
/// Updates the configuration with the provided values. Only fields that are
/// explicitly provided (Some) will be updated.
///
/// Parameters:
///   - args: Configuration arguments containing optional values for `fail_open`,
///     `audit_tool_use`, and `audit_prompts`
///
/// Returns: Result indicating success or failure
pub fn configure(args: &ConfigureArgs) -> Result<()> {
    let mut config = Config::load()?;

    // Update only the fields that were explicitly provided
    if let Some(fail_open) = args.fail_open {
        config.user.fail_open = fail_open;
    }
    if let Some(audit_tool_use) = args.audit_tool_use {
        config.user.audit_tool_use = audit_tool_use;
    }
    if let Some(audit_prompts) = args.audit_prompts {
        config.user.audit_prompts = audit_prompts;
    }

    config.save()?;

    // Display updated configuration
    let title = format!(" {} {} ", PROJECT_NAME, crate::common::PROJECT_VERSION);
    let entries = vec![
        ConfigEntry::bool("Fail Open", config.user.fail_open),
        ConfigEntry::bool("Audit Tool Use", config.user.audit_tool_use),
        ConfigEntry::bool("Audit Prompts", config.user.audit_prompts),
        ConfigEntry::new("Install ID", &config.install_id),
        ConfigEntry::new("Organization", &config.org.name),
        ConfigEntry::new("Organization URL", &config.org.url),
    ];

    ConfigView::new(&title, entries).print();

    Ok(())
}

/// Parses a team URL and extracts the organization ID.
/// URL format: `https://{hooks_domain}/{oid}/{adapter_name}/{secret}`
pub(crate) fn parse_team_url(url: &str) -> Result<String> {
    let parsed = url::Url::parse(url).context("Invalid URL format")?;

    // Validate HTTPS
    if parsed.scheme() != "https" {
        anyhow::bail!("Team URL must use HTTPS");
    }

    // Validate host exists and is a LimaCharlie hook domain
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("Team URL must have a valid host"))?;

    if !host.ends_with(".hook.limacharlie.io") {
        anyhow::bail!("Team URL must be a LimaCharlie hook URL (*.hook.limacharlie.io)");
    }

    // Extract path segments: /{oid}/{adapter_name}/{secret}
    let segments: Vec<&str> = parsed
        .path_segments()
        .context("URL has no path segments")?
        .collect();

    if segments.len() < 3 {
        anyhow::bail!(
            "Invalid team URL format. Expected: https://<id>.hook.limacharlie.io/<oid>/<name>/<secret>"
        );
    }

    // First segment is the oid
    let oid = segments
        .first()
        .ok_or_else(|| anyhow::anyhow!("URL has no path segments"))?;
    if oid.is_empty() {
        anyhow::bail!("Organization ID in URL cannot be empty");
    }

    Ok((*oid).to_string())
}

/// Checks if the user is authorized (has valid org configuration).
///
/// Parameters: None
///
/// Returns: true if the user has completed team initialization or joined a team.
#[must_use]
pub fn is_authorized() -> bool {
    Config::load().is_ok_and(|config| config.org.authorized())
}

/// Enable or disable debug payload logging mode.
/// When enabled, full payloads from AI coding tools are logged to a secure temp directory.
///
/// Parameters:
///   - enable: true to enable debug mode, false to disable
///
/// Returns: Result indicating success or failure
pub fn set_debug_mode(enable: bool) -> Result<()> {
    let mut config = Config::load()?;
    config.user.debug = enable;
    config.save()?;

    if enable {
        println!("Debug mode enabled. Payloads will be logged to:");
        println!("  {}", get_debug_log_path()?.display());
        println!();
        println!("Warning: Debug logs may contain sensitive information.");
        println!("Disable debug mode when done: viberails debug --disable");
    } else {
        println!("Debug mode disabled.");
    }

    Ok(())
}

/// Check if auto-upgrade is enabled in the configuration.
///
/// Auto-upgrade is enabled by default. When enabled, viberails performs a silent
/// background check for updates before exiting (after command execution completes).
///
/// Note: There is no public CLI command to enable/disable this setting.
/// To disable auto-upgrades, manually edit `~/.config/viberails/config.json`:
/// ```json
/// {
///   "user": {
///     "auto_upgrade": false
///   }
/// }
/// ```
///
/// Parameters: None
///
/// Returns: true if auto-upgrade is enabled (default), false if disabled
#[must_use]
pub fn is_auto_upgrade_enabled() -> bool {
    if let Ok(config) = Config::load() {
        return config.user.auto_upgrade;
    }

    // Default to enabled if config can't be loaded, unless it was visibly turned
    // off: a mistake elsewhere in the file must not replace a pinned version.
    config_file()
        .and_then(|file| read_config(&file))
        .map_or(true, |content| {
            visible_setting(&content, "auto_upgrade") != Some(false)
        })
}

/// Get the path to the debug log directory.
/// Creates the directory with restrictive permissions if it doesn't exist.
/// Always verifies/fixes permissions on existing directories.
/// Log files inside have unique names with timestamps for security.
///
/// Parameters: None
///
/// Returns: `PathBuf` to the debug log directory
pub fn get_debug_log_path() -> Result<std::path::PathBuf> {
    let data_dir = crate::common::project_data_dir()?;
    let debug_dir = data_dir.join("debug");

    // Create directory with secure permissions (0o700 on Unix)
    create_secure_directory(&debug_dir)?;

    // Return directory - individual log files have unique timestamped names
    Ok(debug_dir)
}

/// Creates a directory with secure permissions (0o700 on Unix).
///
/// This function creates the directory if it doesn't exist, and ensures
/// permissions are set to owner-only (0o700) even if the directory
/// already exists with different permissions.
///
/// Parameters:
///   - `dir`: Path to the directory to create/secure
///
/// Returns: `Ok(())` on success, Err on I/O failure
#[cfg(unix)]
pub(crate) fn create_secure_directory(dir: &std::path::Path) -> Result<()> {
    use std::fs::DirBuilder;
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::fs::PermissionsExt;

    // DirBuilder with mode sets permissions atomically at creation
    let mut builder = DirBuilder::new();
    builder.recursive(true).mode(0o700);

    // create() is idempotent - succeeds if dir exists with any permissions
    builder
        .create(dir)
        .with_context(|| format!("Unable to create directory: {}", dir.display()))?;

    // Always verify/fix permissions (handles pre-existing directories)
    let perms = fs::Permissions::from_mode(0o700);
    fs::set_permissions(dir, perms)
        .with_context(|| format!("Unable to set permissions on directory: {}", dir.display()))?;

    Ok(())
}

/// Creates a directory (non-Unix version without special permissions).
///
/// Parameters:
///   - `dir`: Path to the directory to create
///
/// Returns: `Ok(())` on success, Err on I/O failure
#[cfg(not(unix))]
pub(crate) fn create_secure_directory(dir: &std::path::Path) -> Result<()> {
    fs::create_dir_all(dir)
        .with_context(|| format!("Unable to create directory: {}", dir.display()))?;
    Ok(())
}

/// Internal function to clean .log files from a directory.
/// Used by `clean_debug_logs` and tests.
///
/// Parameters:
///   - dir: Directory path to clean .log files from
///
/// Returns: Tuple of (files removed count, total bytes freed)
pub(crate) fn clean_logs_in_dir(dir: &std::path::Path) -> Result<(usize, u64)> {
    if !dir.exists() {
        return Ok((0, 0));
    }

    let mut removed_count: usize = 0;
    let mut total_bytes: u64 = 0;

    let entries = fs::read_dir(dir)
        .with_context(|| format!("Unable to read directory: {}", dir.display()))?;

    for entry in entries {
        let entry = entry.with_context(|| "Unable to read directory entry")?;
        let path = entry.path();

        // Only remove .log files to be safe
        if path.is_file()
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("log"))
        {
            // Get file size before removing
            if let Ok(metadata) = fs::metadata(&path) {
                total_bytes = total_bytes.saturating_add(metadata.len());
            }

            // Remove file, ignoring "not found" errors (TOCTOU race)
            match fs::remove_file(&path) {
                Ok(()) => {
                    removed_count = removed_count.saturating_add(1);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // File was already removed, skip it
                }
                Err(e) => {
                    return Err(e)
                        .with_context(|| format!("Unable to remove log file: {}", path.display()));
                }
            }
        }
    }

    Ok((removed_count, total_bytes))
}

/// Clean up debug log files.
/// Removes all .log files from the debug directory.
/// Note: Debug logs accumulate over time (one file per hook invocation when debug mode
/// is enabled). Run this periodically to free disk space.
///
/// Parameters: None
///
/// Returns: Result with count of files removed
pub fn clean_debug_logs() -> Result<usize> {
    let debug_dir = get_debug_log_path()?;
    let (removed_count, total_bytes) = clean_logs_in_dir(&debug_dir)?;

    // Format size for display (precision loss acceptable for human-readable output)
    #[allow(clippy::cast_precision_loss)]
    let size_display = if total_bytes >= 1024 * 1024 {
        format!("{:.1} MB", total_bytes as f64 / (1024.0 * 1024.0))
    } else if total_bytes >= 1024 {
        format!("{:.1} KB", total_bytes as f64 / 1024.0)
    } else {
        format!("{total_bytes} bytes")
    };

    if removed_count > 0 {
        println!("Removed {removed_count} debug log file(s) ({size_display})");
    } else {
        println!("No debug log files to clean.");
    }

    Ok(removed_count)
}

pub fn join_team(args: &JoinTeamArgs) -> Result<()> {
    let mut config = Config::load()?;

    let url = &args.url;
    let oid = parse_team_url(url)?;

    config.org = LcOrg {
        oid,
        name: String::new(), // We don't have the team name when joining
        url: url.clone(),
    };

    config.save()?;

    let program = binary_location()?;

    if let Err(e) = install_binary(&program) {
        eprintln!(
            "Unable to install {PROJECT_NAME} @ {} ({e})",
            program.display()
        );
    }

    println!("Joined team successfully!");
    println!();
    println!("{}", format!("Team URL: {url}").green());
    println!();
    println!("Run to set up hooks for your AI coding tools:\n");
    println!("{}", format!("{} install", program.display()).cyan());
    println!();

    Ok(())
}
