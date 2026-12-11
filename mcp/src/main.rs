//! A small MCP server for Nix Planner, so Claude can see your tasks, pick one and update it.
//!
//! It reads and writes the app's own tasks file through the app's own `store` code, and
//! speaks MCP's streamable HTTP transport with plain JSON replies. The app picks up its
//! changes on its 5 s tick, and Ctrl+Z in the app undoes them.
//!
//! Settings come from the environment:
//! - `NIX_MCP_TOKEN` (required): a long random secret. Claude connects to `/mcp/<token>`,
//!   or to `/mcp` with `Authorization: Bearer <token>`.
//! - `NIX_MCP_ADDR`: where to listen, default `127.0.0.1:8787`.
//! - `NIX_MCP_DATA`: the tasks file, default the app's (`%APPDATA%\nix-planner\planner-tasks.json`).

#[allow(dead_code)]
#[path = "../../src/due.rs"]
mod due;
#[allow(dead_code)]
#[path = "../../src/store.rs"]
mod store;
#[allow(dead_code)]
#[path = "../../src/theme.rs"]
mod theme;

use due::{Date, Due};
use serde_json::{Value, json};
use std::io::Read;
use std::path::{Path, PathBuf};
use store::{Bucket, State, Task};
use tiny_http::{Header, Method, Request, Response, Server};

/// MCP versions we answer to, newest first.
const PROTOCOLS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

fn main() {
    let token = std::env::var("NIX_MCP_TOKEN").unwrap_or_default();
    if token.len() < 16 {
        eprintln!("Set NIX_MCP_TOKEN to a random secret of at least 16 characters.");
        std::process::exit(1);
    }
    let addr = std::env::var("NIX_MCP_ADDR").unwrap_or_else(|_| "127.0.0.1:8787".into());
    let path = std::env::var_os("NIX_MCP_DATA").map(PathBuf::from).unwrap_or_else(store::data_path);
    let server = Server::http(&addr).unwrap_or_else(|err| {
        eprintln!("Could not listen on {addr}: {err}");
        std::process::exit(1);
    });
    eprintln!("Nix Planner MCP on http://{addr}/mcp/<token>, tasks in {}", path.display());
    // One request at a time, so two edits never race each other on the file.
    for req in server.incoming_requests() {
        handle(req, &token, &path);
    }
}

fn handle(mut req: Request, token: &str, path: &Path) {
    let bearer = req
        .headers()
        .iter()
        .find(|h| h.field.equiv("Authorization"))
        .map(|h| h.value.as_str().trim_start_matches("Bearer ").to_string());
    // A wrong token gets a plain 404, so the address gives nothing away.
    if !allowed(req.url(), bearer.as_deref(), token) {
        return send(req, 404, None);
    }
    if *req.method() != Method::Post {
        let allow = Header::from_bytes("Allow", "POST").unwrap();
        let _ = req.respond(Response::empty(405).with_header(allow));
        return;
    }
    let mut body = String::new();
    if req.as_reader().take(1 << 20).read_to_string(&mut body).is_err() {
        return send(req, 400, None);
    }
    match serde_json::from_str::<Value>(&body) {
        Ok(msg) => match answer(&msg, path) {
            Some(out) => send(req, 200, Some(out)),
            // A notification, or the client answering us: nothing to say back.
            None => send(req, 202, None),
        },
        Err(_) => send(req, 400, Some(error(Value::Null, -32700, "parse error"))),
    }
}

/// Whether the request carries the token, in the path or as a bearer token.
fn allowed(url: &str, bearer: Option<&str>, token: &str) -> bool {
    let url = url.split('?').next().unwrap_or("");
    match url.strip_prefix("/mcp") {
        Some("" | "/") => bearer.is_some_and(|b| same(b, token)),
        Some(rest) => rest.strip_prefix('/').is_some_and(|t| same(t.trim_end_matches('/'), token)),
        None => false,
    }
}

/// Compares secrets without stopping at the first difference, so timing gives nothing away.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn send(req: Request, status: u16, body: Option<Value>) {
    let json = Header::from_bytes("Content-Type", "application/json").unwrap();
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let _ = req.respond(Response::from_string(body).with_status_code(status).with_header(json));
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// The reply to one JSON-RPC message, or `None` when it needs none.
fn answer(msg: &Value, path: &Path) -> Option<Value> {
    let id = msg.get("id")?.clone();
    let method = msg.get("method")?.as_str()?;
    let params = &msg["params"];
    let result = match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or("");
            json!({
                "protocolVersion": PROTOCOLS.into_iter().find(|v| *v == asked).unwrap_or(PROTOCOLS[0]),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "nix-planner", "version": env!("CARGO_PKG_VERSION") },
                "instructions": "Nix Planner is the user's own task planner. Tasks sit in profiles \
                    (such as Personal, Work and School) and in lists: Today, This week, Someday and \
                    Done. Within a list, tasks are in the order the user arranged them, top first.",
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({ "tools": tools() }),
        "tools/call" => {
            let (text, is_error) = match call(params["name"].as_str().unwrap_or(""), &params["arguments"], path) {
                Ok(out) => (serde_json::to_string_pretty(&out).unwrap_or_default(), false),
                Err(err) => (err, true),
            };
            json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
        }
        _ => return Some(error(id, -32601, "method not found")),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn tools() -> Value {
    let id = json!({ "type": "integer", "description": "The task's id, from list_tasks." });
    let list = json!({ "type": "string", "enum": ["today", "this week", "someday", "done"] });
    let profile = json!({ "type": "string", "description": "Profile name, such as Work. Leave out for all profiles." });
    let due = json!({
        "type": "string",
        "description": "2026-12-12, 2026-12-12T15:00, or the app's shorthand such as \"tomorrow at 3pm\" or \"friday\". The date moves an open task to Today, This week or Someday.",
    });
    let read = json!({ "readOnlyHint": true });
    json!([
        {
            "name": "list_profiles",
            "description": "Lists the profiles (sets of tasks, such as Personal, Work and School) with how many open tasks each has.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": read,
        },
        {
            "name": "list_tasks",
            "description": "Lists tasks, open ones by default, grouped Today, This week, Someday, in the user's own order. Each comes with its id, title, note, list, profile, due date and whether it is done.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "profile": profile,
                    "list": list,
                    "query": { "type": "string", "description": "Only tasks whose title or note contains this, ignoring case." },
                    "include_done": { "type": "boolean", "description": "Also list finished tasks. Default false." },
                },
            },
            "annotations": read,
        },
        {
            "name": "get_task",
            "description": "Gets one task by id.",
            "inputSchema": { "type": "object", "properties": { "id": id }, "required": ["id"] },
            "annotations": read,
        },
        {
            "name": "complete_task",
            "description": "Marks a task done, which moves it to the Done list as ticking it in the app does.",
            "inputSchema": { "type": "object", "properties": { "id": id }, "required": ["id"] },
            "annotations": { "idempotentHint": true },
        },
        {
            "name": "add_task",
            "description": "Adds a task at the top of a list, Today by default. Date words at the end of the title, as in \"Call mum tomorrow at 3pm\", set its due date, as in the app.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "title": { "type": "string" },
                    "note": { "type": "string" },
                    "list": { "type": "string", "enum": ["today", "this week", "someday"] },
                    "profile": { "type": "string", "description": "Profile name. Default: the one the app is showing." },
                    "due": due,
                },
                "required": ["title"],
            },
        },
        {
            "name": "update_task",
            "description": "Changes a task's title, note, list or due date. Moving it to done completes it, and moving it out of done reopens it. An empty due clears the date.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": id, "title": { "type": "string" }, "note": { "type": "string" }, "list": list, "due": due },
                "required": ["id"],
            },
        },
    ])
}

fn call(name: &str, args: &Value, path: &Path) -> Result<Value, String> {
    let mut state = store::read(path)
        .ok_or_else(|| format!("Couldn't read the tasks file at {}. Has Nix Planner run on this PC?", path.display()))?;
    let today = today();
    match name {
        "list_profiles" => Ok(state
            .profiles
            .iter()
            .map(|p| {
                let open = state.tasks.iter().filter(|t| t.profile == p.id && !t.completed).count();
                json!({ "name": p.name, "open_tasks": open })
            })
            .collect()),
        "list_tasks" => {
            let profile = profile(&state, &args["profile"])?;
            let list = list(&args["list"])?;
            let query = args["query"].as_str().unwrap_or("");
            let include_done = args["include_done"].as_bool().unwrap_or(false);
            let mut tasks: Vec<&Task> = state
                .tasks
                .iter()
                .filter(|t| profile.is_none_or(|p| t.profile == p))
                .filter(|t| list.map_or(include_done || t.bucket != Bucket::Done, |b| t.bucket == b))
                .filter(|t| t.matches(query))
                .collect();
            // Stable, so each list keeps the user's order.
            tasks.sort_by_key(|t| t.bucket);
            Ok(tasks.into_iter().map(|t| view(&state, t)).collect())
        }
        "get_task" => Ok(view(&state, task(&state, args)?)),
        "complete_task" => {
            let id = task(&state, args)?.id;
            state.complete(id);
            saved(&mut state, path, id)
        }
        "add_task" => {
            let text = args["title"].as_str().unwrap_or("");
            let (title, mut due) = due::split(text, today);
            if let Some(d) = args["due"].as_str() {
                due = Some(parse_due(d, today)?);
            }
            let bucket = list(&args["list"])?.unwrap_or(Bucket::Now);
            if bucket == Bucket::Done {
                return Err("New tasks go in today, this week or someday.".into());
            }
            // `add` files the task under the profile on show, so show the one asked for meanwhile.
            let shown = state.profile;
            state.profile = profile(&state, &args["profile"])?.unwrap_or(shown);
            let added = state.add(title, bucket);
            state.profile = shown;
            let id = added.ok_or("The title is blank.")?;
            state.set_due(id, due, today);
            if let Some(note) = args["note"].as_str() {
                state.set_desc(id, note);
            }
            saved(&mut state, path, id)
        }
        "update_task" => {
            let id = task(&state, args)?.id;
            if let Some(title) = args["title"].as_str() {
                if title.trim().is_empty() {
                    return Err("The title can't be blank.".into());
                }
                state.set_text(id, title);
            }
            if let Some(note) = args["note"].as_str() {
                state.set_desc(id, note);
            }
            if let Some(b) = list(&args["list"])? {
                state.move_to(id, b, 0);
            }
            if let Some(d) = args["due"].as_str() {
                let due = if d.trim().is_empty() { None } else { Some(parse_due(d, today)?) };
                state.set_due(id, due, today);
            }
            saved(&mut state, path, id)
        }
        _ => Err(format!("There is no tool called {name}.")),
    }
}

/// Saves after a change and returns the task as it now stands.
fn saved(state: &mut State, path: &Path, id: u64) -> Result<Value, String> {
    state.tidy();
    store::save(path, state).map_err(|err| format!("Couldn't save the tasks file: {err}"))?;
    let t = state.tasks.iter().find(|t| t.id == id).ok_or("The task is gone.")?;
    Ok(view(state, t))
}

fn view(state: &State, t: &Task) -> Value {
    json!({
        "id": t.id,
        "title": t.text,
        "note": t.desc,
        "list": list_name(t.bucket),
        "profile": state.profile_name(t.profile),
        "due": t.due,
        "done": t.completed,
    })
}

fn task<'a>(state: &'a State, args: &Value) -> Result<&'a Task, String> {
    let id = args["id"].as_u64().ok_or("Give the task's id.")?;
    state.tasks.iter().find(|t| t.id == id).ok_or_else(|| format!("There is no task {id}."))
}

fn list_name(b: Bucket) -> &'static str {
    match b {
        Bucket::Now => "Today",
        Bucket::Soon => "This week",
        Bucket::Later => "Someday",
        Bucket::Done => "Done",
    }
}

/// Reads a list name as the app shows it ("This week") or as the file stores it ("soon").
fn list(v: &Value) -> Result<Option<Bucket>, String> {
    let Some(name) = v.as_str() else { return Ok(None) };
    let key = match name.trim().to_lowercase().as_str() {
        "today" | "now" => "now",
        "this week" | "week" | "soon" => "soon",
        "someday" | "later" => "later",
        "done" => "done",
        _ => return Err(format!("There is no list called {name:?}; use today, this week, someday or done.")),
    };
    Ok(Bucket::from_key(key))
}

/// Finds a profile by name, ignoring case.
fn profile(state: &State, v: &Value) -> Result<Option<u32>, String> {
    let Some(name) = v.as_str() else { return Ok(None) };
    match state.profiles.iter().find(|p| p.name.eq_ignore_ascii_case(name.trim())) {
        Some(p) => Ok(Some(p.id)),
        None => {
            let names: Vec<&str> = state.profiles.iter().map(|p| p.name.as_str()).collect();
            Err(format!("There is no profile called {name:?}; there are {}.", names.join(", ")))
        }
    }
}

/// Reads "2026-12-12", "2026-12-12T15:00" or the app's own shorthand, such as "tomorrow at 3pm".
fn parse_due(s: &str, today: Date) -> Result<Due, String> {
    // `split` reads date words off the end of a title, so give it a stand-in title.
    let typed = || match due::split(&format!("task {s}"), today) {
        ("task", due) => due,
        _ => None,
    };
    Due::parse(s.trim()).or_else(typed).ok_or_else(|| format!("Couldn't read the date {s:?}; try 2026-12-12 or 2026-12-12T15:00."))
}

/// Today's local date, read the way the app reads it.
#[cfg(windows)]
fn today() -> Date {
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: GetLocalTime only writes the struct it is given.
    let t = unsafe {
        let mut t = std::mem::zeroed();
        GetLocalTime(&mut t);
        t
    };
    Date { year: t.wYear as i32, month: t.wMonth as u32, day: t.wDay as u32 }
}

/// Off Windows, as in tests on Linux, today's date in UTC.
#[cfg(not(windows))]
fn today() -> Date {
    Date::from_days(store::now_ms().div_euclid(86_400_000))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rpc(path: &Path, method: &str, params: Value) -> Value {
        answer(&json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }), path).unwrap()
    }

    /// Calls a tool and returns what it said, parsed when it is JSON.
    fn tool(path: &Path, name: &str, args: Value) -> (Value, bool) {
        let out = rpc(path, "tools/call", json!({ "name": name, "arguments": args }));
        let text = out["result"]["content"][0]["text"].as_str().unwrap().to_string();
        let parsed = serde_json::from_str(&text).unwrap_or(Value::String(text));
        (parsed, out["result"]["isError"].as_bool().unwrap())
    }

    fn file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nix-mcp-{name}-{}", store::now_ms()));
        let path = dir.join("planner-tasks.json");
        store::save(&path, &State::default()).unwrap();
        path
    }

    #[test]
    fn token_in_the_path_or_as_bearer() {
        let token = "0123456789abcdef";
        assert!(allowed("/mcp/0123456789abcdef", None, token));
        assert!(allowed("/mcp/0123456789abcdef/?x=1", None, token));
        assert!(allowed("/mcp", Some(token), token));
        assert!(!allowed("/mcp", None, token));
        assert!(!allowed("/mcp/0123456789abcdeX", None, token));
        assert!(!allowed("/mcpx/0123456789abcdef", None, token));
        assert!(!allowed("/", Some(token), token));
    }

    #[test]
    fn initialize_and_list_tools() {
        let path = file("init");
        let init = rpc(&path, "initialize", json!({ "protocolVersion": "2025-03-26" }));
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        let unknown = rpc(&path, "initialize", json!({ "protocolVersion": "1999-01-01" }));
        assert_eq!(unknown["result"]["protocolVersion"], PROTOCOLS[0]);
        let names: Vec<Value> = rpc(&path, "tools/list", json!({}))["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].clone())
            .collect();
        assert_eq!(names, ["list_profiles", "list_tasks", "get_task", "complete_task", "add_task", "update_task"]);
        assert_eq!(rpc(&path, "nope", json!({}))["error"]["code"], -32601);
        // Notifications get no reply.
        assert!(answer(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }), &path).is_none());
    }

    #[test]
    fn add_list_complete_and_update() {
        let path = file("flow");
        let (a, err) = tool(&path, "add_task", json!({ "title": "Revise CYB 303", "profile": "school", "note": "chapter 4" }));
        assert!(!err, "{a}");
        assert_eq!((a["list"].as_str(), a["profile"].as_str()), (Some("Today"), Some("School")));
        tool(&path, "add_task", json!({ "title": "Buy bread", "list": "someday" }));

        let (open, _) = tool(&path, "list_tasks", json!({}));
        assert_eq!(open.as_array().unwrap().len(), 2);
        assert_eq!(open[0]["title"], "Revise CYB 303"); // Today comes before Someday
        let (school, _) = tool(&path, "list_tasks", json!({ "profile": "School" }));
        assert_eq!(school.as_array().unwrap().len(), 1);

        let id = a["id"].as_u64().unwrap();
        let (done, _) = tool(&path, "complete_task", json!({ "id": id }));
        assert_eq!((done["done"].as_bool(), done["list"].as_str()), (Some(true), Some("Done")));
        assert_eq!(tool(&path, "list_tasks", json!({})).0.as_array().unwrap().len(), 1);
        assert_eq!(tool(&path, "list_tasks", json!({ "include_done": true })).0.as_array().unwrap().len(), 2);

        // Reopening puts it back, and a date far off sends it to Someday.
        let (up, _) = tool(&path, "update_task", json!({ "id": id, "list": "today", "due": "2099-01-01", "title": "Revise CYB 303 ch. 4" }));
        assert_eq!((up["done"].as_bool(), up["list"].as_str(), up["due"].as_str()), (Some(false), Some("Someday"), Some("2099-01-01")));
        assert_eq!(up["title"], "Revise CYB 303 ch. 4");

        // The app reads the file the server wrote.
        let s = store::read(&path).unwrap();
        assert_eq!(s.tasks.len(), 2);
    }

    #[test]
    fn date_words_and_bad_input() {
        let path = file("dates");
        let today = today();
        let (t, _) = tool(&path, "add_task", json!({ "title": "Call mum tomorrow at 3pm" }));
        assert_eq!(t["title"], "Call mum");
        let want = Due { date: today.add_days(1), time: Some(15 * 60) }.stored();
        assert_eq!(t["due"].as_str(), Some(want.as_str()));
        assert_eq!(t["list"], "This week");

        assert!(tool(&path, "add_task", json!({ "title": "x", "due": "whenever" })).1);
        assert!(tool(&path, "add_task", json!({ "title": "x", "profile": "Gym" })).1);
        assert!(tool(&path, "add_task", json!({ "title": "  " })).1);
        assert!(tool(&path, "get_task", json!({ "id": 999 })).1);
        assert!(tool(&path, "update_task", json!({ "id": 1, "title": "" })).1);
        assert!(tool(&path, "list_tasks", json!({ "list": "tomorrow" })).1);
    }

    #[test]
    fn a_missing_file_is_an_error_not_a_fresh_start() {
        let path = std::env::temp_dir().join(format!("nix-mcp-none-{}", store::now_ms())).join("planner-tasks.json");
        assert!(tool(&path, "list_tasks", json!({})).1);
        assert!(!path.exists());
    }
}
