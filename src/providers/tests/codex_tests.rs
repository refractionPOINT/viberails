#![allow(clippy::unwrap_used)]

use std::fs;
use std::path::Path;

use serde_json::{Value, json};

use crate::common::EXECUTABLE_NAME;
use crate::providers::LLmProviderTrait;
use crate::providers::codex::{CODEX_HOOKS, Codex, uninstall_from, without_our_notify};

fn make_codex(dir: &Path) -> Codex {
    Codex::with_codex_dir(format!("/usr/bin/{EXECUTABLE_NAME}"), dir)
}

fn test_command() -> String {
    format!("/usr/bin/{EXECUTABLE_NAME} codex-callback")
}

fn install(codex: &Codex) {
    for hook in CODEX_HOOKS {
        codex.install(hook).unwrap();
    }
}

fn uninstall(codex: &Codex) {
    for hook in CODEX_HOOKS {
        codex.uninstall(hook).unwrap();
    }
}

fn read(file: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(file).unwrap()).unwrap()
}

// hooks.json

#[test]
fn test_install_registers_every_event() {
    let dir = tempfile::tempdir().unwrap();
    let codex = make_codex(dir.path());

    install(&codex);

    let json = read(&dir.path().join("hooks.json"));
    for hook in CODEX_HOOKS {
        assert_eq!(
            json["hooks"][hook],
            json!([{ "hooks": [
                { "type": "command", "command": test_command(), "timeout": 30 }
            ]}])
        );
    }
    assert!(!dir.path().join("config.toml").exists());
    assert_eq!(codex.list().unwrap().len(), CODEX_HOOKS.len());
}

#[test]
fn test_install_leaves_the_position_of_other_hooks() {
    // Codex remembers the approval of a hook by its position
    let dir = tempfile::tempdir().unwrap();
    let codex = make_codex(dir.path());
    let theirs = json!({ "matcher": "Bash", "hooks": [{ "type": "command", "command": "lint" }] });
    let mut json = json!({ "hooks": { "PreToolUse": [theirs] } });

    assert!(codex.install_into("PreToolUse", &mut json).unwrap());

    let groups = json["hooks"]["PreToolUse"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0], theirs);

    // Installing again changes nothing, and so does not need a new approval
    let before = json.clone();
    assert!(!codex.install_into("PreToolUse", &mut json).unwrap());
    assert_eq!(json, before);
}

#[test]
fn test_install_updates_the_path_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let codex = make_codex(dir.path());
    let mut json = json!({ "hooks": { "PreToolUse": [
        { "hooks": [{ "type": "command", "command": "/old/viberails codex-callback" }] },
        { "hooks": [{ "type": "command", "command": "lint" }] },
    ]}});

    assert!(codex.install_into("PreToolUse", &mut json).unwrap());

    let groups = json["hooks"]["PreToolUse"].as_array().unwrap();
    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0]["hooks"][0]["command"], test_command());
}

#[test]
fn test_install_into_rejects_unexpected_structures() {
    let dir = tempfile::tempdir().unwrap();
    let codex = make_codex(dir.path());
    for mut json in [
        json!([]),
        json!({ "hooks": "no" }),
        json!({ "hooks": { "PreToolUse": "no" } }),
    ] {
        assert!(codex.install_into("PreToolUse", &mut json).is_err());
    }
}

#[test]
fn test_uninstall_removes_only_ours() {
    let dir = tempfile::tempdir().unwrap();
    let codex = make_codex(dir.path());
    install(&codex);
    uninstall(&codex);
    assert!(
        !dir.path().join("hooks.json").exists(),
        "nothing else was in it"
    );
    uninstall(&codex);

    let mut json = json!({ "hooks": { "Stop": [
        { "hooks": [
            { "type": "command", "command": "notify-me" },
            { "type": "command", "command": test_command() }
        ]},
        { "hooks": [{ "type": "command", "command": test_command() }] }
    ]}});
    assert!(uninstall_from("Stop", &mut json));
    assert_eq!(
        json,
        json!({ "hooks": { "Stop": [
            { "hooks": [{ "type": "command", "command": "notify-me" }] }
        ]}})
    );
    assert!(!uninstall_from("Stop", &mut json));
    assert!(!uninstall_from("PreToolUse", &mut json));
}

// The notify program of earlier versions, in config.toml

#[test]
fn test_our_notify_is_removed_and_the_rest_is_untouched() {
    let notify = format!(r#"notify = ["/usr/bin/{EXECUTABLE_NAME}", "codex-callback"]"#);
    let config = format!(
        "# My settings\nmodel = \"gpt-5\"  # the good one\n\n{notify}\n\n[tui]\ntheme = \"dark\"\n"
    );
    assert_eq!(
        without_our_notify(&config).unwrap(),
        "# My settings\nmodel = \"gpt-5\"  # the good one\n\n\n[tui]\ntheme = \"dark\"\n"
    );

    // As written by earlier versions, on several lines
    let config = format!(
        "notify = [\n    \"/usr/bin/{EXECUTABLE_NAME}\",\n    \"codex-callback\",\n]\nmodel = \"o\"\n"
    );
    assert_eq!(without_our_notify(&config).unwrap(), "model = \"o\"\n");

    // The whole file, without a line ending
    assert_eq!(without_our_notify(&notify).unwrap(), "");
}

#[test]
fn test_other_notify_is_kept() {
    for config in [
        "",
        "model = \"gpt-5\"\n",
        "notify = [\"terminal-notifier\", \"-title\", \"Codex\"]\n",
        "notify = [\"viberails\"]\n",
        "notify = []\n",
        "notify = \"viberails codex-callback\"\n",
        "[profile]\nnotify = [\"viberails\", \"codex-callback\"]\n",
        "not toml",
    ] {
        assert!(without_our_notify(config).is_none(), "{config}");
    }
}

#[test]
fn test_install_and_uninstall_remove_the_old_notify() {
    let dir = tempfile::tempdir().unwrap();
    let codex = make_codex(dir.path());
    let config = dir.path().join("config.toml");
    let old = format!("notify = [\"/usr/bin/{EXECUTABLE_NAME}\", \"codex-callback\"]\n# end\n");

    fs::write(&config, &old).unwrap();
    assert_eq!(codex.list().unwrap().len(), 1);
    install(&codex);
    assert_eq!(fs::read_to_string(&config).unwrap(), "# end\n");

    fs::write(&config, &old).unwrap();
    uninstall(&codex);
    assert_eq!(fs::read_to_string(&config).unwrap(), "# end\n");
    assert!(codex.list().unwrap().is_empty());
}

#[test]
fn test_damaged_hooks_do_not_hide_the_old_notify() {
    let dir = tempfile::tempdir().unwrap();
    let codex = make_codex(dir.path());
    let config = dir.path().join("config.toml");
    fs::write(dir.path().join("hooks.json"), "{").unwrap();
    fs::write(
        &config,
        format!("notify = [\"/usr/bin/{EXECUTABLE_NAME}\", \"codex-callback\"]\n"),
    )
    .unwrap();

    assert_eq!(codex.list().unwrap().len(), 1);
    assert!(codex.uninstall("PreToolUse").is_err());
    assert!(!fs::read_to_string(&config).unwrap().contains("notify"));
}

#[test]
fn test_refresh_adds_the_hooks_of_an_earlier_install() {
    let dir = tempfile::tempdir().unwrap();
    let codex = make_codex(dir.path());
    let config = dir.path().join("config.toml");

    // Not installed: nothing to update
    assert!(!codex.refresh().unwrap());
    fs::write(&config, "notify = [\"other\"]\n").unwrap();
    assert!(!codex.refresh().unwrap());
    assert!(codex.list().unwrap().is_empty());

    let old = format!("notify = [\"/usr/bin/{EXECUTABLE_NAME}\", \"codex-callback\"]\n");
    fs::write(&config, &old).unwrap();
    assert!(codex.refresh().unwrap());
    assert!(!codex.refresh().unwrap());

    let json = read(&dir.path().join("hooks.json"));
    assert_eq!(json["hooks"].as_object().unwrap().len(), CODEX_HOOKS.len());
    // Still the only thing that runs until the hooks are approved
    assert_eq!(fs::read_to_string(&config).unwrap(), old);
}

// Events

#[test]
fn test_stop_event_has_the_response() {
    let dir = tempfile::tempdir().unwrap();
    let codex = make_codex(dir.path());

    let event = codex
        .enrich_stop_event(json!({ "hook_event_name": "Stop", "last_assistant_message": "done" }));
    assert_eq!(event["assistant_response"], "done");

    let event = json!({ "hook_event_name": "Stop", "last_assistant_message": null });
    assert_eq!(codex.enrich_stop_event(event.clone()), event);
}

// Discovery tests
#[test]
fn test_codex_discovery_id() {
    use crate::providers::ProviderDiscovery;
    use crate::providers::codex::CodexDiscovery;

    let discovery = CodexDiscovery;
    assert_eq!(discovery.id(), "codex");
}

#[test]
fn test_codex_discovery_display_name() {
    use crate::providers::ProviderDiscovery;
    use crate::providers::codex::CodexDiscovery;

    let discovery = CodexDiscovery;
    assert_eq!(discovery.display_name(), "OpenAI Codex CLI");
}

#[test]
fn test_codex_discovery_supported_hooks() {
    use crate::providers::ProviderDiscovery;
    use crate::providers::codex::CodexDiscovery;

    let discovery = CodexDiscovery;
    assert_eq!(
        discovery.supported_hooks(),
        ["PreToolUse", "UserPromptSubmit", "Stop"]
    );
    // Codex ignores hooks until they are approved
    assert!(discovery.after_install().unwrap().contains("/hooks"));
}
