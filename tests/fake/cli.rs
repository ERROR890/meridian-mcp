// SPDX-License-Identifier: GPL-3.0-only
//! An imitation of `meridian-cli` for the tests. The build or run id says what it does.
//!
//! It works in the folder FAKE_DIR: it writes its arguments to `<pid>.args`, holds `<pid>.lock` open as long
//! as it lives, and a process that stays ends when the file `stop` is there, or after two minutes.

use std::fs::{self, File};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::exit;
use std::time::{Duration, Instant};

fn acquire_lock(path: &Path) -> File {
    #[cfg(windows)]
    {
        File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(0)
            .open(path)
            .unwrap()
    }
    #[cfg(unix)]
    {
        const LOCK_EX: i32 = 2;
        extern "C" {
            fn flock(fd: i32, operation: i32) -> i32;
        }
        let file = File::options().write(true).create(true).truncate(true).open(path).unwrap();
        // SAFETY: `file` owns a valid file descriptor for the duration of the call.
        assert_eq!(unsafe { flock(file.as_raw_fd(), LOCK_EX) }, 0);
        file
    }
}

fn stay(dir: &Path) {
    let start = Instant::now();
    while !dir.join("stop").exists() && start.elapsed() < Duration::from_secs(120) {
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn answer(code: i32, line: &str) -> ! {
    println!("{line}");
    exit(code)
}

fn main() {
    let Some(dir) = std::env::var_os("FAKE_DIR").map(PathBuf::from) else {
        return;
    };
    let args: Vec<String> = std::env::args().skip(1).collect();
    let pid = std::process::id();
    // Nobody else can open or lock the file while this process lives, however it ends.
    let _lock = acquire_lock(&dir.join(format!("{pid}.lock")));
    fs::write(dir.join(format!("{pid}.args")), args.join("\n")).unwrap();
    eprintln!("a log line on stderr");

    let value =
        |name: &str| args.iter().position(|arg| arg == name).and_then(|at| args.get(at + 1)).map(String::as_str);
    let flying = dir.join("flying");
    match (args[0].as_str(), value("--build").or(value("--run-id"))) {
        ("flight" | "kit", Some("mcp-off")) => {
            answer(5, r#"{"schema":1,"error":{"code":"mcp_disabled","message":"Not allowed."}}"#)
        }
        ("flight" | "kit", Some("busy")) => answer(
            3,
            r#"{"schema":1,"error":{"code":"busy","message":"A run is already active.","active":{"run_id":"run-0"}}}"#,
        ),
        ("flight" | "kit", Some("other")) => answer(
            4,
            r#"{"schema":1,"error":{"code":"unknown_build","message":"No such build.","available":[{"slug":"fly"}]}}"#,
        ),
        ("flight" | "kit", Some("broken")) => answer(0, r"Loaded C:\private\folder {"),
        ("flight" | "kit", Some("silent")) => exit(1),
        ("flight" | "kit", Some("slow")) => stay(&dir),
        // A Meridian from before there were kit runs.
        ("kit", Some("old-meridian")) => {
            answer(2, r#"{"schema":1,"error":{"code":"invalid_input","message":"Unknown command."}}"#)
        }
        ("flight" | "kit", Some(build)) => {
            fs::write(&flying, "").unwrap();
            let console = value("--console").unwrap();
            println!(
                r#"{{"schema":1,"run_id":"run-1","state":"running","build":{{"slug":"{build}","name":"Grün"}},"console":"{console}"}}"#
            );
            stay(&dir);
        }
        ("status", None) if !flying.exists() => answer(0, r#"{"schema":1,"state":"idle"}"#),
        ("status", None | Some("run-1")) => {
            answer(0, r#"{"schema":1,"run_id":"run-1","state":"running","progress":0.5}"#)
        }
        ("status", Some("run-failed")) => answer(0, r#"{"schema":1,"state":"failed","message":"The game ended."}"#),
        ("status", Some("hang")) => stay(&dir),
        ("status", Some("list")) => answer(0, "[1]"),
        ("parity", Some("run-1")) => answer(0, r#"{"schema":"activity/gate-receipt","overall":"PASS","gates":{}}"#),
        ("parity", Some("no-report")) => {
            answer(5, r#"{"schema":1,"error":{"code":"no_report","message":"No report."}}"#)
        }
        _ => answer(4, r#"{"schema":1,"error":{"code":"unknown_run","message":"No such run."}}"#),
    }
}
