# meridian-mcp

A small MCP server that lets an AI assistant start and read benchmark flights of Meridian on your PC. It runs Meridian's own command line program, `meridian-cli.exe`, and passes on its answers.

- **Offline:** it opens no network connection, sends no telemetry and reads no Meridian files itself.
- **Off by default:** Meridian refuses flights from this server until you turn on **Settings > Let AI assistants start flights** in Meridian. The server always tells Meridian that an assistant asks (`--mcp`) and has no option to skip that. Reading states and reports needs no setting.

## Tools

| Tool | Arguments | What it does |
| --- | --- | --- |
| `run_flight` | `build` (slug or name), `console` (`series-s`, the default, or `series-x`) | Starts a flight and returns its `run_id`. This starts a game and takes 20 minutes or more. |
| `get_run_status` | `run_id` (optional; without it: the active run) | State, phase and progress, and the result of a flight that ended. |
| `get_parity_report` | `run_id` | The check of the game's log for a finished flight. |

The fields and error codes are those of `meridian-cli`: see "Command line" in the README of Meridian. The server adds these error codes: `cli_not_found`, `no_answer`, `bad_answer` and `timeout`.

A flight goes on when the assistant or this server closes. To stop it, press **Abort** in Meridian. Some MCP clients end every program that was started from them. If such a client does not let the flight leave, the server says so on stderr: then keep the client open until the flight ends.

## Set up

You need Windows 10 or 11 and a Meridian version whose `meridian-cli.exe` knows `--mcp`.

1. Put `meridian-mcp.exe` in the folder of `meridian-cli.exe`, or give the path with `--cli`. It must be an `.exe` file.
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

3. To allow flights, turn on **Settings > Let AI assistants start flights** in Meridian.

The server speaks the MCP versions `2026-07-28` (without a handshake), `2025-11-25` and `2025-06-18` (with `initialize`).

## Build and test

You need stable Rust for `x86_64-pc-windows-msvc`.

```powershell
cargo build --release --locked
cargo test --locked
```

The tests use an imitation of `meridian-cli` (`tests/fake/cli.rs`). They start no game and need no Meridian. The only dependency is `serde_json`.

## License

GPL-3.0-only. See [LICENSE](LICENSE).
