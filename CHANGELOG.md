# Changelog

All notable changes to viberails will be documented in this file.

## [Unreleased] - TBD

### Breaking Changes

- **Command restructuring for uninstall operations**:
  - `uninstall` command is now an alias for `uninstall-hooks` (previously it had "magic" behavior that also removed the binary when all hooks were uninstalled)
  - `uninstall-hooks` - New primary command to remove hooks only; keeps binary, config, and data intact
  - `uninstall-all` - New command for complete cleanup: removes all hooks, binary, config directory, data directory, and temporary files

- **Behavior change for `uninstall` / `uninstall-hooks`**:
  - Previously: When all hooks were uninstalled, the command would also delete the binary automatically
  - Now: The command only removes hooks from selected providers. Binary and configuration are always retained. Use `uninstall-all` for complete removal.

### Added

- GitHub Copilot CLI provider support (install, uninstall, list hooks)

- New `uninstall-all` CLI command and TUI menu option for complete cleanup
  - Confirmation prompt before proceeding (CLI: stdin y/N prompt, TUI: select prompt)
  - `--yes` / `-y` flag to skip confirmation for scripted/CI usage
  - Removes all hooks from all detected providers
  - Deletes the binary from `~/.local/bin/viberails`
  - Removes config directory (`~/.config/viberails/`)
  - Removes data directory (`~/.local/share/viberails/`) including debug logs and upgrade state
  - Cleans up upgrade lock files (`.viberails.upgrade.lock`)
  - Cleans up temporary upgrade binaries (`viberails_upgrade_*`, `.viberails_new_*`)
  - Symlink safety: refuses to follow symlinks to prevent attacks

- New `uninstall-hooks` CLI command (with `uninstall` as backward-compatible alias)
  - Removes hooks from selected providers
  - Explicitly keeps binary and config for future use
  - Displays "Binary retained for future use" message

- Comprehensive E2E tests for uninstall functionality:
  - `tests/e2e/uninstall_all.bats` - Tests for complete cleanup command
  - `tests/e2e/uninstall_hooks.bats` - Tests for hooks-only removal and backward compatibility

### Fixed

- **Installations that only ever run hooks are now upgraded.** The upgrade check was skipped
  for hooks, so it only happened when someone ran a `viberails` command by hand. Hooks now
  start it in a detached process, at most once an hour, and never wait for it.
- **Upgrades only move forward.** The published version (`v1.0.8`) was compared as text with
  the running one (`1.0.8`), which never match: every check downloaded and reinstalled the
  same version, and a newer build was replaced by an older release. Versions are now compared
  as versions. `viberails upgrade --force` still installs whatever is published, and is no
  longer undone by the automatic check that followed it.
- An installation whose binary is a link into a directory that cannot be written to is upgraded.

- **GitHub Copilot CLI hooks no longer break Copilot for teammates.** They were written to
  `.github/hooks/hooks.json` in the repository, with the path of the binary in one person's
  home directory, and the README recommended committing that file. Copilot denies a tool use
  when its hook fails, so everyone without viberails at that path had every command refused.
  - The hooks are now in `~/.copilot/hooks/viberails.json` and cover every repository.
    Requires Copilot CLI 1.0.21 or later.
  - `install` and `uninstall` remove the old hooks from the repository they are run in.
    **Commit that change** if the file was committed.
  - Copilot now reports tools with the same names and fields as Claude Code (`Bash`,
    `tool_input`), so detection rules written for one apply to the other.
  - `postToolUse` is no longer hooked: it was sent as a second request to authorize a tool
    that had already run. Results of Copilot tools are therefore no longer recorded.
  - On Windows, the hooks now have the `powershell` command Copilot needs to run them.
  - A broken viberails setup no longer denies every Copilot command, unless `fail_open` is off.

- **OpenAI Codex CLI commands can now be blocked.** viberails was installed as the `notify`
  program, which Codex only runs at the end of a turn: nothing was ever checked beforehand.
  It now uses Codex's hooks (`PreToolUse`, `UserPromptSubmit` and `Stop`) in
  `~/.codex/hooks.json`. Requires Codex 0.124.0 or later.
  - **Codex asks you to approve new hooks**: start `codex`, enter `/hooks` and trust them.
  - `install` replaced a `notify` program you had set up, and dropped the comments of
    `config.toml`. It now only removes its own `notify` line, and leaves the rest as it is.

- **The OpenClaw gateway now loads the plugin.** Its manifest did not ask to be loaded at
  startup, so the gateway skipped it silently and no tool call was checked. Only
  `openclaw agent --local` did load it. Restart the gateway after installing.

- **OpenCode 2.x is supported.** It does not run plugins written for 1.x, and only says so in
  its log: no tool call was checked. The plugin now works in both, from OpenCode 1.3.4 on,
  and `install` refuses older versions, which fail to start with it.

- **The fixes for Codex, OpenCode and OpenClaw reach existing installations.** An upgrade only
  replaced the binary, and left the files in the AI tools as they were. The first run of a new
  version now updates those that are installed, and tries again once an hour if one cannot be.
  OpenCode is only updated once its version is known, as one older than 1.3.4 would not start:
  if `opencode` is not in the path, run `viberails install`.
  It does not for GitHub Copilot CLI: run `viberails install` again there, since the new hooks
  apply to all your repositories. The next `viberails` command you run tells which tools were
  updated, as some have to be restarted, and Codex asks for your approval.
- **`install` leaves a tool alone when its version is too old for the new hooks.** It says which
  version is needed, and keeps what an earlier viberails installed.
- **Installations in a home directory that is reached through a link are upgraded too.** On
  Linux, running `viberails install` again there also removed the binary.

- **An unresponsive cloud no longer holds up every tool call.** Each call waited 10 seconds.
  The wait is now 5 seconds, and after two calls in a row without an answer the cloud is left
  alone for 30 seconds: tool calls are then allowed or blocked at once, depending on `fail_open`.
  Requests over 64 KB that time out do not count, as the connection may just be slow.
- **`fail_open: false` now also holds when the setup is broken.** A missing team, an unusable
  team URL, a damaged `config.json` or an unreadable event made the hook exit with an error,
  which AI tools treat as "go ahead". The tool use is now blocked, with the cause.
- A `config.json` with only some of the settings, as the README shows, is accepted. It was
  rejected, which turned all checks off. So is one saved as UTF-16, or as UTF-8 with a BOM, as
  PowerShell does.
- `"auto_upgrade": false` holds even when there is a mistake elsewhere in `config.json`.
- Events written on several lines are accepted, and so are those with half of an emoji, which
  were not checked.
- A configuration directory that is read-only, or belongs to an administrator, can be used.
- **The starter detection rules cover the current tools.** They missed the shell of OpenCode 2.x,
  file changes made with a patch (Codex, OpenCode 2.x), and the new hook files of Codex and
  Copilot. Only teams created from now on get them: the rules of existing teams do not change.
- The team URL, which contains the secret, is no longer part of an error message.

- **OpenCode provider now works.** It was registered and offered in the installer, but
  installing it had no effect: nothing ever invoked `viberails opencode-callback`.
  - Wrote hooks into an `opencode.json` key (`plugins`, an object of `{enabled, command}`)
    that OpenCode does not read. The real config key is `plugin`, an array, and OpenCode
    has no shell-command hook at all — plugins are JavaScript modules loaded from disk.
  - Resolved the config directory with `dirs::config_dir()`, which is
    `~/Library/Application Support` on macOS and `%APPDATA%` on Windows. OpenCode reads
    `$XDG_CONFIG_HOME/opencode`, falling back to `~/.config/opencode`, on every platform.
    OpenCode was therefore reported as "not detected" on macOS even when installed.
  - Now installs a generated plugin at `~/.config/opencode/plugin/<name>.js` and makes no
    changes to `opencode.json`. The plugin forwards tool calls to the callback binary over
    the same stdin/stdout protocol as every other provider, and denies a call by throwing,
    which surfaces the policy reason to the model.
  - `list` reports the binary path read back out of the installed plugin, so a plugin left
    pointing at a moved binary shows as stale rather than healthy.
  - `install`, `list` and `uninstall-hooks` all act only on a plugin viberails generated:
    any other file at that path is neither claimed, overwritten nor deleted, and any other
    plugin in the directory is left alone.
  - `OPENCODE_CONFIG` is no longer consulted. It names a config *file* that OpenCode merges
    and never moves plugin discovery, so installing beside it reported success while
    enforcing nothing. The plugin now always goes to the directory OpenCode globs.
  - The plugin no longer raises an uncaught exception inside OpenCode when the callback
    exits before reading stdin — which is what it does whenever the organization is
    unauthorized or the cloud cannot be reached. That EPIPE arrives as a stream `error`
    event, which a `try`/`catch` around the write cannot see.
  - Installing removes the obsolete `plugins` entry earlier versions wrote into
    `opencode.json`. Only that entry is touched, and never a config we cannot parse.

- **Primer D&R rules can now match OpenCode tool calls.** Every shipped rule compared
  `tool_name` against Claude Code's capitalized spelling (`Write`) and read arguments from
  snake_case keys (`tool_input/file_path`); OpenCode reports `write` and `tool_input/filePath`,
  so none of them could ever fire for it. The rules now match either spelling.
  - `vr-hook-config-tamper` watches the OpenCode plugin file rather than `opencode.json`,
    which viberails no longer writes: deleting the plugin is what disables enforcement.

### Security

- Added symlink attack protection in uninstall operations
  - `safe_remove_file()` and `safe_remove_dir_all()` functions check for symlinks before removal
  - Prevents malicious symlinks from tricking the uninstaller into deleting files outside viberails' control

### Changed

- TUI menu now shows "Remove Hooks" (shortcut `u`) for hook removal
- Replaced "Uninstall" menu option (shortcut `f`) with "Uninstall Everything" (shortcut `e`) for complete cleanup

### Related

- PR: #20

## [1.0.3] - 2026-02-06

- Less frequent upgrade polls (#24)

## [1.0.2] - 2026-02-05

- security: harden auto-upgrade mechanism (#15)

## [1.0.1] - 2026-02-04

- fix: restore configure CLI command (#22)
- fix: prevent hook process hang from upgrade FD leak and missing timeout (#21)

## [1.0.0] - 2026-02-03

- feat: auto-open team dashboard in browser after setup (#19)
- security: enforce secure permissions on config files and directories (#18)
- CI: Add cargo caching and streamline approval workflow (#14)
- Fix text wrapping in message component (#17)
- docs: add security note about curl|bash installer (#16)
- ux: show success message and exit after installation (#13)

## [0.1.x] - Earlier releases

Initial development releases with core functionality:
- Hook installation for Claude Code, Cursor, Gemini CLI, OpenAI Codex, OpenCode, and OpenClaw
- Team initialization and joining via OAuth
- Configuration management
- Auto-upgrade functionality
- Debug mode for troubleshooting
