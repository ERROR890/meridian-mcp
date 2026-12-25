// SPDX-License-Identifier: GPL-3.0-only
//! The four tools and how they run `meridian-cli`.

use serde_json::{json, Value};
#[cfg(windows)]
use std::ffi::c_void;
use std::io::{self, BufRead, BufReader, Read};
#[cfg(windows)]
use std::io::{ErrorKind, Write};
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::Duration;

const RUN_FLIGHT: &str = "run_flight";
const RUN_KIT: &str = "run_kit";
const GET_STATUS: &str = "get_run_status";
const GET_REPORT: &str = "get_parity_report";
pub const TOOLS: [&str; 4] = [RUN_FLIGHT, RUN_KIT, GET_STATUS, GET_REPORT];

const MAX_CHARS: usize = 200;
const MAX_ANSWER: u64 = 16 * 1024 * 1024;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
#[cfg(windows)]
const HANDLE_FLAG_INHERIT: u32 = 1;

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn SetHandleInformation(handle: *mut c_void, mask: u32, flags: u32) -> i32;
}

/// Keeps the pipes to the client out of the programs this server starts. A run that inherits them
/// holds them open, and the client then waits for the end of the run instead of the server.
#[cfg(windows)]
pub fn keep_own_pipes() {
    for handle in [io::stdin().as_raw_handle(), io::stdout().as_raw_handle(), io::stderr().as_raw_handle()] {
        // SAFETY: these are the standard handles of this process. A missing one only makes the call fail.
        unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
    }
}

/// On Unix, `Command::spawn` sets `FD_CLOEXEC` and replaces stdio with piped/null handles,
/// so child processes do not inherit the server's client pipes.
#[cfg(not(windows))]
pub fn keep_own_pipes() {}

/// What `tools/list` shows.
pub fn tools() -> Value {
    let text = |about: &str| json!({"type": "string", "minLength": 1, "maxLength": MAX_CHARS, "description": about});
    let read_only = json!({"readOnlyHint": true, "openWorldHint": false});
    let flight_input = json!({
        "type": "object",
        "properties": {
            "build": text("Slug or name of the build in Meridian. The error unknown_build lists the builds."),
            "console": {"type": "string", "enum": ["series-s", "series-x"], "default": "series-s",
                "description": "The console whose settings the flight uses."},
        },
        "required": ["build"],
        "additionalProperties": false,
    });
    let kit_input = json!({
        "type": "object",
        "properties": {
            "build": text("Slug or name of the build in Meridian. The error unknown_build lists the builds."),
            "console": {"type": "string", "enum": ["both", "series-s", "series-x"], "default": "both",
                "description": "Which console profiles to run. Default is both (Series S and Series X together, matching the app)."},
        },
        "required": ["build"],
        "additionalProperties": false,
    });
    // Destructive: a flight clears the shader cache of the build, and a kit run replaces the last ZIP of the build.
    let starts =
        json!({"readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": false});
    json!([
        {
            "name": RUN_FLIGHT,
            "title": "Start a benchmark flight",
            "description": "Starts a benchmark flight in Meridian. This starts a game on this PC, loads the PC fully and \
    takes 20 minutes or more, so call it only when the user wants a flight now. It leaves no results ZIP of the Activity \
    Kit: that is run_kit. It returns when the flight has started (the checks before that can take some minutes), with a \
    run_id. Then call get_run_status with that run_id, not more often than about once a minute. Error mcp_disabled: the user has to allow runs in Meridian first.",
            "inputSchema": flight_input,
            "annotations": starts,
        },
        {
            "name": RUN_KIT,
            "title": "Start an Activity Kit run",
            "description": "Starts the whole Activity Kit in Meridian for one build — both Series S and Series X together by default, \
    or one console. On Windows it automatically elevates when started from a non-admin shell so frame times, NVIDIA, RTSS \
    and Process Lasso settings apply. It ends with results ZIPs. This starts a game on this PC several times, loads the PC \
    fully and can take hours, and nobody can use the PC meanwhile, so call it only when the user asks for a kit run or a \
    results ZIP now. For a short check use run_flight. It closes benchmark games that are open, and replaces the ZIP of the \
    last kit run of this build. It returns when the run has started, with a run_id. Then call get_run_status with that \
    run_id every few minutes at most. Error mcp_disabled: the user has to allow runs in Meridian first.",
            "inputSchema": kit_input,
            "annotations": starts,
        },
        {
            "name": GET_STATUS,
            "title": "Read the state of a run",
            "description": "Reads the state of a Meridian run: idle, running, completed, failed, cancelled or interrupted, \
    with phase, progress and live FPS, and the result once it has ended. Without run_id it is about the active run and shows \
    no result. The result of a kit run has the name of its ZIP. Call it about once a minute at most.",
            "inputSchema": {
                "type": "object",
                "properties": {"run_id": text("The run_id from run_flight or run_kit. Leave it out for the active run.")},
                "additionalProperties": false,
            },
            "annotations": read_only,
        },
        {
            "name": GET_REPORT,
            "title": "Read the parity report of a run",
            "description": "Reads the parity report of a finished flight or kit run: the check of the game's log, with the gates, the \
    findings and the settings the build refused.",
            "inputSchema": {
                "type": "object",
                "properties": {"run_id": text("The run_id from run_flight or run_kit.")},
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

/// If the tool starts a run that goes on after the answer.
fn starts_run(tool: &str) -> bool {
    tool == RUN_FLIGHT || tool == RUN_KIT
}

/// The command line for a tool call.
fn command_line(tool: &str, arguments: &Value) -> Result<Vec<String>, String> {
    let starts = starts_run(tool);
    let known: &[&str] = if starts { &["build", "console"] } else { &["run_id"] };
    if arguments.as_object().is_some_and(|given| given.keys().any(|key| !known.contains(&key.as_str()))) {
        return Err(format!("Unknown argument. {tool} takes only: {}.", known.join(", ")));
    }
    let mut line: Vec<String> = Vec::new();
    if starts {
        let build = text(arguments, "build")?.ok_or("build is missing.")?;
        let is_kit = tool == RUN_KIT;
        let console = text(arguments, "console")?.unwrap_or_else(|| if is_kit { "both".into() } else { "series-s".into() });
        let allowed: &[&str] = if is_kit { &["both", "series-s", "series-x"] } else { &["series-s", "series-x"] };
        if !allowed.contains(&console.as_str()) {
            return Err(if is_kit {
                "console must be both, series-s or series-x.".into()
            } else {
                "console must be series-s or series-x.".into()
            });
        }
        // Always --mcp: with it Meridian asks its setting whether an AI assistant may start runs.
        let kind = if is_kit { "kit" } else { "flight" };
        line.extend([kind, "run", "--mcp", "--build", &build, "--console", &console].map(String::from));
    } else {
        let run_id = text(arguments, "run_id")?;
        if tool == GET_REPORT && run_id.is_none() {
            return Err("run_id is missing.".into());
        }
        line.push(if tool == GET_STATUS { "status" } else { "parity" }.into());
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
        let mut answer = self.run(&line, starts_run(tool));
        if answer["error"]["code"] == "mcp_disabled" {
            answer["error"]["hint"] = json!(
                "Only the user can allow this: in Meridian, turn on Settings > Let AI \
assistants start runs (Meridian 0.3.0 calls it Let AI assistants start flights). It is off by default. Then try again."
            );
        }
        if tool == RUN_KIT && answer["error"]["code"] == "invalid_input" {
            answer["error"]["hint"] = json!("This Meridian may be too old: kit runs need a version after 0.3.0.");
        }
        answer
    }

    /// Runs `meridian-cli` and returns the first line it prints. A started run goes on after that.
    fn run(&self, line: &[String], starts: bool) -> Value {
        let mut command = Command::new(&self.path);
        command.args(line).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        #[cfg(windows)]
        let started = {
            // Its own console without a window: closing the one of the client, or Ctrl+C there, does not reach a run.
            command.creation_flags(CREATE_NO_WINDOW);
            let mut started = Err(ErrorKind::PermissionDenied.into());
            if starts {
                // A client can put this server in a job that ends with it. The run leaves the job if it may.
                started = command.creation_flags(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB).spawn();
            }
            if started.as_ref().is_err_and(|err| err.kind() == ErrorKind::PermissionDenied) {
                started = command.creation_flags(CREATE_NO_WINDOW).spawn();
                if starts && started.is_ok() {
                    let _ = writeln!(io::stderr(), "The client does not let the run outlive it: keep the client open.");
                }
            }
            started
        };
        #[cfg(not(windows))]
        let started = command.spawn();
        let Ok(mut child) = started else {
            #[cfg(windows)]
            const CLI_NOT_FOUND: &str = "meridian-cli.exe was not found or does not start. Put meridian-mcp.exe in the \
folder of Meridian, or start it with --cli and the path of meridian-cli.exe.";
            #[cfg(not(windows))]
            const CLI_NOT_FOUND: &str = "meridian-cli was not found or does not start. Put meridian-mcp in the \
folder of Meridian, or start it with --cli and the path of meridian-cli.";
            return failure("cli_not_found", CLI_NOT_FOUND);
        };
        let mut output = BufReader::new(child.stdout.take().expect("stdout is piped"));
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let mut first = Vec::new();
            let _ = output.by_ref().take(MAX_ANSWER).read_until(b'\n', &mut first);
            let _ = sender.send(first);
            let _ = io::copy(&mut output, &mut io::sink()); // So that a full pipe never stops the run.
        });
        let first = receiver.recv_timeout(if starts { self.start_limit } else { self.read_limit });
        if !starts {
            let _ = child.kill(); // It has answered or it hangs.
            let _ = child.wait();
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
            " It is not known whether the run has started. Call get_run_status without run_id before you try again.";
        failure(code, &format!("{message}{}", if starts { unknown } else { "" }))
    }
}
