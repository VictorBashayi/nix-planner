# Nix Planner MCP server

A small [MCP](https://modelcontextprotocol.io) server that lets Claude see your Nix Planner
tasks, pick one, tick it off, add tasks and change them. It reads and writes the app's own
tasks file with the app's own `store` code, so nothing is copied or converted.

| Tool | What it does |
| --- | --- |
| `list_profiles` | Your profiles, with how many open tasks each has |
| `list_tasks` | Open tasks, Today first, in your order. Filters: profile, list, text, include done |
| `get_task` | One task by id |
| `complete_task` | Ticks a task, which sends it to Done |
| `add_task` | Adds a task. Date words work as in the app: `Call mum tomorrow at 3pm` |
| `update_task` | Changes the title, note, list or due date |

There's no delete tool, on purpose.

The app notices the server's changes within 5 seconds and shows them. `Ctrl+Z` in the app
undoes them like any other change.

## Where it runs

Your tasks live in `%APPDATA%\nix-planner\planner-tasks.json` on your PC, so the server runs on
your PC too, next to the app. Claude reaches it over the internet through a tunnel. That means
Claude can only see your tasks while the PC is on and awake, with the server and the tunnel
running. With the lid closed, it can't.

## Set it up

1. Build it (same toolchain as the app):

   ```powershell
   cd mcp
   cargo build --release
   ```

   The exe is `mcp\target\release\nix-planner-mcp.exe`.

2. Make a secret token and save it for your user. Anyone with the token can read and change
   your tasks, so treat it like a password.

   ```powershell
   $token = [guid]::NewGuid().ToString("N") + [guid]::NewGuid().ToString("N")
   setx NIX_MCP_TOKEN $token
   $token   # copy this; you need it for the connector address
   ```

3. Open a new terminal (so it sees the token) and start the server:

   ```powershell
   .\mcp\target\release\nix-planner-mcp.exe
   ```

   It listens on `http://127.0.0.1:8787` and prints where your tasks file is.

4. Give it a public HTTPS address with a free tunnel. Pick one:

   - **Tailscale Funnel** (free account, address stays the same): install
     [Tailscale](https://tailscale.com/download), sign in, then run
     `tailscale funnel --bg 8787`. The first time, it shows a link to turn Funnel on for your
     account. Your address is `https://<your-pc>.<your-tailnet>.ts.net`.
   - **Cloudflare quick tunnel** (no account, good for a first try): install
     [cloudflared](https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/)
     and run `cloudflared tunnel --url http://localhost:8787`. It prints a
     `https://….trycloudflare.com` address, but a new one each time it starts, so you'd update the
     connector every time.

5. In Claude, open **Settings → Connectors → Add custom connector**. Name it Nix Planner and
   give it this address, with your token at the end:

   ```
   https://<your tunnel address>/mcp/<your token>
   ```

   Leave the OAuth fields empty.

6. To start it when you sign in, put shortcuts to `nix-planner-mcp.exe` (set **Run** to
   Minimised) in your Startup folder (`Win+R`, then `shell:startup`). Tailscale Funnel with
   `--bg` comes back by itself.

## Settings

| Variable | Default | |
| --- | --- | --- |
| `NIX_MCP_TOKEN` | none, required | At least 16 characters. Claude uses `/mcp/<token>`, or `/mcp` with `Authorization: Bearer <token>` |
| `NIX_MCP_ADDR` | `127.0.0.1:8787` | Where to listen. Keep it on `127.0.0.1` and let the tunnel do the rest |
| `NIX_MCP_DATA` | the app's tasks file | Another tasks file, handy for testing |

## Good to know

- It answers one request at a time, so two of Claude's edits never clash.
- If you edit a task in the app and Claude changes the file within the same 300 ms, before
  the app has saved, the app's save wins and Claude's change is lost. Rare, but possible.
- A wrong token gets a plain 404.
- `cargo test` here also runs the app's `store`, `due` and `theme` tests.
