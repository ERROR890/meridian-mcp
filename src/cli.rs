// SPDX-License-Identifier: GPL-3.0-only
//! The three tools and how they run `meridian-cli.exe`.

use serde_json::{json, Value};
use std::ffi::c_void;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Write};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

pub const TOOLS: [&str; 3] = ["run_flight", "get_run_status", "get_parity_report"];

const MAX_CHARS: usize = 200;
const MAX_ANSWER: u64 = 16 * 1024 * 1024;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
const HANDLE_FLAG_INHERIT: u32 = 1;

#[link(name = "kernel32")]
extern "system" {
    fn SetHandleInformation(handle: *mut c_void, mask: u32, flags: u32) -> i32;
}

/// Keeps the pipes to the client out of the programs this server starts. A flight that inherits them
/// holds them open, and the client then waits for the end of the flight instead of the server.
pub fn keep_own_pipes() {
    for handle in [io::stdin().as_raw_handle(), io::stdout().as_raw_handle(), io::stderr().as_raw_handle()] {
        // SAFETY: these are the standard handles of this process. A missing one only makes the call fail.
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
    }
}

/// What `tools/list` shows.
pub fn tools() -> Value {
    let text = |about: &str| json!({"type": "string", "minLength": 1, "maxLength": MAX_CHARS, "description": about});
    let read_only = json!({"readOnlyHint": true, "openWorldHint": false});
    json!([
        {
            "name": TOOLS[0],
            "title": "Start a benchmark flight",
            "description": "Starts a benchmark flight in Meridian. This starts a game on this PC, loads the PC fully and \
    takes 20 minutes or more, so call it only when the user wants a flight now. It returns when the flight has started \
    (the checks before that can take some minutes), with a run_id. Then call get_run_status with that run_id, not more \
    often than about once a minute. Error mcp_disabled: the user has to allow flights in Meridian first.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "build": text("Slug or name of the build in Meridian. The error unknown_build lists the builds."),
                    "console": {"type": "string", "enum": ["series-s", "series-x"], "default": "series-s",
                        "description": "The console whose settings the flight uses."},
                },
                "required": ["build"],
                "additionalProperties": false,
            },
            // Destructive: Meridian clears the shader cache of the build first.
            "annotations": {"readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": false},
        },
        {
            "name": TOOLS[1],
            "title": "Read the state of a run",
            "description": "Reads the state of a Meridian run: idle, running, completed, failed, cancelled or interrupted, \
    with phase, progress and live FPS, and the result once it has ended. Without run_id it is about the active run and shows \
    no result. During a flight call it about once a minute at most.",
            "inputSchema": {
                "type": "object",
                "properties": {"run_id": text("The run_id from run_flight. Leave it out for the active run.")},
                "additionalProperties": false,
            },
            "annotations": read_only,
        },
        {
            "name": TOOLS[2],
            "title": "Read the parity report of a flight",
            "description": "Reads the parity report of a finished flight: the check of the game's log, with the gates, the \
    findings and the settings the build refused.",
            "inputSchema": {
                "type": "object",
                "properties": {"run_id": text("The run_id from run_flight.")},
                "required": ["run_id"],
                "additionalProperties": false,
            },
            "annotations": read_only,
        },
    ])
}

/// An error of this server, in the same form as those of `meridian-cli`.
fn failure(code: &str, message: &str) -> Value {
    json!({"schema": 1, "error": {"code": code, "message": message}})
}

/// A text argument that is safe to pass on: `meridian-cli` cannot take it for an option.
fn text(arguments: &Value, name: &str) -> Result<Option<String>, String> {
    match &arguments[name] {
        Value::Null => Ok(None),
        Value::String(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() || trimmed.starts_with('-') || value.chars().any(char::is_control) {
                return Err(format!("{name} must not be empty, start with - or contain control characters."));
            }
            if value.chars().count() > MAX_CHARS {
                return Err(format!("{name} must not be longer than {MAX_CHARS} characters."));
            }
            Ok(Some(trimmed.to_string()))
        }
        _ => Err(format!("{name} must be a string.")),
    }
}

/// The command line for a tool call.
fn command_line(tool: &str, arguments: &Value) -> Result<Vec<String>, String> {
    let known: &[&str] = if tool == TOOLS[0] { &["build", "console"] } else { &["run_id"] };
    if arguments.as_object().is_some_and(|given| given.keys().any(|key| !known.contains(&key.as_str()))) {
        return Err(format!("Unknown argument. {tool} takes only: {}.", known.join(", ")));
    }
    let mut line: Vec<String> = Vec::new();
    if tool == TOOLS[0] {
        let build = text(arguments, "build")?.ok_or("build is missing.")?;
        let console = text(arguments, "console")?.unwrap_or("series-s".into());
        if !["series-s", "series-x"].contains(&console.as_str()) {
            return Err("console must be series-s or series-x.".into());
        }
        // Always --mcp: with it Meridian asks its setting whether an AI assistant may start flights.
        line.extend(["flight", "run", "--mcp", "--build", &build, "--console", &console].map(String::from));
    } else {
        let run_id = text(arguments, "run_id")?;
        if tool == TOOLS[2] && run_id.is_none() {
            return Err("run_id is missing.".into());
        }
        line.push(if tool == TOOLS[1] { "status" } else { "parity" }.into());
        line.extend(run_id.into_iter().flat_map(|id| ["--run-id".into(), id]));
    }
    line.push("--json".into());
    Ok(line)
}

/// A time limit. Only debug builds let the tests make it shorter.
fn limit(_variable: &str, seconds: u64) -> Duration {
    #[cfg(debug_assertions)]
    if let Some(millis) = std::env::var(_variable).ok().and_then(|value| value.parse().ok()) {
        return Duration::from_millis(millis);
    }
    Duration::from_secs(seconds)
}

pub struct Cli {
    path: PathBuf,
    start_limit: Duration,
    read_limit: Duration,
}

impl Cli {
    pub fn new(path: PathBuf) -> Self {
        let start_limit = limit("MERIDIAN_MCP_TEST_START_MS", 5 * 60);
        Self { path, start_limit, read_limit: limit("MERIDIAN_MCP_TEST_READ_MS", 30) }
    }

    /// The answer to a tool call. One with `error` is a failure.
    pub fn call(&self, tool: &str, arguments: &Value) -> Value {
        let line = match command_line(tool, arguments) {
            Ok(line) => line,
            Err(message) => return failure("invalid_input", &message),
        };
        let mut answer = self.run(&line, tool == TOOLS[0]);
        if answer["error"]["code"] == "mcp_disabled" {
            answer["error"]["hint"] = json!(
                "Only the user can allow this: in Meridian, turn on Settings > Let AI \
assistants start flights. It is off by default. Then try again."
            );
        }
        answer
    }

    /// Runs `meridian-cli` and returns the first line it prints. A flight goes on after that.
    fn run(&self, line: &[String], flight: bool) -> Value {
        let mut command = Command::new(&self.path);
        // Its own console without a window: closing the one of the client, or Ctrl+C there, does not reach a flight.
        command.args(line).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        command.creation_flags(CREATE_NO_WINDOW);
        let mut started = Err(ErrorKind::PermissionDenied.into());
        if flight {
            // A client can put this server in a job that ends with it. The flight leaves the job if it may.
            started = command.creation_flags(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB).spawn();
        }
        if started.as_ref().is_err_and(|err| err.kind() == ErrorKind::PermissionDenied) {
            started = command.creation_flags(CREATE_NO_WINDOW).spawn();
            if flight && started.is_ok() {
                let _ = writeln!(io::stderr(), "The client does not let the flight outlive it: keep the client open.");
            }
        }
        let Ok(mut child) = started else {
            return failure(
                "cli_not_found",
                "meridian-cli.exe was not found or does not start. Put meridian-mcp.exe in the \
folder of Meridian, or start it with --cli and the path of meridian-cli.exe.",
            );
        };
        let mut output = BufReader::new(child.stdout.take().expect("stdout is piped"));
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut first = Vec::new();
            let _ = output.by_ref().take(MAX_ANSWER).read_until(b'\n', &mut first);
            let _ = sender.send(first);
            let _ = io::copy(&mut output, &mut io::sink()); // So that a full pipe never stops the flight.
        });
        let first = receiver.recv_timeout(if flight { self.start_limit } else { self.read_limit });
        if !flight {
            let _ = child.kill(); // It has answered or it hangs.
        }
        let (code, message) = match first.as_deref() {
            Ok([]) => ("no_answer", "meridian-cli ended without an answer."),
            Ok(first) => match serde_json::from_slice::<Value>(first) {
                Ok(answer) if answer.is_object() => return answer,
                _ => ("bad_answer", "meridian-cli gave an answer that cannot be read."),
            },
            Err(RecvTimeoutError::Timeout) => ("timeout", "meridian-cli did not answer in time."),
            Err(RecvTimeoutError::Disconnected) => ("no_answer", "The answer of meridian-cli could not be read."),
        };
        let unknown =
            " It is not known whether the flight has started. Call get_run_status without run_id before you try again.";
        failure(code, &format!("{message}{}", if flight { unknown } else { "" }))
    }
}
