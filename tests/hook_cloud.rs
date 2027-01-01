//! Tests of the hook -> cloud path (`src/hooks/hook.rs` and `src/cloud/query.rs`
//! through the provider IO): the `viberails` binary is run the way an AI tool
//! runs it (payload on stdin, or as an argument for Codex) against a local
//! stand-in for the org's hook endpoint, with config and data directories
//! isolated per test. Covers the allow/deny verdicts, what is sent to the
//! cloud, and what `fail_open` does when the cloud cannot be used.

use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

const OID: &str = "test-oid";
const SECRET: &str = "test-secret";
const INSTALL_ID: &str = "test-install-id";

/// Longer than anything takes on a busy machine, to fail rather than hang.
const HANG: Duration = Duration::from_secs(30);

/// One HTTP request as the mock cloud received it.
struct CapturedRequest {
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl CapturedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body).expect("request body should be JSON")
    }
}

/// A local stand-in for the org's hook endpoint. It answers every request
/// with a fixed status and body and records what it received.
struct MockCloud {
    port: u16,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
}

impl MockCloud {
    fn start(status: u16, body: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock cloud");
        let port = listener.local_addr().expect("mock cloud address").port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let body = body.to_string();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                let Some(request) = read_request(&stream) else {
                    continue;
                };
                seen.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(request);
                let reply = format!(
                    "HTTP/1.1 {status} Mock\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes());
                let _ = stream.flush();
            }
        });
        Self { port, requests }
    }

    /// The hook URL as the org config stores it: the last segment is the secret.
    fn hook_url(&self) -> String {
        format!(
            "http://127.0.0.1:{}/{OID}/viberails-adapter/{SECRET}",
            self.port
        )
    }

    fn requests(&self) -> MutexGuard<'_, Vec<CapturedRequest>> {
        self.requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Where the releases are, when this stands in for the release server.
    fn releases_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Waits for a process that was left running to ask for something.
    fn wait_for_request(&self) {
        let start = Instant::now();
        while self.requests().is_empty() {
            assert!(start.elapsed() < HANG, "no request");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

/// A server that accepts connections and never answers.
struct SilentServer {
    port: u16,
    /// They stay open for as long as they are in there.
    connections: Receiver<TcpStream>,
}

impl SilentServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind silent server");
        let port = listener.local_addr().expect("silent server address").port();
        let (sender, connections) = mpsc::channel();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if sender.send(stream).is_err() {
                    break;
                }
            }
        });
        Self { port, connections }
    }

    fn hook_url(&self) -> String {
        format!(
            "http://127.0.0.1:{}/{OID}/viberails-adapter/{SECRET}",
            self.port
        )
    }
}

/// Whether the other side still waits for an answer, once it sent its request.
fn is_still_waiting(stream: &mut TcpStream) -> bool {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let mut buffer = [0; 4096];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => return false,
            Ok(_) => {}
            Err(e) => return matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
        }
    }
}

fn read_request(stream: &TcpStream) -> Option<CapturedRequest> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line).ok()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let url = parts.next()?.to_string();

    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        let (key, value) = line.split_once(':')?;
        headers.push((key.trim().to_ascii_lowercase(), value.trim().to_string()));
    }

    let length = headers
        .iter()
        .find(|(key, _)| key == "content-length")
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).ok()?;

    Some(CapturedRequest {
        method,
        url,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

/// A hook URL on a local port nothing listens on.
fn unreachable_hook_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind free port");
    let port = listener.local_addr().expect("free port address").port();
    drop(listener);
    format!("http://127.0.0.1:{port}/{OID}/viberails-adapter/{SECRET}")
}

/// Isolated config/data/home directories holding one config.json.
struct Sandbox {
    _dir: tempfile::TempDir,
    root: PathBuf,
    /// Where viberails is told that it is installed.
    bin: PathBuf,
    /// Where Codex is configured.
    codex: PathBuf,
    /// Where upgrades come from: nowhere, unless a test has a server for it.
    releases: String,
}

impl Sandbox {
    fn new(user: &Value, oid: &str, hook_url: &str) -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().to_path_buf();
        for sub in ["config", "data", "home", "bin"] {
            std::fs::create_dir_all(root.join(sub)).expect("create sandbox dir");
        }
        let config = json!({
            "user": user,
            "install_id": INSTALL_ID,
            "org": { "oid": oid, "name": "Test Org", "url": hook_url },
        });
        std::fs::write(
            root.join("config").join("config.json"),
            serde_json::to_vec_pretty(&config).expect("serialize config"),
        )
        .expect("write config");
        let bin = root.join("bin");
        let codex = root.join("home").join(".codex");
        Self {
            _dir: dir,
            root,
            bin,
            codex,
            releases: "http://127.0.0.1:1".to_string(),
        }
    }

    fn run(&self, args: &[&str], stdin: &str) -> Output {
        self.run_program(Path::new(env!("CARGO_BIN_EXE_viberails")), args, stdin)
    }

    /// Run the binary from the place it is installed in, as real hooks do.
    fn run_installed(&self, args: &[&str], stdin: &str) -> Output {
        let program = self.installed_binary();
        if !program.exists() {
            std::fs::copy(env!("CARGO_BIN_EXE_viberails"), &program).expect("install viberails");
        }
        self.run_program(&program, args, stdin)
    }

    fn installed_binary(&self) -> PathBuf {
        self.bin
            .join(format!("viberails{}", std::env::consts::EXE_SUFFIX))
    }

    fn config_file(&self) -> PathBuf {
        self.root.join("config").join("config.json")
    }

    /// Configures Codex the way earlier versions of viberails did.
    fn add_old_codex_integration(&self) {
        std::fs::create_dir_all(&self.codex).expect("create codex dir");
        let program = format!("/old/viberails{}", std::env::consts::EXE_SUFFIX);
        std::fs::write(
            self.codex.join("config.toml"),
            format!("notify = ['{program}', 'codex-callback']\n"),
        )
        .expect("write codex config");
    }

    /// As if a tool use had timed out this long ago.
    fn add_cloud_failure(&self, age: u64) {
        let last_failure = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_secs()
            - age;
        std::fs::write(
            self.root.join("data").join("cloud_outage.json"),
            json!({ "failures": 1, "last_failure": last_failure }).to_string(),
        )
        .expect("write outage state");
    }

    fn upgrade_state(&self) -> Option<Value> {
        let data = std::fs::read(self.root.join("data").join("upgrade_state.json")).ok()?;
        serde_json::from_slice(&data).ok()
    }

    fn run_program(&self, program: &Path, args: &[&str], stdin: &str) -> Output {
        let mut command = Command::new(program);
        command
            .args(args)
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("home"))
            .env("XDG_DATA_HOME", self.root.join("home"))
            .env("VIBERAILS_CONFIG_DIR", self.root.join("config"))
            .env("VIBERAILS_DATA_DIR", self.root.join("data"))
            .env("VIBERAILS_BIN_DIR", &self.bin)
            .env("CODEX_HOME", &self.codex)
            .env("VB_UPGRADE_URL", &self.releases)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        // Linux does not run a file that is open for writing, and a process that
        // another test starts while the binary is copied has it open for a moment.
        let mut spawned = command.spawn();
        for _ in 0..50 {
            if !matches!(&spawned, Err(e) if e.kind() == ErrorKind::ExecutableFileBusy) {
                break;
            }
            thread::sleep(Duration::from_millis(20));
            spawned = command.spawn();
        }
        let mut child = spawned.expect("start viberails");
        if let Some(mut input) = child.stdin.take() {
            // The hook may exit before reading stdin (e.g. config errors).
            let _ = input.write_all(stdin.as_bytes());
        }
        child.wait_with_output().expect("wait for viberails")
    }
}

fn user(fail_open: bool) -> Value {
    json!({
        "fail_open": fail_open,
        "audit_tool_use": true,
        "audit_prompts": true,
        "debug": false,
        "auto_upgrade": false,
    })
}

fn tool_use() -> Value {
    json!({
        "session_id": "session-123",
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "tool_input": { "command": "rm -rf /tmp/build" },
    })
}

fn line(value: &Value) -> String {
    format!("{value}\n")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn assert_success(out: &Output) {
    assert!(
        out.status.success(),
        "viberails exited with {:?}\nstdout: {}\nstderr: {}",
        out.status,
        stdout(out),
        stderr(out)
    );
}

/// The block answer the hook wrote to stdout.
fn block_answer(out: &Output) -> Value {
    serde_json::from_str(&stdout(out))
        .unwrap_or_else(|e| panic!("expected a block answer on stdout ({e}): {:?}", stdout(out)))
}

// ---- tool use: verdicts ----

#[test]
fn tool_use_allowed_by_cloud_is_approved_silently() {
    let cloud = MockCloud::start(200, r#"{"success":true}"#);
    let sandbox = Sandbox::new(&user(false), OID, &cloud.hook_url());
    let payload = tool_use();

    let out = sandbox.run(&["claude-callback"], &line(&payload));

    assert_success(&out);
    assert_eq!(stdout(&out), "", "approve must write nothing");

    let requests = cloud.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.url,
        format!("/{OID}/viberails-adapter"),
        "the secret is sent as a header, not in the URL"
    );
    assert_eq!(request.header("lc-secret"), Some(SECRET));

    let body = request.json();
    let meta = &body["meta_data"];
    assert_eq!(meta["type"], "auth");
    assert_eq!(meta["source"], "claudecode");
    assert_eq!(meta["installation_id"], INSTALL_ID);
    assert_eq!(meta["session_id"], "session-123");
    assert!(meta["request_id"].as_str().is_some_and(|id| !id.is_empty()));
    assert!(meta["ts"].as_u64().is_some_and(|ts| ts > 0));
    assert!(meta["version"]["version"].is_string());
    assert_eq!(body["auth"], payload);
    assert!(body.get("notify").is_none());
}

#[test]
fn tool_use_denied_by_cloud_is_blocked_with_the_policy_reason() {
    let cloud = MockCloud::start(
        200,
        r#"{"success":false,"reason":"destructive command","rule":"no-rm-rf"}"#,
    );
    let sandbox = Sandbox::new(&user(true), OID, &cloud.hook_url());

    let out = sandbox.run(&["claude-callback"], &line(&tool_use()));

    assert_success(&out);
    assert_eq!(
        block_answer(&out),
        json!({
            "decision": "block",
            "reason": "Command blocked by policy. Reason: destructive command Rule: no-rm-rf",
        })
    );
}

#[test]
fn tool_use_denied_without_details_is_still_blocked() {
    let cloud = MockCloud::start(200, r#"{"success":false}"#);
    let sandbox = Sandbox::new(&user(true), OID, &cloud.hook_url());

    let out = sandbox.run(&["claude-callback"], &line(&tool_use()));

    assert_success(&out);
    assert_eq!(
        block_answer(&out),
        json!({ "decision": "block", "reason": "Command blocked by policy." })
    );
}

#[test]
fn tool_use_is_not_sent_when_audit_tool_use_is_off() {
    let cloud = MockCloud::start(200, r#"{"success":false}"#);
    let mut settings = user(false);
    settings["audit_tool_use"] = json!(false);
    let sandbox = Sandbox::new(&settings, OID, &cloud.hook_url());

    let out = sandbox.run(&["claude-callback"], &line(&tool_use()));

    assert_success(&out);
    assert_eq!(stdout(&out), "");
    assert_eq!(cloud.requests().len(), 0);
}

// ---- tool use: cloud failures and fail_open ----

#[test]
fn cloud_error_status_with_fail_open_approves() {
    let cloud = MockCloud::start(500, "upstream exploded");
    let sandbox = Sandbox::new(&user(true), OID, &cloud.hook_url());

    let out = sandbox.run(&["claude-callback"], &line(&tool_use()));

    assert_success(&out);
    assert_eq!(stdout(&out), "");
    assert_eq!(cloud.requests().len(), 1);
}

#[test]
fn cloud_error_status_with_fail_closed_blocks() {
    let cloud = MockCloud::start(500, "upstream exploded");
    let sandbox = Sandbox::new(&user(false), OID, &cloud.hook_url());

    let out = sandbox.run(&["claude-callback"], &line(&tool_use()));

    assert_success(&out);
    assert_eq!(
        block_answer(&out),
        json!({
            "decision": "block",
            "reason": "viberails cloud failure (Authorization request failed with status 500: upstream exploded)",
        })
    );
}

#[test]
fn unreachable_cloud_with_fail_open_approves() {
    let sandbox = Sandbox::new(&user(true), OID, &unreachable_hook_url());

    let out = sandbox.run(&["claude-callback"], &line(&tool_use()));

    assert_success(&out);
    assert_eq!(stdout(&out), "");
}

#[test]
fn unreachable_cloud_with_fail_closed_blocks_without_leaking_the_secret() {
    let sandbox = Sandbox::new(&user(false), OID, &unreachable_hook_url());

    let out = sandbox.run(&["claude-callback"], &line(&tool_use()));

    assert_success(&out);
    let answer = block_answer(&out);
    assert_eq!(answer["decision"], "block");
    let reason = answer["reason"].as_str().unwrap_or_default();
    assert!(
        reason.starts_with("viberails cloud failure (Failed to connect to hook server at"),
        "{reason}"
    );
    assert!(
        !reason.contains(SECRET),
        "block reason exposes the secret: {reason}"
    );
}

#[test]
fn invalid_cloud_response_with_fail_closed_blocks() {
    let cloud = MockCloud::start(200, "<html>not json</html>");
    let sandbox = Sandbox::new(&user(false), OID, &cloud.hook_url());

    let out = sandbox.run(&["claude-callback"], &line(&tool_use()));

    assert_success(&out);
    let answer = block_answer(&out);
    assert_eq!(answer["decision"], "block");
    assert!(
        answer["reason"]
            .as_str()
            .is_some_and(|r| r.contains("invalid JSON")),
        "{answer}"
    );
}

#[test]
fn invalid_cloud_response_with_fail_open_approves() {
    let cloud = MockCloud::start(200, "<html>not json</html>");
    let sandbox = Sandbox::new(&user(true), OID, &cloud.hook_url());

    let out = sandbox.run(&["claude-callback"], &line(&tool_use()));

    assert_success(&out);
    assert_eq!(stdout(&out), "");
}

// ---- configuration problems (hook.rs, before any cloud call) ----

#[test]
fn unusable_hook_url_with_fail_open_lets_the_tool_run() {
    let sandbox = Sandbox::new(&user(true), OID, "http://127.0.0.1:9/too-short");

    let out = sandbox.run(&["claude-callback"], &line(&tool_use()));

    assert_success(&out);
    assert_eq!(stdout(&out), "");
}

/// The hook answered with a block saying that the tool use was not checked.
fn assert_blocked_as_unchecked(out: &Output, cause: &str) {
    assert_success(out);
    let answer = block_answer(out);
    assert_eq!(answer["decision"], "block");
    let reason = answer["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("could not check this tool use") && reason.contains(cause),
        "{reason}"
    );
    assert!(
        !reason.contains(SECRET),
        "block reason exposes the secret: {reason}"
    );
}

#[test]
fn unusable_hook_url_with_fail_closed_blocks() {
    let sandbox = Sandbox::new(&user(false), OID, "http://127.0.0.1:9/too-short");

    let out = sandbox.run(&["claude-callback"], &line(&tool_use()));

    assert_blocked_as_unchecked(&out, "Unable to initialize Cloud API");
}

#[test]
fn unauthorized_install_with_fail_closed_blocks() {
    let sandbox = Sandbox::new(&user(false), "", "");

    let out = sandbox.run(&["claude-callback"], &line(&tool_use()));

    assert_blocked_as_unchecked(&out, "not authorized");
}

#[test]
fn damaged_config_with_fail_closed_blocks_tools_only() {
    let sandbox = Sandbox::new(&user(false), OID, &unreachable_hook_url());
    let file = sandbox.root.join("config").join("config.json");
    let config = std::fs::read_to_string(&file).expect("read config");
    std::fs::write(&file, config.trim_end().trim_end_matches('}')).expect("damage config");

    let out = sandbox.run(&["claude-callback"], &line(&tool_use()));
    assert_blocked_as_unchecked(&out, "Unable to deserialize configuration data");

    // For a Stop event, a block would tell the agent to keep going.
    let stop = json!({ "session_id": "s", "hook_event_name": "Stop" });
    let out = sandbox.run(&["claude-callback"], &line(&stop));
    assert!(!out.status.success());
    assert_eq!(stdout(&out), "");
}

#[test]
fn damaged_config_blocks_nothing_when_audit_tool_use_is_off() {
    let mut settings = user(false);
    settings["audit_tool_use"] = json!(false);
    let sandbox = Sandbox::new(&settings, OID, &unreachable_hook_url());
    let file = sandbox.config_file();
    let config = std::fs::read_to_string(&file).expect("read config");
    std::fs::write(&file, config.trim_end().trim_end_matches('}')).expect("damage config");

    let out = sandbox.run(&["claude-callback"], &line(&tool_use()));

    assert!(!out.status.success());
    assert_eq!(stdout(&out), "");
}

/// It can belong to an administrator, or be on a read-only disk.
#[cfg(target_os = "macos")]
#[test]
fn config_directory_whose_permissions_cannot_be_changed_is_used() {
    let cloud = MockCloud::start(200, r#"{"success":false}"#);
    let sandbox = Sandbox::new(&user(false), OID, &cloud.hook_url());
    let chflags = |flag| {
        Command::new("chflags")
            .args([flag, "config"])
            .current_dir(&sandbox.root)
            .status()
            .is_ok_and(|status| status.success())
    };

    assert!(chflags("uchg"));
    let out = sandbox.run(&["claude-callback"], &line(&tool_use()));
    assert!(chflags("nouchg"));

    assert_success(&out);
    let reason = block_answer(&out)["reason"].to_string();
    assert!(!reason.contains("could not check"), "{reason}");
    assert_eq!(cloud.requests().len(), 1);
}

#[test]
fn unusable_event_with_fail_closed_blocks_if_it_is_a_tool_use() {
    let cloud = MockCloud::start(200, r#"{"success":true}"#);
    let sandbox = Sandbox::new(&user(false), OID, &cloud.hook_url());

    let out = sandbox.run(
        &["claude-callback"],
        r#"{"tool_name":"Bash","tool_input":{"#,
    );
    assert_blocked_as_unchecked(&out, "Unable to read the hook event");

    let out = sandbox.run(&["claude-callback"], r#"{"hook_event_name":"Stop","#);
    assert!(!out.status.success());
    assert_eq!(stdout(&out), "");
}

/// JavaScript writes half of an emoji that way, and JSON parsers refuse it.
#[test]
fn half_a_surrogate_pair_does_not_hide_a_tool_use() {
    let cloud = MockCloud::start(200, r#"{"success":false}"#);
    let sandbox = Sandbox::new(&user(true), OID, &cloud.hook_url());

    let out = sandbox.run(
        &["claude-callback"],
        r#"{"tool_name":"Bash","tool_input":{"command":"rm x # \ud83d"}}"#,
    );

    assert_success(&out);
    assert_eq!(block_answer(&out)["decision"], "block");
    let sent = cloud.requests()[0].json();
    assert_eq!(sent["auth"]["tool_input"]["command"], "rm x # \u{fffd}");
}

#[test]
fn mistake_before_the_tool_name_with_fail_closed_blocks() {
    let sandbox = Sandbox::new(&user(false), OID, &unreachable_hook_url());

    let out = sandbox.run(
        &["claude-callback"],
        "{\"cwd\":\"C:\\Users\\jo\",\"tool_name\":\"Bash\",\"tool_input\":{}}\n",
    );

    assert_blocked_as_unchecked(&out, "Unable to read the hook event");
}

#[test]
fn config_saved_as_utf16_is_used() {
    let cloud = MockCloud::start(200, r#"{"success":false}"#);
    let sandbox = Sandbox::new(&user(true), OID, &cloud.hook_url());
    let file = sandbox.config_file();
    let config = std::fs::read_to_string(&file).expect("read config");
    let utf16: Vec<u8> = std::iter::once(0xFEFF)
        .chain(config.encode_utf16())
        .flat_map(u16::to_le_bytes)
        .collect();
    std::fs::write(&file, utf16).expect("write config");

    let out = sandbox.run(&["claude-callback"], &line(&tool_use()));

    assert_success(&out);
    assert_eq!(block_answer(&out)["decision"], "block");
}

#[test]
fn config_without_install_id_gets_one_that_stays() {
    let cloud = MockCloud::start(200, r#"{"success":true}"#);
    let sandbox = Sandbox::new(&user(true), OID, &cloud.hook_url());
    let file = sandbox.config_file();
    let mut config: Value =
        serde_json::from_slice(&std::fs::read(&file).expect("read config")).expect("parse config");
    config
        .as_object_mut()
        .expect("config object")
        .remove("install_id");
    std::fs::write(&file, config.to_string()).expect("write config");

    for _ in 0..2 {
        assert_success(&sandbox.run(&["claude-callback"], &line(&tool_use())));
    }

    let requests = cloud.requests();
    let id = |index: usize| requests[index].json()["meta_data"]["installation_id"].clone();
    assert!(id(0).as_str().is_some_and(|id| !id.is_empty()));
    assert_eq!(id(0), id(1));
}

#[test]
fn unusable_binary_directory_does_not_prevent_the_check() {
    let cloud = MockCloud::start(200, r#"{"success":false}"#);
    let mut sandbox = Sandbox::new(&user(true), OID, &cloud.hook_url());
    // It cannot be created in a file
    sandbox.bin = sandbox.config_file().join("bin");

    let out = sandbox.run(&["claude-callback"], &line(&tool_use()));

    assert_success(&out);
    assert_eq!(block_answer(&out)["decision"], "block");
}

#[test]
fn event_on_several_lines_is_checked() {
    let cloud = MockCloud::start(200, r#"{"success":false}"#);
    let sandbox = Sandbox::new(&user(true), OID, &cloud.hook_url());
    let payload = serde_json::to_string_pretty(&tool_use()).expect("serialize payload");

    let out = sandbox.run(&["claude-callback"], &payload);

    assert_success(&out);
    assert_eq!(block_answer(&out)["decision"], "block");
    assert_eq!(cloud.requests()[0].json()["auth"], tool_use());
}

// ---- a cloud that accepts connections and never answers ----

#[test]
fn unresponsive_cloud_does_not_hold_up_every_tool_use() {
    let cloud = SilentServer::start();

    for fail_open in [true, false] {
        let sandbox = Sandbox::new(&user(fail_open), OID, &cloud.hook_url());
        sandbox.add_cloud_failure(0);

        let start = Instant::now();
        let first = sandbox.run(&["claude-callback"], &line(&tool_use()));
        let waited = start.elapsed();
        assert_success(&first);
        assert!(
            waited > Duration::from_secs(4) && waited < HANG,
            "waited {waited:?}"
        );

        // The next one does not even ask
        let second = sandbox.run(&["claude-callback"], &line(&tool_use()));
        assert_success(&second);
        assert_eq!(cloud.connections.try_iter().count(), 1);

        if fail_open {
            assert_eq!(stdout(&first), "");
            assert_eq!(stdout(&second), "");
        } else {
            assert_eq!(block_answer(&first)["decision"], "block");
            let reason = block_answer(&second)["reason"].to_string();
            assert!(reason.contains("The cloud is not responding"), "{reason}");
        }
    }
}

#[test]
fn unauthorized_install_is_an_error_and_calls_no_cloud() {
    let cloud = MockCloud::start(200, r#"{"success":true}"#);
    let sandbox = Sandbox::new(&user(true), "", &cloud.hook_url());

    let out = sandbox.run(&["claude-callback"], &line(&tool_use()));

    assert!(!out.status.success(), "stdout: {}", stdout(&out));
    assert!(stderr(&out).contains("not authorized"), "{}", stderr(&out));
    assert_eq!(stdout(&out), "");
    assert_eq!(cloud.requests().len(), 0);
}

// ---- Copilot: an error of the hook denies the tool use ----

#[test]
fn copilot_denial_uses_its_own_format() {
    let cloud = MockCloud::start(200, r#"{"success":false,"reason":"destructive command"}"#);
    let sandbox = Sandbox::new(&user(true), OID, &cloud.hook_url());

    let out = sandbox.run(&["copilot-callback"], &line(&tool_use()));

    assert_success(&out);
    assert_eq!(
        block_answer(&out),
        json!({
            "permissionDecision": "deny",
            "permissionDecisionReason": "Command blocked by policy. Reason: destructive command",
        })
    );
}

#[test]
fn copilot_broken_setup_denies_only_with_fail_closed() {
    let sandbox = Sandbox::new(&user(true), "", "");
    let out = sandbox.run(&["copilot-callback"], &line(&tool_use()));
    assert_success(&out);
    assert_eq!(stdout(&out), "");
    assert!(stderr(&out).contains("not authorized"), "{}", stderr(&out));

    let sandbox = Sandbox::new(&user(false), "", "");
    let out = sandbox.run(&["copilot-callback"], &line(&tool_use()));
    assert_success(&out);
    assert_eq!(block_answer(&out)["permissionDecision"], "deny");
}

// ---- prompts and other non-tool events: notify only ----

#[test]
fn prompt_is_sent_as_a_notification_and_never_blocked() {
    // Even a failing cloud must not block a prompt.
    let cloud = MockCloud::start(500, "down");
    let sandbox = Sandbox::new(&user(false), OID, &cloud.hook_url());
    let payload = json!({
        "session_id": "session-9",
        "hook_event_name": "UserPromptSubmit",
        "prompt": "summarise the build log",
    });

    let out = sandbox.run(&["claude-callback"], &line(&payload));

    assert_success(&out);
    assert_eq!(stdout(&out), "");
    let requests = cloud.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].header("lc-secret"), Some(SECRET));
    let body = requests[0].json();
    assert_eq!(body["meta_data"]["type"], "notify");
    assert_eq!(body["meta_data"]["source"], "claudecode");
    assert_eq!(body["meta_data"]["session_id"], "session-9");
    assert_eq!(body["notify"], payload);
    assert!(body.get("auth").is_none());
}

#[test]
fn prompt_is_not_sent_when_audit_prompts_is_off() {
    let cloud = MockCloud::start(200, "{}");
    let mut settings = user(false);
    settings["audit_prompts"] = json!(false);
    let sandbox = Sandbox::new(&settings, OID, &cloud.hook_url());
    let payload =
        json!({ "session_id": "s", "hook_event_name": "UserPromptSubmit", "prompt": "hi" });

    let out = sandbox.run(&["claude-callback"], &line(&payload));

    assert_success(&out);
    assert_eq!(cloud.requests().len(), 0);
}

#[test]
fn empty_stdin_is_not_an_error() {
    let cloud = MockCloud::start(200, r#"{"success":true}"#);
    let sandbox = Sandbox::new(&user(false), OID, &cloud.hook_url());

    let out = sandbox.run(&["claude-callback"], "");

    assert_success(&out);
    assert_eq!(stdout(&out), "");
    assert_eq!(cloud.requests().len(), 0);
}

// ---- Codex: hooks, and the notify program of earlier versions ----

#[test]
fn codex_tool_use_can_be_denied() {
    let cloud = MockCloud::start(200, r#"{"success":false,"reason":"no"}"#);
    let sandbox = Sandbox::new(&user(true), OID, &cloud.hook_url());

    let out = sandbox.run(&["codex-callback"], &line(&tool_use()));

    assert_success(&out);
    assert_eq!(
        block_answer(&out),
        json!({ "decision": "block", "reason": "Command blocked by policy. Reason: no" })
    );
    let body = cloud.requests()[0].json();
    assert_eq!(body["meta_data"]["type"], "auth");
    assert_eq!(body["meta_data"]["source"], "codex");
    assert_eq!(body["auth"], tool_use());
}

#[test]
fn codex_notification_is_sent_and_cloud_errors_do_not_fail_the_hook() {
    let cloud = MockCloud::start(500, "down");
    let sandbox = Sandbox::new(&user(false), OID, &cloud.hook_url());
    let payload = json!({
        "type": "agent-turn-complete",
        "turn-id": "turn-1",
        "input-messages": ["fix the tests"],
        "last-assistant-message": "done",
    });

    let out = sandbox.run(&["codex-callback", &payload.to_string()], "");

    assert_success(&out);
    let requests = cloud.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url, format!("/{OID}/viberails-adapter"));
    assert_eq!(requests[0].header("lc-secret"), Some(SECRET));
    let body = requests[0].json();
    assert_eq!(body["meta_data"]["type"], "notify");
    assert_eq!(body["meta_data"]["source"], "codex");
    assert!(body["meta_data"].get("session_id").is_none());
    assert_eq!(body["notify"], payload);
}

#[test]
fn codex_invalid_payload_is_an_error() {
    let cloud = MockCloud::start(200, "{}");
    let sandbox = Sandbox::new(&user(true), OID, &cloud.hook_url());

    let out = sandbox.run(&["codex-callback", "not json"], "");

    assert!(!out.status.success());
    assert_eq!(cloud.requests().len(), 0);
}

#[test]
fn codex_unusable_hook_url_with_fail_open_is_not_an_error() {
    let sandbox = Sandbox::new(&user(true), OID, "http://127.0.0.1:9/too-short");

    let out = sandbox.run(&["codex-callback", r#"{"type":"agent-turn-complete"}"#], "");

    assert_success(&out);
}

// ---- upgrade check from hooks ----

/// Its upload may just be slow, which says nothing of the next tool use.
#[test]
fn large_tool_use_without_an_answer_does_not_pause_the_checks() {
    let cloud = SilentServer::start();
    let sandbox = Sandbox::new(&user(false), OID, &cloud.hook_url());
    sandbox.add_cloud_failure(10);

    let mut large = tool_use();
    large["tool_input"]["command"] = json!("x".repeat(100 * 1024));
    let out = sandbox.run(&["claude-callback"], &line(&large));
    let reason = block_answer(&out)["reason"].to_string();
    assert!(
        reason.contains("Failed to connect to hook server"),
        "{reason}"
    );

    let state = std::fs::read(sandbox.root.join("data").join("cloud_outage.json"))
        .expect("read outage state");
    let state: Value = serde_json::from_slice(&state).expect("outage state should be JSON");
    assert_eq!(state["failures"], 1);
}

fn user_with_auto_upgrade() -> Value {
    let mut settings = user(true);
    settings["auto_upgrade"] = json!(true);
    settings
}

#[test]
fn hook_starts_the_upgrade_check_without_holding_up_the_tool() {
    let cloud = MockCloud::start(200, r#"{"success":true}"#);
    let releases = SilentServer::start();
    let mut sandbox = Sandbox::new(&user_with_auto_upgrade(), OID, &cloud.hook_url());
    sandbox.releases = format!("http://127.0.0.1:{}", releases.port);

    // Returns once the hook's stdout and stderr are closed, as an AI tool waits
    // for. The upgrade cannot be over by then: it has no answer to its request.
    let out = sandbox.run_installed(&["claude-callback"], &line(&tool_use()));
    assert_success(&out);
    assert_eq!(stdout(&out), "");

    let mut upgrade = releases
        .connections
        .recv_timeout(HANG)
        .expect("the upgrade asks for the release");
    assert!(is_still_waiting(&mut upgrade));

    let state = sandbox.upgrade_state().expect("the check was recorded");
    assert!(state["last_poll"].as_u64().is_some_and(|ts| ts > 0));
}

#[test]
fn hook_does_not_check_again_before_the_interval() {
    let cloud = MockCloud::start(200, r#"{"success":true}"#);
    let sandbox = Sandbox::new(&user_with_auto_upgrade(), OID, &cloud.hook_url());
    let recent = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs()
        - 60;
    std::fs::write(
        sandbox.root.join("data").join("upgrade_state.json"),
        json!({ "last_poll": recent, "last_upgrade": 0 }).to_string(),
    )
    .expect("write upgrade state");

    assert_success(&sandbox.run_installed(&["claude-callback"], &line(&tool_use())));

    let state = sandbox.upgrade_state().expect("upgrade state");
    assert_eq!(state["last_poll"], recent);
}

#[test]
fn hook_does_not_check_when_auto_upgrade_is_off() {
    let cloud = MockCloud::start(200, r#"{"success":true}"#);
    let sandbox = Sandbox::new(&user(true), OID, &cloud.hook_url());

    assert_success(&sandbox.run_installed(&["claude-callback"], &line(&tool_use())));

    assert!(sandbox.upgrade_state().is_none());
}

#[test]
fn hook_does_not_check_when_auto_upgrade_is_off_in_a_damaged_config() {
    let sandbox = Sandbox::new(&user(true), OID, &unreachable_hook_url());
    let file = sandbox.config_file();
    let config = std::fs::read_to_string(&file).expect("read config");
    std::fs::write(&file, config.trim_end().trim_end_matches('}')).expect("damage config");

    sandbox.run_installed(&["claude-callback"], &line(&tool_use()));

    assert!(sandbox.upgrade_state().is_none());
}

/// Each tool use would start another one.
#[test]
fn hook_does_not_start_an_upgrade_it_cannot_record() {
    let cloud = MockCloud::start(200, r#"{"success":true}"#);
    let sandbox = Sandbox::new(&user_with_auto_upgrade(), OID, &cloud.hook_url());
    let state = sandbox.root.join("data").join("upgrade_state.json");
    std::fs::create_dir(&state).expect("prevent writing the state");

    assert_success(&sandbox.run_installed(&["claude-callback"], &line(&tool_use())));

    let files = std::fs::read_dir(&sandbox.bin).expect("read bin dir");
    assert_eq!(files.count(), 1, "a copy to upgrade from was made");
}

/// The check could start an upgrade that gets in the way of the one asked for.
#[test]
fn upgrade_command_is_not_followed_by_the_automatic_check() {
    let releases = MockCloud::start(404, "");
    let mut sandbox = Sandbox::new(&user_with_auto_upgrade(), OID, &unreachable_hook_url());
    sandbox.releases = releases.releases_url();

    assert_success(&sandbox.run_installed(&["upgrade"], ""));
    releases.wait_for_request();

    let last_poll = sandbox
        .upgrade_state()
        .and_then(|state| state["last_poll"].as_u64());
    assert_eq!(last_poll.unwrap_or_default(), 0);
}

/// The system may tell the running binary its path without the links in it.
#[cfg(unix)]
#[test]
fn installation_reached_through_a_link_is_kept_up_to_date() {
    let cloud = MockCloud::start(200, r#"{"success":true}"#);
    let mut sandbox = Sandbox::new(&user_with_auto_upgrade(), OID, &cloud.hook_url());
    let releases = MockCloud::start(404, "");
    sandbox.releases = releases.releases_url();
    sandbox.bin = sandbox.root.join("link");
    std::os::unix::fs::symlink(sandbox.root.join("bin"), &sandbox.bin).expect("create link");

    assert_success(&sandbox.run_installed(&["claude-callback"], &line(&tool_use())));
    releases.wait_for_request();
    assert!(sandbox.upgrade_state().is_some());
    let updated = std::fs::read_dir(sandbox.root.join("data"))
        .expect("read data dir")
        .flatten()
        .any(|entry| {
            let name = entry.file_name();
            name.to_string_lossy().starts_with("hooks_version")
        });
    assert!(updated);

    // Installing from there again must not remove the binary
    let out = sandbox.run_installed(&["install", "--providers", "codex"], "");
    assert_success(&out);
    assert!(sandbox.installed_binary().exists());
}

// ---- integrations installed by an earlier version ----

#[test]
fn first_hook_of_a_new_version_updates_the_installed_integrations() {
    let cloud = MockCloud::start(200, r#"{"success":true}"#);
    let sandbox = Sandbox::new(&user(true), OID, &cloud.hook_url());
    let hooks = sandbox.codex.join("hooks.json");
    sandbox.add_old_codex_integration();

    // A binary that is not the installed one leaves the tools alone.
    assert_success(&sandbox.run(&["claude-callback"], &line(&tool_use())));
    assert!(!hooks.exists());

    let out = sandbox.run_installed(&["claude-callback"], &line(&tool_use()));
    assert_success(&out);
    assert_eq!(stdout(&out), "");
    assert!(hooks.exists());

    // Once per version: what the user removes afterwards stays removed.
    std::fs::remove_file(&hooks).expect("remove hooks");
    assert_success(&sandbox.run_installed(&["claude-callback"], &line(&tool_use())));
    assert!(!hooks.exists());
}

#[test]
fn update_by_a_hook_is_told_by_the_next_command() {
    let cloud = MockCloud::start(200, r#"{"success":true}"#);
    let sandbox = Sandbox::new(&user(true), OID, &cloud.hook_url());
    sandbox.add_old_codex_integration();

    let out = sandbox.run_installed(&["claude-callback"], &line(&tool_use()));
    assert!(!stderr(&out).contains("Codex"), "{}", stderr(&out));

    let out = sandbox.run_installed(&["list"], "");
    assert!(
        stderr(&out).contains("`/hooks` in Codex"),
        "{}",
        stderr(&out)
    );

    let out = sandbox.run_installed(&["list"], "");
    assert!(!stderr(&out).contains("Codex"), "{}", stderr(&out));
}

/// `CODEX_HOME` may only be set in the shell that Codex is started from.
#[test]
fn integration_in_another_place_is_updated_too() {
    let cloud = MockCloud::start(200, r#"{"success":true}"#);
    let mut sandbox = Sandbox::new(&user(true), OID, &cloud.hook_url());
    assert_success(&sandbox.run_installed(&["claude-callback"], &line(&tool_use())));

    sandbox.codex = sandbox.root.join("codex");
    sandbox.add_old_codex_integration();
    assert_success(&sandbox.run_installed(&["claude-callback"], &line(&tool_use())));

    assert!(sandbox.codex.join("hooks.json").exists());
}
