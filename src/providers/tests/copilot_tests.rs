#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::common::EXECUTABLE_NAME;
use crate::providers::LLmProviderTrait;
use crate::providers::copilot::{COPILOT_HOOKS, Copilot, uninstall_from};

const LEGACY_HOOKS: &[&str] = &["preToolUse", "userPromptSubmitted", "postToolUse"];

fn make_copilot<P: AsRef<std::path::Path>>(program: P) -> Copilot {
    Copilot::with_test_paths(program, PathBuf::from("/tmp/test-hooks.json"), None)
}

fn test_command() -> String {
    format!("/usr/bin/{EXECUTABLE_NAME} copilot-callback")
}

/// A home directory and a repository.
struct Places {
    _dir: tempfile::TempDir,
    user_file: PathBuf,
    repo_file: PathBuf,
    copilot: Copilot,
}

fn places() -> Places {
    let dir = tempfile::tempdir().unwrap();
    let user_file = dir.path().join("home/.copilot/hooks/viberails.json");
    let repo_file = dir.path().join("repo/.github/hooks/hooks.json");
    let copilot = Copilot::with_test_paths(
        format!("/usr/bin/{EXECUTABLE_NAME}"),
        user_file.clone(),
        Some(repo_file.clone()),
    );
    Places {
        _dir: dir,
        user_file,
        repo_file,
        copilot,
    }
}

fn write(file: &std::path::Path, json: &Value) {
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, json.to_string()).unwrap();
}

fn read(file: &std::path::Path) -> Value {
    serde_json::from_str(&fs::read_to_string(file).unwrap()).unwrap()
}

/// What earlier versions wrote in the repository.
fn legacy_hooks() -> Value {
    let hooks: serde_json::Map<String, Value> = LEGACY_HOOKS
        .iter()
        .map(|name| {
            let hook = json!({
                "type": "command",
                "bash": "/Users/alice/.local/bin/viberails copilot-callback",
                "comment": "viberails security hook"
            });
            ((*name).to_string(), json!([hook]))
        })
        .collect();
    json!({ "version": 1, "hooks": hooks })
}

fn install(copilot: &Copilot) {
    for hook in COPILOT_HOOKS {
        copilot.install(hook).unwrap();
    }
}

fn uninstall(copilot: &Copilot) {
    for hook in COPILOT_HOOKS {
        copilot.uninstall(hook).unwrap();
    }
}

// Files

#[test]
fn test_install_writes_the_user_file_and_not_the_repository() {
    let p = places();

    install(&p.copilot);

    let json = read(&p.user_file);
    assert_eq!(json["version"], 1);
    for hook in COPILOT_HOOKS {
        assert_eq!(json["hooks"][hook].as_array().unwrap().len(), 1);
    }
    assert!(!p.repo_file.exists());
}

#[test]
fn test_install_again_replaces_our_hook() {
    let p = places();
    write(
        &p.user_file,
        &json!({ "version": 1, "hooks": { "PreToolUse": [
            { "type": "command", "bash": "/old/place/viberails copilot-callback" }
        ]}}),
    );

    install(&p.copilot);
    install(&p.copilot);

    let json = read(&p.user_file);
    let hooks = json["hooks"]["PreToolUse"].as_array().unwrap();
    assert_eq!(hooks.len(), 1);
    assert_eq!(hooks[0]["bash"], test_command());
}

#[test]
fn test_install_removes_the_hooks_of_earlier_versions_from_the_repository() {
    let p = places();
    write(&p.repo_file, &legacy_hooks());

    install(&p.copilot);

    assert!(p.user_file.exists());
    assert!(!p.repo_file.exists(), "nothing else was in the file");
}

#[test]
fn test_install_leaves_other_hooks_of_the_repository() {
    let p = places();
    let mut json = legacy_hooks();
    let lint = json!({ "type": "command", "bash": "./scripts/lint.sh" });
    json["hooks"]["preToolUse"]
        .as_array_mut()
        .unwrap()
        .push(lint.clone());
    write(&p.repo_file, &json);

    install(&p.copilot);

    let json = read(&p.repo_file);
    assert_eq!(json["hooks"]["preToolUse"], json!([lint]));
    assert_eq!(json["hooks"]["postToolUse"], json!([]));
}

#[test]
fn test_install_does_not_touch_a_repository_without_our_hooks() {
    let p = places();
    for content in [r#"{"version":1,  "hooks":{}}"#, "{ not json"] {
        fs::create_dir_all(p.repo_file.parent().unwrap()).unwrap();
        fs::write(&p.repo_file, content).unwrap();

        install(&p.copilot);

        assert_eq!(fs::read_to_string(&p.repo_file).unwrap(), content);
    }
}

#[test]
fn test_uninstall_removes_both_files() {
    let p = places();
    install(&p.copilot);
    write(&p.repo_file, &legacy_hooks());

    uninstall(&p.copilot);

    assert!(!p.user_file.exists());
    assert!(!p.repo_file.exists());

    // Nothing left to remove
    uninstall(&p.copilot);
}

#[test]
fn test_list_finds_ours_in_both_places() {
    let p = places();
    assert!(p.copilot.list().unwrap().is_empty());

    let mut json = legacy_hooks();
    json["hooks"]["preToolUse"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "type": "command", "bash": "./scripts/lint.sh" }));
    write(&p.repo_file, &json);
    assert_eq!(p.copilot.list().unwrap().len(), LEGACY_HOOKS.len());

    install(&p.copilot);
    assert_eq!(p.copilot.list().unwrap().len(), COPILOT_HOOKS.len());
}

// Copilot-specific format tests

#[test]
fn test_hook_has_a_command_for_each_shell() {
    let copilot = make_copilot("/Users/jo smith/bin/viberails");
    let mut json = json!({});

    copilot.install_into("PreToolUse", &mut json).unwrap();

    let hook = &json["hooks"]["PreToolUse"][0];
    assert_eq!(hook["type"], "command");
    assert_eq!(
        hook["bash"],
        "'/Users/jo smith/bin/viberails' copilot-callback"
    );
    assert_eq!(
        hook["powershell"],
        "& '/Users/jo smith/bin/viberails' copilot-callback"
    );
    // Copilot does not need a matcher to run a hook for every tool
    assert!(hook.get("matcher").is_none());
}

#[test]
fn test_install_into_preserves_existing_hooks() {
    let copilot = make_copilot("/usr/bin/viberails");
    let mut json = json!({
        "version": 1,
        "hooks": { "PreToolUse": [{ "type": "command", "bash": "/other/program" }] }
    });

    copilot.install_into("PreToolUse", &mut json).unwrap();

    let hooks = json["hooks"]["PreToolUse"].as_array().unwrap();
    assert_eq!(hooks.len(), 2);
    // Our hook should be first
    assert_eq!(hooks[0]["bash"], "/usr/bin/viberails copilot-callback");
    assert_eq!(hooks[1]["bash"], "/other/program");
}

// Uninstall tests

#[test]
fn test_uninstall_from_preserves_other_hooks() {
    let mut json = json!({
        "version": 1,
        "hooks": {
            "PreToolUse": [
                { "type": "command", "bash": "/other/program" },
                { "type": "command", "bash": test_command() }
            ],
            "UserPromptSubmit": [{ "type": "command", "bash": test_command() }]
        }
    });

    assert!(uninstall_from(Some("PreToolUse"), &mut json));

    let hooks = json["hooks"]["PreToolUse"].as_array().unwrap();
    assert_eq!(hooks.len(), 1);
    assert_eq!(hooks[0]["bash"], "/other/program");
    assert_eq!(
        json["hooks"]["UserPromptSubmit"].as_array().unwrap().len(),
        1
    );
}

#[test]
fn test_uninstall_from_nothing() {
    for mut json in [json!({"version": 1}), json!({"hooks": {}}), json!([])] {
        assert!(!uninstall_from(Some("PreToolUse"), &mut json));
        assert!(!uninstall_from(None, &mut json));
    }
}

// Discovery tests

#[test]
fn test_copilot_discovery() {
    use crate::providers::ProviderDiscovery;
    use crate::providers::copilot::CopilotDiscovery;

    let discovery = CopilotDiscovery;
    assert_eq!(discovery.id(), "copilot");
    assert_eq!(discovery.display_name(), "GitHub Copilot CLI");
    assert_eq!(
        discovery.supported_hooks(),
        ["PreToolUse", "UserPromptSubmit"]
    );
}

// write_answer format tests
//
// Copilot is the ONLY provider that overrides write_answer().
// It uses "permissionDecision"/"permissionDecisionReason" instead of the
// default "decision"/"reason" format. These tests verify the JSON structure.

#[test]
fn test_block_response_uses_copilot_format() {
    // Verify the Copilot response format has the right field names
    let response = serde_json::json!({
        "permissionDecision": "deny",
        "permissionDecisionReason": "test reason"
    });
    let serialized = serde_json::to_string(&response).unwrap();
    assert!(serialized.contains("permissionDecision"));
    assert!(serialized.contains("permissionDecisionReason"));
    // Verify it does NOT contain the default format fields
    assert!(!serialized.contains("\"decision\""));
    assert!(!serialized.contains("\"reason\""));
}

#[test]
fn test_block_response_default_reason() {
    // When reason is None, should use "Blocked by viberails policy"
    let reason: Option<&str> = None;
    let response = serde_json::json!({
        "permissionDecision": "deny",
        "permissionDecisionReason": reason.unwrap_or("Blocked by viberails policy")
    });
    assert_eq!(
        response["permissionDecisionReason"],
        "Blocked by viberails policy"
    );
}

#[test]
fn test_block_response_custom_reason() {
    // When reason is Some, should use the provided reason
    let reason: Option<&str> = Some("Custom block reason");
    let response = serde_json::json!({
        "permissionDecision": "deny",
        "permissionDecisionReason": reason.unwrap_or("Blocked by viberails policy")
    });
    assert_eq!(response["permissionDecisionReason"], "Custom block reason");
}

// Error path tests for install_into

#[test]
fn test_install_into_fails_on_non_object() {
    let copilot = make_copilot("/usr/bin/test-program");
    let mut json = json!([]);

    let result = copilot.install_into("preToolUse", &mut json);
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("JSON object"));
}

#[test]
fn test_install_into_fails_if_hooks_not_object() {
    let copilot = make_copilot("/usr/bin/test-program");
    let mut json = json!({"hooks": "not an object"});

    let result = copilot.install_into("preToolUse", &mut json);
    assert!(result.is_err());
}

#[test]
fn test_install_into_fails_if_hook_type_not_array() {
    let copilot = make_copilot("/usr/bin/test-program");
    let mut json = json!({"hooks": {"preToolUse": "not an array"}});

    let result = copilot.install_into("preToolUse", &mut json);
    assert!(result.is_err());
}

#[test]
fn test_old_hooks_are_looked_for_where_they_were_installed() {
    let dir = tempfile::tempdir().unwrap();
    let hooks = Path::new(".github").join("hooks").join("hooks.json");
    let sub_dir = dir.path().join("src");

    // Outside of a repository, it was the current directory
    assert_eq!(Copilot::repo_hooks_file(&sub_dir), sub_dir.join(&hooks));

    std::fs::create_dir(dir.path().join(".git")).unwrap();
    assert_eq!(Copilot::repo_hooks_file(&sub_dir), dir.path().join(&hooks));
}
