// SPDX-License-Identifier: GPL-3.0-only
//! `meridian-mcp`: an MCP server over stdio that starts and reads Meridian flights and kit runs.
//! All it does is run `meridian-cli.exe` and pass on its answers. stdout carries only protocol messages.

mod cli;

use cli::Cli;
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The protocol version without a handshake: each request names it in `_meta`.
const MODERN: &str = "2026-07-28";
/// The versions that start with `initialize`, newest first.
const LEGACY: [&str; 2] = ["2025-11-25", "2025-06-18"];
const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_SERVER: &str = "io.modelcontextprotocol/serverInfo";

const PARSE_ERROR: i32 = -32700;
const INVALID_REQUEST: i32 = -32600;
const METHOD_NOT_FOUND: i32 = -32601;
const INVALID_PARAMS: i32 = -32602;
const UNSUPPORTED_VERSION: i32 = -32022;

const INSTRUCTIONS: &str =
    "Starts and reads benchmark runs of Meridian on this PC. run_flight flies one Freecam route and takes 20 minutes \
or more. run_kit does the whole Activity Kit, leaves a results ZIP and can take hours. Both start a game and load the \
PC fully: start one only when the user wants that kind of run, then call get_run_status about once a minute at most. \
Runs only start when the user has turned on Settings > Let AI assistants start runs in Meridian.";

/// How long open calls may still answer after the client closed stdin. The first start of a program can take
/// seconds, because Windows scans it.
const LAST_ANSWERS: Duration = Duration::from_secs(10);

/// The `error` of a JSON-RPC answer.
fn error(code: i32, message: &str) -> Value {
    json!({"code": code, "message": message})
}

struct Server {
    cli: Cli,
    /// Ids of the tool calls that still run. A cancelled call leaves the list and gets no answer.
    calls: Mutex<Vec<Value>>,
}

impl Server {
    /// Writes one message. A client that is gone is no reason to panic: stdin ends soon.
    fn send(&self, id: Option<&Value>, answer: Result<Value, Value>) {
        let mut message = match answer {
            Ok(result) => json!({"jsonrpc": "2.0", "result": result}),
            Err(error) => json!({"jsonrpc": "2.0", "error": error}),
        };
        // MCP leaves the id out when it could not be read. It does not allow null.
        if let Some(id) = id {
            message["id"] = id.clone();
        }
        let mut out = io::stdout().lock();
        let _ = writeln!(out, "{message}").and_then(|_| out.flush());
    }

    /// Takes a call off the list and sends its result, unless it was cancelled before. The list stays locked
    /// until the result is out, because the server ends when the list is empty.
    fn end_call(&self, id: &Value, result: Option<Value>) {
        let mut calls = self.calls.lock().unwrap();
        let Some(index) = calls.iter().position(|call| call == id) else { return };
        if let Some(result) = result {
            self.send(Some(id), Ok(result));
        }
        calls.swap_remove(index);
    }

    /// Handles one line. `legacy` says whether `initialize` came before.
    fn receive(self: &Arc<Self>, line: &[u8], legacy: &mut bool) {
        let message: Value = match serde_json::from_slice(line) {
            Ok(message) => message,
            Err(_) => return self.send(None, Err(error(PARSE_ERROR, "Parse error"))),
        };
        let id = message.get("id").filter(|id| id.is_string() || id.is_i64() || id.is_u64());
        let method = message["method"].as_str();
        if method.is_none() && (message.get("result").is_some() || message.get("error").is_some()) {
            return; // An answer. This server asks nothing.
        }
        let (Some(method), "2.0") = (method, message["jsonrpc"].as_str().unwrap_or("")) else {
            return self.send(id, Err(error(INVALID_REQUEST, "Invalid request")));
        };
        let params = &message["params"];
        let Some(id) = id else {
            if message.get("id").is_some() {
                self.send(None, Err(error(INVALID_REQUEST, "Invalid request: the id must be a string or an integer")));
            } else if method == "notifications/cancelled" {
                self.end_call(&params["requestId"], None);
            }
            return;
        };
        match self.answer(id, method, params, legacy) {
            Ok(None) => {}
            Ok(Some(result)) => self.send(Some(id), Ok(result)),
            Err(error) => self.send(Some(id), Err(error)),
        }
    }

    /// The result of a request, or `None` for a tool call: that answers by itself when it is done.
    fn answer(
        self: &Arc<Self>,
        id: &Value,
        method: &str,
        params: &Value,
        legacy: &mut bool,
    ) -> Result<Option<Value>, Value> {
        if !params.is_null() && !params.is_object() {
            return Err(error(INVALID_PARAMS, "params must be an object"));
        }
        let info = json!({"name": "meridian-mcp", "title": "Meridian", "version": env!("CARGO_PKG_VERSION")});
        if method == "initialize" {
            let Some(wanted) = params["protocolVersion"].as_str() else {
                return Err(error(INVALID_PARAMS, "protocolVersion is missing"));
            };
            *legacy = true;
            let version = LEGACY.into_iter().find(|version| *version == wanted).unwrap_or(LEGACY[0]);
            return Ok(Some(json!({"protocolVersion": version, "capabilities": {"tools": {}}, "serverInfo": info,
                "instructions": INSTRUCTIONS})));
        }
        let meta = &params["_meta"];
        let modern = meta.get(META_VERSION).is_some();
        if modern && meta[META_VERSION] != MODERN {
            let mut refused = error(UNSUPPORTED_VERSION, "Unsupported protocol version");
            refused["data"] = json!({"supported": [MODERN], "requested": meta[META_VERSION]});
            return Err(refused);
        }
        match method {
            "ping" if !modern => return Ok(Some(json!({}))),
            "server/discover" | "tools/list" | "tools/call" => {}
            _ => return Err(error(METHOD_NOT_FOUND, "Method not found")),
        }
        if modern && !meta[META_CAPABILITIES].is_object() {
            return Err(error(INVALID_PARAMS, &format!("_meta needs {META_CAPABILITIES}")));
        }
        if !modern && (!*legacy || method == "server/discover") {
            return Err(error(INVALID_PARAMS, &format!("Send initialize first, or {META_VERSION} in _meta")));
        }
        // What the version without a handshake wants in each result.
        let finish = move |mut result: Value, cacheable: bool| {
            if modern {
                result["resultType"] = json!("complete");
                result["_meta"] = json!({META_SERVER: info});
                if cacheable {
                    result["ttlMs"] = json!(3_600_000);
                    result["cacheScope"] = json!("public");
                }
            }
            result
        };
        if method == "server/discover" {
            let result =
                json!({"supportedVersions": [MODERN], "capabilities": {"tools": {}}, "instructions": INSTRUCTIONS});
            return Ok(Some(finish(result, true)));
        }
        if method == "tools/list" {
            return Ok(Some(finish(json!({"tools": cli::tools()}), true)));
        }
        let arguments = match &params["arguments"] {
            Value::Null => json!({}),
            arguments if arguments.is_object() => arguments.clone(),
            _ => return Err(error(INVALID_PARAMS, "arguments must be an object")),
        };
        let Some(name) = params["name"].as_str() else {
            return Err(error(INVALID_PARAMS, "The name of the tool is missing"));
        };
        let Some(tool) = cli::TOOLS.into_iter().find(|tool| *tool == name) else {
            return Err(error(INVALID_PARAMS, "Unknown tool"));
        };
        // In a thread, because the start of a run can take minutes and the client may ask other things.
        self.calls.lock().unwrap().push(id.clone());
        let (server, id) = (self.clone(), id.clone());
        std::thread::spawn(move || {
            let answer = server.cli.call(tool, &arguments);
            let result = json!({"content": [{"type": "text", "text": answer.to_string()}],
                "isError": answer.get("error").is_some(), "structuredContent": answer});
            server.end_call(&id, Some(finish(result, false)));
        });
        Ok(None)
    }
}

/// `--cli <path>`, or `meridian-cli` (`meridian-cli.exe` on Windows) in the folder of this program.
fn cli_path() -> Option<PathBuf> {
    const CLI_NAME: &str = if cfg!(windows) { "meridian-cli.exe" } else { "meridian-cli" };
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let path = match args.as_slice() {
        [] => std::env::current_exe().ok()?.with_file_name(CLI_NAME),
        [option, path] if option == "--cli" => std::path::absolute(path).ok()?,
        _ => return None,
    };
    #[cfg(windows)]
    {
        // Windows runs .bat and .cmd files through a shell.
        path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("exe")).then_some(path)
    }
    #[cfg(not(windows))]
    {
        // Refuse obvious script files; accept compiled executables without requiring an extension.
        const REFUSED_EXTS: &[&str] = &["sh", "bash", "zsh", "bat", "cmd", "ps1", "py"];
        if path.extension().is_some_and(|ext| REFUSED_EXTS.iter().any(|bad| ext.eq_ignore_ascii_case(bad))) {
            return None;
        }
        Some(path)
    }
}

fn main() -> ExitCode {
    let Some(path) = cli_path() else {
        #[cfg(windows)]
        let _ = writeln!(io::stderr(), "Usage: meridian-mcp [--cli <path of meridian-cli.exe>]");
        #[cfg(not(windows))]
        let _ = writeln!(io::stderr(), "Usage: meridian-mcp [--cli <path of meridian-cli>]");
        return ExitCode::from(2);
    };
    cli::keep_own_pipes();
    let server = Arc::new(Server { cli: Cli::new(path), calls: Mutex::default() });
    let mut legacy = false;
    for (index, line) in io::stdin().lock().split(b'\n').enumerate() {
        let Ok(line) = line else { break };
        // Some Windows clients, such as Windows PowerShell, put a byte order mark before the first message.
        let line = line.strip_prefix(b"\xEF\xBB\xBF").filter(|_| index == 0).unwrap_or(&line);
        if !line.trim_ascii().is_empty() {
            server.receive(line, &mut legacy);
        }
    }
    let end = Instant::now() + LAST_ANSWERS;
    while Instant::now() < end && !server.calls.lock().unwrap().is_empty() {
        std::thread::sleep(Duration::from_millis(20));
    }
    ExitCode::SUCCESS
}
