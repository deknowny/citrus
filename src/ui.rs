//! `citrus ui`: a local, read-only dashboard over the state Citrus already
//! keeps — runs of every worktree, releases and applies with their steps,
//! shared resources, tasks and notes. One embedded page polls `/api/state`;
//! `/api/diff/<env>` asks an environment's provider on demand.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};

use anyhow::Result;
use serde_json::{Value, json};

use crate::exec::Context;
use crate::manifest::now;

const PAGE: &str = include_str!("ui.html");

/// Serve until interrupted. Binds to loopback only.
pub fn serve(port: u16, ready: impl FnOnce(&str)) -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    let address = format!("http://{}", listener.local_addr()?);
    ready(&address);
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        std::thread::spawn(move || {
            let _ = handle(stream);
        });
    }
    Ok(())
}

fn handle(mut stream: TcpStream) -> Result<()> {
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line)?;
    let path = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
    let (status, kind, body) = match path.as_str() {
        "/" | "/index.html" => ("200 OK", "text/html; charset=utf-8", PAGE.to_owned()),
        "/api/state" => match state() {
            Ok(value) => ("200 OK", "application/json", value.to_string()),
            Err(error) => ("500 Internal Server Error", "application/json", json!({"error": format!("{error:#}")}).to_string()),
        },
        other if other.starts_with("/api/diff/") => {
            let name = &other["/api/diff/".len()..];
            let result = Context::open().and_then(|context| crate::deploy::diff(&context, name));
            match result {
                Ok(diff) => ("200 OK", "application/json", json!({"diff": diff}).to_string()),
                Err(error) => ("200 OK", "application/json", json!({"error": format!("{error:#}")}).to_string()),
            }
        }
        _ => ("404 Not Found", "text/plain", "not found".to_owned()),
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    Ok(())
}

/// Everything the page shows, in one snapshot.
pub fn state() -> Result<Value> {
    let context = Context::open()?;
    let store = &context.store;
    let mut runs = Vec::new();
    for run in store.recent_all(40)? {
        let run = context.reconcile(run)?;
        let targets = store.targets(&run.id)?;
        runs.push(json!({"run": run, "targets": targets}));
    }
    let mut releases = Vec::new();
    for item in store.recent_releases(20)? {
        let item = crate::release::reconcile(&context, item)?;
        let steps = store.release_steps(&item.id)?;
        releases.push(json!({"release": item, "steps": steps}));
    }
    let resources = store.fact("resources")?.map(|(value, updated)| {
        json!({"items": serde_json::from_str::<Value>(&value).unwrap_or(Value::Null), "age": now() as i64 - updated})
    });
    let notes: Vec<Value> = store
        .task_notes()?
        .into_iter()
        .map(|(worktree, text, agent, updated)| json!({"worktree": worktree, "note": text, "agent": agent, "age": now() as i64 - updated}))
        .collect();
    let environments: Vec<String> = crate::deploy::environments(&context).map(|items| items.into_keys().collect()).unwrap_or_default();
    Ok(json!({
        "schema": "citrus/v1",
        "repository": context.repo.root.file_name().map(|name| name.to_string_lossy().into_owned()),
        "now": now(),
        "runs": runs,
        "releases": releases,
        "resources": resources,
        "notes": notes,
        "environments": environments,
        "stats": store.stats(now() as i64 - 86400)?,
    }))
}
