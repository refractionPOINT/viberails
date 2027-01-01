use std::io::Write;

use tempfile::NamedTempFile;

use crate::common::PROJECT_NAME;
use crate::config::loader::LcOrg;

use super::super::loader::{
    Config, UserConfig, blocks_unchecked_tools_in, decode_config, parse_team_url,
};

#[test]
fn test_user_config_default() {
    let config = UserConfig::default();

    assert!(config.fail_open);
    assert!(config.audit_tool_use);
    assert!(config.audit_prompts);
    // Debug mode should be disabled by default (opt-in for security)
    assert!(!config.debug);
}

#[test]
fn test_user_config_builder() {
    let config = UserConfig::builder().fail_open(false).build();

    assert!(!config.fail_open);
}

#[test]
fn test_user_config_serialization() {
    let config = UserConfig::default();
    let json = serde_json::to_string(&config).unwrap();
    let deserialized: UserConfig = serde_json::from_str(&json).unwrap();

    assert_eq!(config.fail_open, deserialized.fail_open);
    assert_eq!(config.audit_tool_use, deserialized.audit_tool_use);
    assert_eq!(config.audit_prompts, deserialized.audit_prompts);
}

#[test]
fn test_user_config_audit_fields_serialization() {
    let config = UserConfig {
        fail_open: true,
        audit_tool_use: false,
        audit_prompts: false,
        debug: false,
        auto_upgrade: true,
    };
    let json = serde_json::to_string(&config).unwrap();

    assert!(json.contains("\"audit_tool_use\":false"));
    assert!(json.contains("\"audit_prompts\":false"));
    assert!(json.contains("\"debug\":false"));
    assert!(json.contains("\"auto_upgrade\":true"));

    let deserialized: UserConfig = serde_json::from_str(&json).unwrap();
    assert!(!deserialized.audit_tool_use);
    assert!(!deserialized.audit_prompts);
}

#[test]
fn test_config_load_existing_valid() {
    let json = r#"{
        "user": {
            "fail_open": false,
            "audit_tool_use": true,
            "audit_prompts": false
        },
        "install_id": "test-install-id-123",
        "org": {
            "oid": "",
            "jwt": "",
            "name": "",
            "url": ""
        }
    }"#;

    let mut temp_file = NamedTempFile::new().unwrap();
    temp_file.write_all(json.as_bytes()).unwrap();

    let config = Config::load_existing(temp_file.path()).unwrap();

    assert!(!config.user.fail_open);
    assert!(config.user.audit_tool_use);
    assert!(!config.user.audit_prompts);
    assert_eq!(config.install_id, "test-install-id-123");
}

#[test]
fn test_config_load_existing_backwards_compatible() {
    // Old config format without audit_tool_use and audit_prompts fields
    // Should default to true for both
    let json = r#"{
        "user": {
            "fail_open": false
        },
        "install_id": "test-install-id-123",
        "org": {
            "oid": "",
            "name": "",
            "url": ""
        }
    }"#;

    let mut temp_file = NamedTempFile::new().unwrap();
    temp_file.write_all(json.as_bytes()).unwrap();

    let config = Config::load_existing(temp_file.path()).unwrap();

    assert!(!config.user.fail_open);
    // New fields should default to true for backwards compatibility
    assert!(config.user.audit_tool_use);
    assert!(config.user.audit_prompts);
}

#[test]
fn test_config_load_existing_invalid_json() {
    let mut temp_file = NamedTempFile::new().unwrap();
    temp_file.write_all(b"not valid json").unwrap();

    let result = Config::load_existing(temp_file.path());

    assert!(result.is_err());
}

#[test]
fn test_config_load_existing_missing_fields() {
    // The README tells users to write a config with a single setting
    let json = r#"{"user": {"auto_upgrade": false}}"#;

    let mut temp_file = NamedTempFile::new().unwrap();
    temp_file.write_all(json.as_bytes()).unwrap();

    let config = Config::load_existing(temp_file.path()).unwrap();

    assert!(!config.user.auto_upgrade);
    assert!(config.user.fail_open);
    assert!(config.user.audit_tool_use);
    assert!(config.user.audit_prompts);
    assert!(!config.org.authorized());
}

#[test]
fn test_missing_install_id_is_added_once() {
    // Not a NamedTempFile: Windows does not replace a file that is open
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.json");
    std::fs::write(&file, r#"{"user": {"fail_open": false}}"#).unwrap();

    let mut config = Config::load_existing(&file).unwrap();
    assert!(config.install_id.is_empty());
    config.add_install_id(&file);

    let saved = Config::load_existing(&file).unwrap();
    assert!(!saved.install_id.is_empty());
    assert_eq!(saved.install_id, config.install_id);
    assert!(!saved.user.fail_open);
}

#[test]
fn test_hooks_that_run_at_once_get_the_same_install_id() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("config.json");
    std::fs::write(&file, "{}").unwrap();

    // All of them read the file before one of them saves it
    let configs: Vec<_> = (0..8)
        .map(|_| Config::load_existing(&file).unwrap())
        .collect();
    let ids: std::collections::HashSet<_> = std::thread::scope(|scope| {
        let hooks: Vec<_> = configs
            .into_iter()
            .map(|mut config| {
                let file = &file;
                scope.spawn(move || {
                    config.add_install_id(file);
                    config.install_id
                })
            })
            .collect();
        hooks.into_iter().map(|hook| hook.join().unwrap()).collect()
    });

    assert_eq!(ids.len(), 1, "{ids:?}");
    let saved = Config::load_existing(&file).unwrap();
    assert!(ids.contains(&saved.install_id));
}

#[test]
fn test_decode_config() {
    let text = "{\"org\": \"Zoé\"}";
    let utf16 = |bom: [u8; 2], bytes: fn(u16) -> [u8; 2]| {
        let mut content = bom.to_vec();
        content.extend(text.encode_utf16().flat_map(bytes));
        content
    };

    assert_eq!(decode_config(text.as_bytes()), text);
    assert_eq!(decode_config(format!("\u{feff}{text}").as_bytes()), text);
    assert_eq!(decode_config(&utf16([0xFF, 0xFE], u16::to_le_bytes)), text);
    assert_eq!(decode_config(&utf16([0xFE, 0xFF], u16::to_be_bytes)), text);
    assert_eq!(decode_config(b""), "");
}

#[test]
fn test_blocks_unchecked_tools() {
    for (content, expected) in [
        (r#"{"user":{"fail_open":false}}"#, true),
        (r#"{"user":{"fail_open":true}}"#, false),
        (r#"{"user":{}}"#, false),
        ("{}", false),
        // Tool uses are not checked at all, so there is nothing to block
        (
            r#"{"user":{"fail_open":false,"audit_tool_use":false}}"#,
            false,
        ),
        // Not valid configurations
        ("{\"user\": {\n  \"fail_open\" : false,\n}", true),
        (r#"{"user":{"fail_open":"false"}}"#, true),
        ("{\"user\": {\n  \"fail_open\": true,\n}", false),
        (
            r#"{"user":{"fail_open":false,"audit_tool_use":false,}}"#,
            false,
        ),
        ("", false),
    ] {
        assert_eq!(blocks_unchecked_tools_in(content), expected, "{content}");
    }
}

#[test]
fn test_config_load_existing_nonexistent_file() {
    let result = Config::load_existing(std::path::Path::new("/nonexistent/path/config.json"));
    assert!(result.is_err());
}

#[test]
fn test_config_serialization_roundtrip() {
    let config = Config {
        user: UserConfig::builder().fail_open(true).build(),
        install_id: "roundtrip-test-id".to_string(),
        org: LcOrg::default(),
    };

    let json = serde_json::to_string_pretty(&config).unwrap();
    let deserialized: Config = serde_json::from_str(&json).unwrap();

    assert_eq!(config.user.fail_open, deserialized.user.fail_open);
    assert_eq!(config.install_id, deserialized.install_id);
}

// Tests for debug field

#[test]
fn test_debug_defaults_to_false() {
    // debug should be opt-in (false by default) for security
    let config = UserConfig::default();
    assert!(!config.debug, "debug must be false by default for security");
}

#[test]
fn test_debug_backwards_compatible() {
    // Old config without debug should default to false
    let json = r#"{
        "user": {
            "fail_open": true,
            "audit_tool_use": true,
            "audit_prompts": true
        },
        "install_id": "test-id",
        "org": {
            "oid": "",
            "name": "",
            "url": ""
        }
    }"#;

    let mut temp_file = NamedTempFile::new().unwrap();
    temp_file.write_all(json.as_bytes()).unwrap();

    let config = Config::load_existing(temp_file.path()).unwrap();

    // debug should default to false when not present in old configs
    assert!(!config.user.debug);
}

#[test]
fn test_debug_can_be_enabled() {
    let config = UserConfig {
        fail_open: true,
        audit_tool_use: true,
        audit_prompts: true,
        debug: true,
        auto_upgrade: true,
    };

    let json = serde_json::to_string(&config).unwrap();
    assert!(json.contains("\"debug\":true"));

    let deserialized: UserConfig = serde_json::from_str(&json).unwrap();
    assert!(deserialized.debug);
}

#[test]
fn test_debug_serialization_roundtrip() {
    // Test that debug=true survives serialization roundtrip
    let json = r#"{
        "user": {
            "fail_open": true,
            "audit_tool_use": true,
            "audit_prompts": true,
            "debug": true
        },
        "install_id": "test-id",
        "org": {
            "oid": "test-oid",
            "name": "test-org",
            "url": "https://example.com/oid/adapter/secret"
        }
    }"#;

    let mut temp_file = NamedTempFile::new().unwrap();
    temp_file.write_all(json.as_bytes()).unwrap();

    let config = Config::load_existing(temp_file.path()).unwrap();
    assert!(config.user.debug);
}

// Tests for get_debug_log_path

#[test]
fn test_get_debug_log_path_returns_debug_directory() {
    use super::super::loader::get_debug_log_path;

    let path = get_debug_log_path().unwrap();

    // Should end with 'debug' directory
    assert!(
        path.ends_with("debug"),
        "Debug log path should be the 'debug' directory, got: {}",
        path.display()
    );
}

#[test]
fn test_get_debug_log_path_creates_directory() {
    use super::super::loader::get_debug_log_path;

    let path = get_debug_log_path().unwrap();

    // Directory should exist after calling get_debug_log_path
    assert!(
        path.exists(),
        "Debug directory should be created: {}",
        path.display()
    );
    assert!(
        path.is_dir(),
        "Debug path should be a directory: {}",
        path.display()
    );
}

// Tests for create_secure_directory (isolated with temp directories)

#[cfg(unix)]
#[test]
fn test_create_secure_directory_sets_permissions() {
    use std::os::unix::fs::PermissionsExt;

    use super::super::loader::create_secure_directory;

    let temp_dir = tempfile::tempdir().unwrap();
    let test_dir = temp_dir.path().join("secure_test");

    // Create directory with secure permissions
    create_secure_directory(&test_dir).unwrap();

    let perms = std::fs::metadata(&test_dir).unwrap().permissions();
    let mode = perms.mode() & 0o777;

    assert_eq!(
        mode, 0o700,
        "Directory should have 0o700 permissions, got: {:o}",
        mode
    );
}

#[cfg(unix)]
#[test]
fn test_create_secure_directory_fixes_insecure_permissions() {
    use std::os::unix::fs::PermissionsExt;

    use super::super::loader::create_secure_directory;

    let temp_dir = tempfile::tempdir().unwrap();
    let test_dir = temp_dir.path().join("insecure_test");

    // Create directory with insecure permissions first
    std::fs::create_dir_all(&test_dir).unwrap();
    std::fs::set_permissions(&test_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Verify permissions changed - some CI environments (macOS sandbox) may prevent
    // setting more permissive modes, so skip the rest of the test if we can't
    let mode_before = std::fs::metadata(&test_dir).unwrap().permissions().mode() & 0o777;

    if mode_before != 0o755 {
        // Platform restrictions prevent setting insecure permissions (e.g., macOS sandbox)
        // Skip the rest of this test - the secure permissions test covers the main case
        eprintln!(
            "Skipping test: platform prevented setting insecure permissions (got {:o}, expected 0o755)",
            mode_before
        );
        return;
    }

    // Call create_secure_directory - should fix permissions
    create_secure_directory(&test_dir).unwrap();

    // Verify permissions are now secure
    let mode_after = std::fs::metadata(&test_dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode_after, 0o700,
        "Directory permissions should be fixed to 0o700, got: {:o}",
        mode_after
    );
}

#[test]
fn test_create_secure_directory_creates_nested_directories() {
    use super::super::loader::create_secure_directory;

    let temp_dir = tempfile::tempdir().unwrap();
    let nested_dir = temp_dir.path().join("a").join("b").join("c");

    // Create nested directory structure
    create_secure_directory(&nested_dir).unwrap();

    assert!(nested_dir.exists(), "Nested directory should be created");
    assert!(nested_dir.is_dir(), "Path should be a directory");
}

// Tests for clean_logs_in_dir (uses temp directories for isolation)

#[test]
fn test_clean_logs_in_dir_removes_log_files() {
    use super::super::loader::clean_logs_in_dir;

    // Use temp directory for test isolation
    let temp_dir = tempfile::tempdir().unwrap();
    let dir = temp_dir.path();

    // Create test .log files
    std::fs::write(dir.join("test1.log"), "content 1").unwrap();
    std::fs::write(dir.join("test2.log"), "content 2").unwrap();

    let (removed, bytes) = clean_logs_in_dir(dir).unwrap();

    assert_eq!(removed, 2, "Should remove 2 .log files");
    assert!(bytes > 0, "Should report bytes freed");
    assert!(!dir.join("test1.log").exists());
    assert!(!dir.join("test2.log").exists());
    // temp_dir automatically cleaned up on drop
}

#[test]
fn test_clean_logs_in_dir_only_removes_log_extension() {
    use super::super::loader::clean_logs_in_dir;

    let temp_dir = tempfile::tempdir().unwrap();
    let dir = temp_dir.path();

    // Create files with different extensions
    std::fs::write(dir.join("keep.txt"), "should not be deleted").unwrap();
    std::fs::write(dir.join("keep.json"), "should not be deleted").unwrap();
    std::fs::write(dir.join("delete1.log"), "should be deleted").unwrap();
    std::fs::write(dir.join("delete2.log"), "should be deleted").unwrap();

    let (removed, _) = clean_logs_in_dir(dir).unwrap();

    assert_eq!(removed, 2, "Should only remove .log files");
    assert!(dir.join("keep.txt").exists(), ".txt should remain");
    assert!(dir.join("keep.json").exists(), ".json should remain");
    assert!(!dir.join("delete1.log").exists(), ".log should be removed");
    assert!(!dir.join("delete2.log").exists(), ".log should be removed");
}

#[test]
fn test_clean_logs_in_dir_empty_directory() {
    use super::super::loader::clean_logs_in_dir;

    let temp_dir = tempfile::tempdir().unwrap();

    let (removed, bytes) = clean_logs_in_dir(temp_dir.path()).unwrap();

    assert_eq!(removed, 0);
    assert_eq!(bytes, 0);
}

#[test]
fn test_clean_logs_in_dir_nonexistent_directory() {
    use super::super::loader::clean_logs_in_dir;

    let result = clean_logs_in_dir(std::path::Path::new(
        "/nonexistent/path/that/does/not/exist",
    ));

    // Should succeed with 0 files (not error)
    assert!(result.is_ok());
    let (removed, bytes) = result.unwrap();
    assert_eq!(removed, 0);
    assert_eq!(bytes, 0);
}

#[test]
fn test_clean_logs_in_dir_reports_correct_bytes() {
    use super::super::loader::clean_logs_in_dir;

    let temp_dir = tempfile::tempdir().unwrap();
    let dir = temp_dir.path();

    // Create files with known sizes
    let content = "x".repeat(100);
    std::fs::write(dir.join("file1.log"), &content).unwrap();
    std::fs::write(dir.join("file2.log"), &content).unwrap();

    let (removed, bytes) = clean_logs_in_dir(dir).unwrap();

    assert_eq!(removed, 2);
    assert_eq!(bytes, 200, "Should report correct total bytes");
}

// Tests for auto_upgrade field

#[test]
fn test_auto_upgrade_defaults_to_true() {
    let config = UserConfig::default();
    assert!(config.auto_upgrade, "auto_upgrade must be true by default");
}

#[test]
fn test_auto_upgrade_backwards_compatible() {
    // Old config without auto_upgrade should default to true
    let json = r#"{
        "user": {
            "fail_open": true,
            "audit_tool_use": true,
            "audit_prompts": true,
            "debug": false
        },
        "install_id": "test-id",
        "org": {
            "oid": "",
            "name": "",
            "url": ""
        }
    }"#;

    let mut temp_file = NamedTempFile::new().unwrap();
    temp_file.write_all(json.as_bytes()).unwrap();

    let config = Config::load_existing(temp_file.path()).unwrap();

    // auto_upgrade should default to true when not present in old configs
    assert!(config.user.auto_upgrade);
}

#[test]
fn test_auto_upgrade_can_be_disabled() {
    let json = r#"{
        "user": {
            "fail_open": true,
            "audit_tool_use": true,
            "audit_prompts": true,
            "debug": false,
            "auto_upgrade": false
        },
        "install_id": "test-id",
        "org": {
            "oid": "",
            "name": "",
            "url": ""
        }
    }"#;

    let mut temp_file = NamedTempFile::new().unwrap();
    temp_file.write_all(json.as_bytes()).unwrap();

    let config = Config::load_existing(temp_file.path()).unwrap();
    assert!(!config.user.auto_upgrade);
}

#[test]
fn test_very_old_config_backwards_compatible() {
    // Very old config format without debug or auto_upgrade fields
    // Both should use their defaults (debug=false, auto_upgrade=true)
    let json = r#"{
        "user": {
            "fail_open": true
        },
        "install_id": "legacy-install-id",
        "org": {
            "oid": "test-oid",
            "name": "Test Org",
            "url": "https://test.hook.limacharlie.io/oid/adapter/secret"
        }
    }"#;

    let mut temp_file = NamedTempFile::new().unwrap();
    temp_file.write_all(json.as_bytes()).unwrap();

    let config = Config::load_existing(temp_file.path()).unwrap();

    // Verify defaults applied correctly
    assert!(config.user.fail_open);
    assert!(
        config.user.audit_tool_use,
        "audit_tool_use should default to true"
    );
    assert!(
        config.user.audit_prompts,
        "audit_prompts should default to true"
    );
    assert!(!config.user.debug, "debug should default to false");
    assert!(
        config.user.auto_upgrade,
        "auto_upgrade should default to true"
    );

    // Verify other fields loaded correctly
    assert_eq!(config.install_id, "legacy-install-id");
    assert_eq!(config.org.oid, "test-oid");
    assert_eq!(config.org.name, "Test Org");
}

// Tests for parse_team_url

#[test]
fn test_parse_team_url_valid() {
    let url = format!("https://abc123.hook.limacharlie.io/org-id/{PROJECT_NAME}/secret-token");
    let oid = parse_team_url(&url).unwrap();
    assert_eq!(oid, "org-id");
}

#[test]
fn test_parse_team_url_valid_with_trailing_slash() {
    let url = "https://9157798c50af.hook.limacharlie.io/org-id-456/adapter/secret/";
    let oid = parse_team_url(url).unwrap();
    assert_eq!(oid, "org-id-456");
}

#[test]
fn test_parse_team_url_rejects_http() {
    let url = format!("http://abc123.hook.limacharlie.io/org-id/{PROJECT_NAME}/secret");
    let result = parse_team_url(&url);
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("HTTPS"));
}

#[test]
fn test_parse_team_url_rejects_missing_segments() {
    let url = format!("https://abc123.hook.limacharlie.io/org-id/{PROJECT_NAME}");
    let result = parse_team_url(&url);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Invalid team URL format")
    );
}

#[test]
fn test_parse_team_url_rejects_empty_oid() {
    let url = format!("https://abc123.hook.limacharlie.io//{PROJECT_NAME}/secret");
    let result = parse_team_url(&url);
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("empty"));
}

#[test]
fn test_parse_team_url_rejects_no_path() {
    let url = "https://abc123.hook.limacharlie.io";
    let result = parse_team_url(url);
    assert!(result.is_err());
}

#[test]
fn test_parse_team_url_rejects_invalid_url() {
    let url = "not-a-valid-url";
    let result = parse_team_url(url);
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("Invalid URL"));
}

#[test]
fn test_parse_team_url_rejects_no_host() {
    let url = format!("https:///org-id/{PROJECT_NAME}/secret");
    let result = parse_team_url(&url);
    assert!(result.is_err());
}

#[test]
fn test_parse_team_url_rejects_invalid_domain() {
    let url = format!("https://evil.example.com/org-id/{PROJECT_NAME}/secret");
    let result = parse_team_url(&url);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("LimaCharlie hook URL")
    );
}

#[test]
fn test_parse_team_url_rejects_similar_domain() {
    // Ensure we don't accept domains that just contain the string
    let url = format!("https://hook.limacharlie.io.evil.com/org-id/{PROJECT_NAME}/secret");
    let result = parse_team_url(&url);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("LimaCharlie hook URL")
    );
}

#[test]
fn test_parse_team_url_rejects_bare_domain() {
    // hook.limacharlie.io without a subdomain is not valid
    let url = format!("https://hook.limacharlie.io/org-id/{PROJECT_NAME}/secret");
    let result = parse_team_url(&url);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("LimaCharlie hook URL")
    );
}

// Tests for Config::save_to_path() secure permissions

#[cfg(unix)]
#[test]
fn test_config_save_to_path_creates_file_with_secure_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().unwrap();
    let config_file = temp_dir.path().join("config.json");

    let config = Config {
        user: UserConfig::default(),
        install_id: "test-install-id".to_string(),
        org: LcOrg {
            oid: "test-oid".to_string(),
            name: "test-name".to_string(),
            url: "https://test.hook.limacharlie.io/org/viberails/secret".to_string(),
        },
    };

    // Call actual save_to_path method
    config.save_to_path(&config_file).unwrap();

    // Verify file exists and has correct permissions
    let metadata = std::fs::metadata(&config_file).unwrap();
    let mode = metadata.permissions().mode() & 0o777;

    assert_eq!(
        mode, 0o600,
        "Config file should have 0o600 permissions, got: {:o}",
        mode
    );

    // Verify content can be loaded back
    let loaded = Config::load_existing(&config_file).unwrap();
    assert_eq!(loaded.install_id, "test-install-id");
}

#[cfg(unix)]
#[test]
fn test_config_save_to_path_fixes_insecure_file_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = tempfile::tempdir().unwrap();
    let config_file = temp_dir.path().join("config.json");

    // Create file with insecure permissions first
    std::fs::write(&config_file, "{}").unwrap();
    std::fs::set_permissions(&config_file, std::fs::Permissions::from_mode(0o644)).unwrap();

    // Verify we were able to set insecure permissions
    let mode_before = std::fs::metadata(&config_file)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;

    if mode_before != 0o644 {
        // Platform restrictions prevent setting insecure permissions
        eprintln!(
            "Skipping test: platform prevented setting insecure permissions (got {:o}, expected 0o644)",
            mode_before
        );
        return;
    }

    let config = Config {
        user: UserConfig::default(),
        install_id: "test-install-id".to_string(),
        org: LcOrg {
            oid: "test-oid".to_string(),
            name: "test-name".to_string(),
            url: "https://test.hook.limacharlie.io/org/viberails/secret".to_string(),
        },
    };

    // Call actual save_to_path method - should fix permissions
    config.save_to_path(&config_file).unwrap();

    // Verify permissions are now secure
    let mode_after = std::fs::metadata(&config_file)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        mode_after, 0o600,
        "Config file permissions should be fixed to 0o600, got: {:o}",
        mode_after
    );

    // Verify content is correct
    let loaded = Config::load_existing(&config_file).unwrap();
    assert_eq!(loaded.install_id, "test-install-id");
}

#[cfg(unix)]
#[test]
fn test_fix_config_file_permissions_on_load() {
    use std::os::unix::fs::PermissionsExt;

    use super::super::loader::fix_config_file_permissions;

    let temp_dir = tempfile::tempdir().unwrap();
    let config_file = temp_dir.path().join("config.json");

    // Create a valid config using save_to_path first (creates with secure perms)
    let config = Config {
        user: UserConfig::default(),
        install_id: "test-install-id".to_string(),
        org: LcOrg {
            oid: "test-oid".to_string(),
            name: "test-name".to_string(),
            url: "https://test.hook.limacharlie.io/org/viberails/secret".to_string(),
        },
    };
    config.save_to_path(&config_file).unwrap();

    // Set insecure permissions (simulating old installation)
    std::fs::set_permissions(&config_file, std::fs::Permissions::from_mode(0o644)).unwrap();

    // Verify we were able to set insecure permissions
    let mode_before = std::fs::metadata(&config_file)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;

    if mode_before != 0o644 {
        eprintln!(
            "Skipping test: platform prevented setting insecure permissions (got {:o}, expected 0o644)",
            mode_before
        );
        return;
    }

    // Call fix_config_file_permissions (what happens on Config::load)
    fix_config_file_permissions(&config_file).unwrap();

    // Verify permissions are now secure
    let mode_after = std::fs::metadata(&config_file)
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        mode_after, 0o600,
        "Config file permissions should be fixed to 0o600 on load, got: {:o}",
        mode_after
    );

    // Verify file is still readable
    let loaded = Config::load_existing(&config_file).unwrap();
    assert_eq!(loaded.install_id, "test-install-id");
}
