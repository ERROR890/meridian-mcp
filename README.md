# meridian-mcp

A small MCP server that lets an AI assistant start and read benchmark runs of Meridian on your PC: Freecam flights and Activity Kit runs. It runs Meridian's own command line program, `meridian-cli` (`meridian-cli.exe` on Windows), and passes on its answers.

- **Offline:** it opens no network connection, sends no telemetry and reads no Meridian files itself.
- **Off by default:** Meridian refuses runs from this server until you turn on **Settings > Let AI assistants start runs** in Meridian (0.3.0 calls it **Let AI assistants start flights**). One setting allows both kinds. The server always tells Meridian that an assistant asks (`--mcp`) and has no option to skip that. Reading states and reports needs no setting.

## Tools

| Tool | Arguments | What it does |
| --- | --- | --- |
| `run_flight` | `build` (slug or name), `console` (`series-s`, the default, or `series-x`) | Starts a flight and returns its `run_id`. This starts a game and takes 20 minutes or more. |
| `run_kit` | `build`, `console` (`both`, the default, `series-s`, or `series-x`) | Starts the whole Activity Kit (Series S and Series X together by default, or one console) and returns its `run_id`. On Windows, `meridian-cli` prompts for admin rights (UAC) when started from a non-admin shell so frame capture and NVIDIA/RTSS/Process Lasso settings apply. Ends with a results ZIP. This starts a game several times and can take hours. |
| `get_run_status` | `run_id` (optional; without it: the active run) | State, phase and progress, and the result of a run that ended. For a kit run that includes the name of the ZIP. |
| `get_parity_report` | `run_id` | The check of the game's log for a finished flight or kit run. |

The fields and error codes are those of `meridian-cli`: see "Command line" in the README of Meridian. The server adds these error codes: `cli_not_found`, `no_answer`, `bad_answer` and `timeout`.

A run goes on when the assistant or this server closes. To stop it, press **Abort** in Meridian. Some MCP clients end every program that was started from them. If such a client does not let the run leave, the server says so on stderr: then keep the client open until the run ends.

## Set up

You need Windows 10/11 or Linux, and a Meridian version whose `meridian-cli` knows `--mcp`. `run_kit` needs a Meridian version after 0.3.0.

1. Put `meridian-mcp` in the folder of `meridian-cli` (`meridian-mcp.exe` / `meridian-cli.exe` on Windows), or give the path with `--cli`. On Windows, it must be an `.exe` file.
2. Add the server to your MCP client. Most clients use this form:

```json
{
  "mcpServers": {
    "meridian": {
      "command": "C:\\Path\\To\\Meridian\\meridian-mcp.exe"
    }
  }
}
```

With the program in another folder, add `"args": ["--cli", "C:\\Path\\To\\Meridian\\meridian-cli.exe"]`.

3. To allow runs, turn on **Settings > Let AI assistants start runs** in Meridian.

The server speaks the MCP versions `2026-07-28` (without a handshake), `2025-11-25` and `2025-06-18` (with `initialize`).

## Build and test

You need stable Rust (Windows `x86_64-pc-windows-msvc` or Linux).

```powershell
cargo build --release --locked
cargo test --locked
```

The tests use an imitation of `meridian-cli` (`tests/fake/cli.rs`). They start no game and need no Meridian. The only dependency is `serde_json`.

## License

GPL-3.0-only. See [LICENSE](LICENSE).
