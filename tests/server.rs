// SPDX-License-Identifier: GPL-3.0-only
//! Runs the real server over stdin and stdout against an imitation of `meridian-cli` (tests/fake/cli.rs).

use serde_json::{json, Value};
#[cfg(windows)]
use std::ffi::c_void;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

const SOON: Duration = Duration::from_secs(20);
#[cfg(debug_assertions)]
const SHORT_LIMIT: Duration = Duration::from_millis(1500);

fn server_exe() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_meridian-mcp"))
}

fn fake_exe() -> PathBuf {
    let name = format!("fake-meridian-cli{}", std::env::consts::EXE_SUFFIX);
    let path = server_exe().with_file_name("examples").join(name);
    assert!(path.is_file(), "run plain `cargo test`: it also builds the example fake-meridian-cli");
    path
}

/// The server with its client side, and the folder of the fake programs it starts.
struct Session {
    dir: PathBuf,
    server: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<Value>,
}

impl Session {
    fn new() -> Self {
        Self::with_cli(Some(&fake_exe()), &[])
    }

    fn with_cli(cli: Option<&Path>, variables: &[(&str, String)]) -> Self {
        static NUMBER: AtomicU32 = AtomicU32::new(0);
        let name = format!("{} {}", std::process::id(), NUMBER.fetch_add(1, Ordering::Relaxed));
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        fs::create_dir_all(&dir).unwrap();
        let mut command = match cli {
            Some(cli) => {
                let mut command = Command::new(server_exe());
                command.arg("--cli").arg(cli);
                command
            }
            // As in a release: both programs in one folder.
            None => {
                let suffix = std::env::consts::EXE_SUFFIX;
                let server = dir.join(format!("meridian-mcp{suffix}"));
                let cli = dir.join(format!("meridian-cli{suffix}"));
                fs::copy(server_exe(), &server).unwrap();
                fs::copy(fake_exe(), &cli).unwrap();
                Command::new(server)
            }
        };
        command.env("FAKE_DIR", &dir).envs(variables.iter().cloned());
        let mut server = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("the server starts");
        let stdout = BufReader::new(server.stdout.take().unwrap());
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in stdout.lines() {
                // Anything that is not a protocol message ends up as null here and fails the test.
                let _ = sender.send(serde_json::from_str(&line.unwrap()).unwrap_or(Value::Null));
            }
        });
        Self { dir, stdin: server.stdin.take(), server, lines }
    }

    /// With the handshake done.
    fn ready() -> Self {
        let mut session = Self::new();
        session.handshake("2025-11-25");
        session
    }

    fn handshake(&mut self, version: &str) -> Value {
        let params =
            json!({"protocolVersion": version, "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}});
        let answer = self.ask("initialize", params);
        self.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        answer["result"].clone()
    }

    fn write(&mut self, line: &[u8]) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(line).and_then(|_| stdin.write_all(b"\n")).unwrap();
    }

    fn send(&mut self, message: &Value) {
        self.write(message.to_string().as_bytes());
    }

    fn next(&self) -> Value {
        let message = self.lines.recv_timeout(SOON).expect("an answer");
        assert_eq!(message["jsonrpc"], "2.0", "not a protocol message");
        message
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        self.send(&json!({"jsonrpc": "2.0", "id": method, "method": method, "params": params}));
        let answer = self.next();
        assert_eq!(answer["id"], method);
        answer
    }

    /// Calls a tool and returns `isError` and the answer, which must be there as text and as data.
    fn call(&mut self, tool: &str, arguments: Value) -> (bool, Value) {
        let result = self.ask("tools/call", json!({"name": tool, "arguments": arguments}))["result"].clone();
        let text = result["content"][0]["text"].as_str().expect("text content");
        assert_eq!(serde_json::from_str::<Value>(text).unwrap(), result["structuredContent"]);
        (result["isError"].as_bool().unwrap(), result["structuredContent"].clone())
    }

    /// The error code of a tool call that must fail.
    fn refused(&mut self, tool: &str, arguments: Value) -> String {
        let (is_error, answer) = self.call(tool, arguments);
        assert!(is_error, "{answer}");
        assert!(!answer.to_string().contains(":\\"), "shows a path: {answer}");
        answer["error"]["code"].as_str().unwrap().to_string()
    }

    /// The code of a protocol error.
    fn error_code(&mut self, line: &str) -> i64 {
        self.write(line.as_bytes());
        self.next()["error"]["code"].as_i64().expect("an error")
    }

    fn files(&self, extension: &str) -> Vec<PathBuf> {
        let entries = fs::read_dir(&self.dir).unwrap().flatten().map(|entry| entry.path());
        entries.filter(|path| path.extension().is_some_and(|found| found == extension)).collect()
    }

    /// The arguments of all fake programs so far.
    fn command_lines(&self) -> Vec<String> {
        self.files("args").iter().map(|path| fs::read_to_string(path).unwrap().replace('\n', " ")).collect()
    }

    /// How many fake programs live. Each keeps its lock file for itself.
    fn alive(&self) -> usize {
        #[cfg(windows)]
        {
            self.files("lock").iter().filter(|path| File::open(path).is_err()).count()
        }
        #[cfg(unix)]
        {
            const LOCK_EX: i32 = 2;
            const LOCK_NB: i32 = 4;
            extern "C" {
                fn flock(fd: i32, operation: i32) -> i32;
            }
            self.files("lock")
                .iter()
                .filter(|path| {
                    let Ok(file) = File::open(path) else { return true };
                    // SAFETY: `file` owns a valid file descriptor for the duration of the call.
                    unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) != 0 }
                })
                .count()
        }
    }

    fn wait_for_alive(&self, count: usize) {
        let start = Instant::now();
        while self.alive() != count {
            assert!(start.elapsed() < SOON, "{} fake programs live, not {count}", self.alive());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Closes stdin and waits until the server has ended and its stdout is closed.
    fn close(&mut self) {
        self.stdin = None;
        assert_eq!(self.lines.recv_timeout(SOON), Err(RecvTimeoutError::Disconnected), "stdout stays open");
        assert!(self.server.wait().unwrap().success());
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
        let _ = fs::write(self.dir.join("stop"), "");
        let start = Instant::now();
        while self.alive() > 0 && start.elapsed() < SOON {
            std::thread::sleep(Duration::from_millis(20));
        }
        let left = self.alive();
        let _ = fs::remove_dir_all(&self.dir);
        if !std::thread::panicking() {
            assert_eq!(left, 0, "fake programs are left");
        }
    }
}

#[test]
fn handshake_agrees_on_a_version() {
    for (wanted, agreed) in [
        ("2025-11-25", "2025-11-25"),
        ("2025-06-18", "2025-06-18"),
        ("2024-11-05", "2025-11-25"),
        ("2099-01-01", "2025-11-25"),
    ] {
        let mut session = Session::new();
        assert_eq!(session.ask("ping", json!({}))["result"], json!({}));
        let result = session.handshake(wanted);
        assert_eq!(result["protocolVersion"], agreed);
        assert_eq!(result["capabilities"], json!({"tools": {}}));
        assert_eq!(result["serverInfo"]["name"], "meridian-mcp");
        assert_eq!(result["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(session.ask("ping", json!({}))["result"], json!({}));
        session.close();
    }
}

#[test]
fn version_without_handshake_works() {
    let mut session = Session::new();
    let meta = |version: &str| json!({"io.modelcontextprotocol/protocolVersion": version, "io.modelcontextprotocol/clientCapabilities": {}});
    let found = session.ask("server/discover", json!({"_meta": meta("2026-07-28")}))["result"].clone();
    assert_eq!(found["supportedVersions"], json!(["2026-07-28"]));
    assert_eq!(found["capabilities"], json!({"tools": {}}));
    let listed = session.ask("tools/list", json!({"_meta": meta("2026-07-28")}))["result"].clone();
    assert_eq!(listed["tools"].as_array().unwrap().len(), 4);
    for result in [&found, &listed] {
        assert_eq!(result["resultType"], "complete");
        assert!(result["ttlMs"].is_u64() && result["cacheScope"] == "public");
        assert_eq!(result["_meta"]["io.modelcontextprotocol/serverInfo"]["name"], "meridian-mcp");
    }
    let called =
        session.ask("tools/call", json!({"_meta": meta("2026-07-28"), "name": "get_run_status"}))["result"].clone();
    assert_eq!((&called["resultType"], &called["isError"]), (&json!("complete"), &json!(false)));
    assert_eq!(called["structuredContent"]["state"], "idle");

    let refused = session.ask("tools/list", json!({"_meta": meta("1900-01-01")}))["error"].clone();
    assert_eq!(refused["code"], -32022);
    assert_eq!(refused["data"], json!({"supported": ["2026-07-28"], "requested": "1900-01-01"}));
    assert_eq!(session.ask("ping", json!({"_meta": meta("2026-07-28")}))["error"]["code"], -32601);
    let incomplete = json!({"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}});
    assert_eq!(session.ask("tools/list", incomplete)["error"]["code"], -32602);
    // Neither a handshake nor a version.
    assert_eq!(session.ask("tools/list", json!({}))["error"]["code"], -32602);
}

#[test]
fn tools_are_described() {
    let mut session = Session::ready();
    let tools = session.ask("tools/list", json!({}))["result"]["tools"].clone();
    let names: Vec<_> = tools.as_array().unwrap().iter().map(|tool| tool["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["run_flight", "run_kit", "get_run_status", "get_parity_report"]);
    let about = tools[0]["description"].as_str().unwrap();
    for part in ["starts a game on this PC", "20 minutes or more", "get_run_status", "run_id", "once a minute"] {
        assert!(about.contains(part), "{part}");
    }
    let about = tools[1]["description"].as_str().unwrap();
    for part in ["starts a game on this PC", "take hours", "results ZIP", "get_run_status", "run_id", "both"] {
        assert!(about.contains(part), "{part}");
    }
    for tool in [&tools[0], &tools[1]] {
        assert_eq!(tool["inputSchema"]["required"], json!(["build"]));
        assert_eq!(tool["annotations"]["readOnlyHint"], false);
    }
    assert_eq!(tools[2]["inputSchema"].get("required"), None);
    assert_eq!(tools[3]["inputSchema"]["required"], json!(["run_id"]));
    for tool in [&tools[2], &tools[3]] {
        assert_eq!(tool["annotations"]["readOnlyHint"], true);
    }
}

#[test]
fn flight_starts_and_outlives_the_server() {
    let mut session = Session::ready();
    assert_eq!(session.call("get_run_status", json!({})), (false, json!({"schema": 1, "state": "idle"})));
    let (is_error, started) = session.call("run_flight", json!({"build": "my build", "console": "series-x"}));
    assert!(!is_error);
    assert_eq!((&started["run_id"], &started["state"]), (&json!("run-1"), &json!("running")));
    assert_eq!((&started["build"]["name"], &started["console"]), (&json!("Gr\u{fc}n"), &json!("series-x")));
    session.wait_for_alive(1);

    for arguments in [json!({"run_id": "run-1"}), json!({}), json!({"run_id": null})] {
        let (is_error, status) = session.call("get_run_status", arguments);
        assert_eq!((is_error, &status["state"]), (false, &json!("running")));
    }
    session.close();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(session.alive(), 1, "the flight must go on");
}

#[test]
fn flight_always_says_that_an_assistant_asks() {
    let mut session = Session::ready();
    session.call("run_flight", json!({"build": "a"}));
    session.call("run_flight", json!({"build": "b \"c\" & d", "console": "series-x"}));
    session.refused("run_flight", json!({"build": "mcp-off"}));
    let mut lines = session.command_lines();
    lines.sort();
    assert_eq!(
        lines,
        [
            "flight run --mcp --build a --console series-s --json",
            "flight run --mcp --build b \"c\" & d --console series-x --json",
            "flight run --mcp --build mcp-off --console series-s --json",
        ]
    );
}

#[test]
fn a_kit_run_starts_like_a_flight() {
    let mut session = Session::ready();
    let (is_error, started) = session.call("run_kit", json!({"build": "a"}));
    assert_eq!((is_error, &started["run_id"], &started["console"]), (false, &json!("run-1"), &json!("both")));
    session.wait_for_alive(1);
    session.refused("run_kit", json!({"build": "mcp-off"}));
    assert_eq!(session.refused("run_kit", json!({"build": "a", "hours": 2})), "invalid_input");
    assert_eq!(session.refused("run_kit", json!({"build": "a", "console": "ps5"})), "invalid_input");
    assert_eq!(session.refused("run_flight", json!({"build": "a", "console": "both"})), "invalid_input");
    let (_, answer) = session.call("run_kit", json!({"build": "old-meridian", "console": "series-x"}));
    assert!(answer["error"]["hint"].as_str().unwrap().contains("too old"));
    let mut lines = session.command_lines();
    lines.sort();
    assert_eq!(
        lines,
        [
            "kit run --mcp --build a --console both --json",
            "kit run --mcp --build mcp-off --console both --json",
            "kit run --mcp --build old-meridian --console series-x --json",
        ]
    );
    session.close();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(session.alive(), 1, "the run must go on");
}

#[test]
fn refusals_of_meridian_are_tool_errors() {
    let mut session = Session::ready();
    let (is_error, answer) = session.call("run_flight", json!({"build": "mcp-off"}));
    assert!(is_error);
    assert_eq!(answer["error"]["code"], "mcp_disabled");
    assert!(answer["error"]["hint"].as_str().unwrap().contains("Settings > Let AI assistants start runs"));
    let (is_error, answer) = session.call("run_flight", json!({"build": "busy"}));
    assert_eq!((is_error, &answer["error"]["active"]["run_id"]), (true, &json!("run-0")));
    let (is_error, answer) = session.call("run_flight", json!({"build": "other"}));
    assert_eq!((is_error, &answer["error"]["available"][0]["slug"]), (true, &json!("fly")));
    assert_eq!(session.refused("get_parity_report", json!({"run_id": "no-report"})), "no_report");
    assert_eq!(session.refused("get_run_status", json!({"run_id": "gone"})), "unknown_run");
}

#[test]
fn reads_reports_and_failed_flights() {
    let mut session = Session::ready();
    let (is_error, report) = session.call("get_parity_report", json!({"run_id": "run-1"}));
    assert_eq!((is_error, &report["overall"]), (false, &json!("PASS")));
    // The call worked. That the flight failed is its answer.
    let (is_error, status) = session.call("get_run_status", json!({"run_id": " run-failed "}));
    assert_eq!((is_error, &status["state"]), (false, &json!("failed")));
    let mut lines = session.command_lines();
    lines.sort();
    assert_eq!(lines, ["parity --run-id run-1 --json", "status --run-id run-failed --json"]);
}

#[test]
fn unusable_answers_are_tool_errors() {
    let mut session = Session::ready();
    for (build, code) in [("broken", "bad_answer"), ("silent", "no_answer")] {
        let (is_error, answer) = session.call("run_flight", json!({"build": build}));
        assert_eq!((is_error, &answer["error"]["code"]), (true, &json!(code)));
        assert!(!answer.to_string().contains("private"), "{answer}");
        assert!(answer["error"]["message"].as_str().unwrap().contains("get_run_status"));
    }
    assert_eq!(session.refused("get_run_status", json!({"run_id": "list"})), "bad_answer");

    let missing = session.dir.join(format!("nothing{}", std::env::consts::EXE_SUFFIX));
    let mut session = Session::with_cli(Some(&missing), &[]);
    session.handshake("2025-11-25");
    assert_eq!(session.refused("run_flight", json!({"build": "a"})), "cli_not_found");
    assert_eq!(session.refused("get_run_status", json!({})), "cli_not_found");
}

/// Release builds have fixed time limits, too long for a test.
#[cfg(debug_assertions)]
#[test]
fn time_limits() {
    let short = SHORT_LIMIT.as_millis().to_string();
    let variables = [("MERIDIAN_MCP_TEST_READ_MS", short.clone()), ("MERIDIAN_MCP_TEST_START_MS", short)];
    let mut session = Session::with_cli(Some(&fake_exe()), &variables);
    session.handshake("2025-11-25");
    // Others get their answer while a call waits.
    let start = Instant::now();
    let params = json!({"name": "get_run_status", "arguments": {"run_id": "hang"}});
    session.send(&json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": params}));
    session.ask("ping", json!({}));
    assert!(start.elapsed() < SHORT_LIMIT);
    let answer = session.next();
    assert_eq!((&answer["id"], &answer["result"]["isError"]), (&json!(7), &json!(true)));
    assert_eq!(answer["result"]["structuredContent"]["error"]["code"], "timeout");
    session.wait_for_alive(0);

    // A cancelled call gets no answer.
    session.send(&json!({"jsonrpc": "2.0", "id": 8, "method": "tools/call", "params": params}));
    session.send(&json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 8}}));
    assert_eq!(session.lines.recv_timeout(SHORT_LIMIT * 2), Err(RecvTimeoutError::Timeout));

    let (is_error, answer) = session.call("run_flight", json!({"build": "slow"}));
    assert_eq!((is_error, &answer["error"]["code"]), (true, &json!("timeout")));
    let message = answer["error"]["message"].as_str().unwrap();
    assert!(message.contains("not known") && message.contains("get_run_status"), "{message}");
    session.wait_for_alive(1); // Not killed.
}

#[test]
fn bad_arguments_never_reach_meridian() {
    let mut session = Session::ready();
    let long = "x".repeat(201);
    for value in
        [json!(""), json!("  "), json!("--mcp"), json!(" -x"), json!("a\nb"), json!("a\u{0}"), json!(long), json!(5)]
    {
        assert_eq!(session.refused("run_flight", json!({"build": value})), "invalid_input", "{value}");
        assert_eq!(session.refused("get_run_status", json!({"run_id": value})), "invalid_input", "{value}");
        assert_eq!(session.refused("get_parity_report", json!({"run_id": value})), "invalid_input", "{value}");
    }
    assert_eq!(session.refused("run_flight", json!({})), "invalid_input");
    assert_eq!(session.refused("run_flight", json!({"build": "a", "console": "ps5"})), "invalid_input");
    assert_eq!(session.refused("run_flight", json!({"build": "a", "mcp": false})), "invalid_input");
    assert_eq!(session.refused("get_parity_report", json!({})), "invalid_input");
    assert!(session.command_lines().is_empty());
    // Exactly as long as allowed, counted in characters and not in bytes.
    assert_eq!(session.refused("get_run_status", json!({"run_id": "\u{fc}".repeat(200)})), "unknown_run");
}

#[test]
fn a_byte_order_mark_before_the_first_message_is_ignored() {
    let request =
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25"}});
    let marked = format!("\u{feff}{request}");
    let mut session = Session::new();
    session.write(marked.as_bytes());
    assert_eq!(session.next()["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(session.error_code(&marked), -32700, "only at the start");
}

#[test]
fn protocol_errors() {
    let mut session = Session::ready();
    assert_eq!(session.error_code("{not json"), -32700);
    session.write(b"\"\xff\"");
    let answer = session.next();
    assert_eq!((&answer["error"]["code"], answer.get("id")), (&json!(-32700), None));
    for line in [
        "[]",
        r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#,
        "1",
        r#"{"id":1,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":1}"#,
        r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#,
        r#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#,
    ] {
        assert_eq!(session.error_code(line), -32600, "{line}");
    }
    assert_eq!(session.ask("resources/list", json!({}))["error"]["code"], -32601);
    for params in [
        json!([]),
        json!({}),
        json!({"name": 5}),
        json!({"name": "fly"}),
        json!({"name": "get_run_status", "arguments": []}),
    ] {
        assert_eq!(session.ask("tools/call", params.clone())["error"]["code"], -32602, "{params}");
    }
    assert_eq!(session.ask("initialize", json!({}))["error"]["code"], -32602);
    // Notifications, answers and empty lines get nothing back. The next answer is that of the ping.
    session.write(b"");
    session.write(b"\r");
    session.send(&json!({"jsonrpc": "2.0", "method": "notifications/unknown"}));
    session.send(&json!({"jsonrpc": "2.0", "method": "tools/call", "params": {"name": "run_flight", "arguments": {"build": "a"}}}));
    session.send(&json!({"jsonrpc": "2.0", "id": 3, "result": {}}));
    session.ask("ping", json!({}));
    assert!(session.command_lines().is_empty());
    session.close();
}

#[test]
fn finds_the_program_in_its_own_folder() {
    let mut session = Session::with_cli(None, &[]);
    session.handshake("2025-06-18");
    assert_eq!(session.call("get_run_status", json!({})).1["state"], "idle");
    session.close();
}

#[test]
fn wrong_start_options_are_refused() {
    for args in [&["--cli"][..], &["--mcp-anyway"], &["--cli", "script.bat"], &["--cli", "a.exe", "b"]] {
        let output = Command::new(server_exe()).args(args).stdin(Stdio::null()).output().unwrap();
        assert_eq!((output.status.code(), output.stdout.len()), (Some(2), 0), "{args:?}");
        assert!(String::from_utf8(output.stderr).unwrap().starts_with("Usage:"));
    }
}

#[test]
fn last_answers_come_after_stdin_closes() {
    let mut session = Session::ready();
    let params = json!({"name": "get_run_status", "arguments": {}});
    session.send(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params}));
    session.stdin = None;
    assert_eq!(session.next()["result"]["structuredContent"]["state"], "idle");
    session.close();
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> *mut c_void;
    fn SetInformationJobObject(job: *mut c_void, class: i32, information: *const c_void, length: u32) -> i32;
    fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
    fn CloseHandle(handle: *mut c_void) -> i32;
}

/// Some clients put the server in a job that ends all programs in it.
#[cfg(windows)]
#[test]
fn flight_leaves_a_job_that_ends_with_the_client() {
    const EXTENDED_LIMITS: i32 = 9;
    const BREAKAWAY_OK: u64 = 0x800;
    const KILL_ON_CLOSE: u64 = 0x2000;
    for (flags, survives) in [(KILL_ON_CLOSE | BREAKAWAY_OK, 1), (KILL_ON_CLOSE, 0)] {
        let mut session = Session::new();
        // JOBOBJECT_EXTENDED_LIMIT_INFORMATION on 64 bit: 144 bytes, the flags at byte 16.
        let mut limits = [0u64; 18];
        limits[2] = flags;
        // SAFETY: plain calls with valid handles and a buffer of the size the system expects.
        let job = unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            assert_ne!(SetInformationJobObject(job, EXTENDED_LIMITS, limits.as_ptr().cast(), 144), 0);
            assert_ne!(AssignProcessToJobObject(job, session.server.as_raw_handle()), 0);
            job
        };
        session.handshake("2025-11-25");
        // It also starts when it may not leave the job.
        assert_eq!(session.call("run_flight", json!({"build": "a"})).1["state"], "running");
        session.wait_for_alive(1);
        unsafe { CloseHandle(job) };
        session.server.wait().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(session.alive(), survives);
    }
}
