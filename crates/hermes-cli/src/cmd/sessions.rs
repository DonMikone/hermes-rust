//! `hermes-rs sessions …` (upstream `hermes_cli/sessions_cmd.py`). Reads use `state.db` read-only;
//! writes go through the owner (`session.mutate`, `sessions.prune`).

use crate::cli::{SessionsArgs, SessionsCmd};
use hermes_state::{ListOptions, Record};
use serde_json::{Value, json};
use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;

/// `relative_time`.
pub(crate) fn relative_time(ts: Option<f64>, now: f64) -> String {
    let Some(ts) = ts.filter(|t| *t > 0.0) else {
        return "?".into();
    };
    let d = now - ts;
    if d < 60.0 {
        "just now".into()
    } else if d < 3600.0 {
        format!("{}m ago", (d / 60.0) as i64)
    } else if d < 86400.0 {
        format!("{}h ago", (d / 3600.0) as i64)
    } else if d < 172800.0 {
        "yesterday".into()
    } else if d < 604800.0 {
        format!("{}d ago", (d / 86400.0) as i64)
    } else {
        chrono::DateTime::from_timestamp(ts as i64, 0)
            .map(|t| {
                t.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d")
                    .to_string()
            })
            .unwrap_or_else(|| "?".into())
    }
}

fn g<'a>(r: &'a Record, k: &str) -> &'a str {
    r.get(k).and_then(Value::as_str).unwrap_or("")
}

fn trunc(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// `_cmd_list` table.
pub(crate) fn list_text(rows: &[Record], truncated_hint: Option<String>, now: f64) -> String {
    if rows.is_empty() {
        return "No sessions found.".into();
    }
    let has_titles = rows.iter().any(|r| !g(r, "title").is_empty());
    let src = |r: &Record| {
        let created = g(r, "created_source");
        if !created.is_empty() && created != g(r, "source") {
            format!("{created}→{}", g(r, "source"))
        } else {
            g(r, "source").to_string()
        }
    };
    let ago = |r: &Record| relative_time(r.get("last_active").and_then(Value::as_f64), now);
    let title = |r: &Record, n| {
        let t = g(r, "title");
        trunc(if t.is_empty() { "—" } else { t }, n)
    };
    let mut out = if has_titles {
        format!(
            "{:<32} {:<40} {:<13} ID\n{}",
            "Title",
            "Preview",
            "Last Active",
            "─".repeat(110)
        )
    } else {
        format!(
            "{:<50} {:<13} {:<16} ID\n{}",
            "Preview",
            "Last Active",
            "Src",
            "─".repeat(105)
        )
    };
    for r in rows {
        out.push('\n');
        if has_titles {
            out.push_str(&format!(
                "{:<32} {:<40} {:<13} {}",
                title(r, 30),
                trunc(g(r, "preview"), 38),
                ago(r),
                g(r, "id")
            ));
        } else {
            out.push_str(&format!(
                "{:<50} {:<13} {:<16} {}",
                trunc(g(r, "preview"), 48),
                ago(r),
                src(r),
                g(r, "id")
            ));
        }
    }
    if let Some(h) = truncated_hint {
        out.push_str(&format!(
            "\n  … {} ({h})",
            crate::text::t("cli.shared.more_not_shown", &[])
        ));
    }
    out
}

fn confirm(q: &str, yes: bool) -> Option<bool> {
    if yes {
        return Some(true);
    }
    if !std::io::stdin().is_terminal() {
        println!("No answer on a non-interactive stdin; nothing was changed. Pass --yes.");
        return None;
    }
    print!("{q} [y/N] ");
    let _ = std::io::stdout().flush();
    let mut s = String::new();
    let _ = std::io::stdin().lock().read_line(&mut s);
    Some(matches!(s.trim().to_lowercase().as_str(), "y" | "yes"))
}

/// `5h`, `2d`, `1w`, bare days → days.
pub(crate) fn parse_age_days(s: &str) -> Option<f64> {
    let s = s.trim();
    if let Ok(d) = s.parse::<f64>() {
        return Some(d);
    }
    let (n, unit) = s.split_at(s.char_indices().last()?.0);
    let n: f64 = n.parse().ok()?;
    Some(match unit {
        "s" => n / 86400.0,
        "m" => n / 1440.0,
        "h" => n / 24.0,
        "d" => n,
        "w" => n * 7.0,
        _ => return None,
    })
}

fn owner(home: &Path, method: &str, params: Value) -> Result<Value, String> {
    let home = home.to_path_buf();
    let method = method.to_string();
    crate::block_on_value(async move {
        let c = crate::chat::connect(&home)
            .await
            .map_err(|e| e.to_string())?;
        c.rpc(&method, params).await.map_err(|e| e.to_string())
    })
}

fn mutate(home: &Path, sid: &str, op: &str, payload: Value) -> Result<Value, String> {
    owner(
        home,
        "session.mutate",
        json!({"session_id": sid, "request_id": uuid::Uuid::new_v4().to_string(),
            "expected_revision": -1, "operation": op, "payload": payload}),
    )
}

fn export(
    store: &hermes_state::Store,
    output: Option<&str>,
    format: &str,
    session_id: Option<&str>,
    source: Option<&str>,
    redact: bool,
) -> i32 {
    let ids: Vec<String> = match session_id {
        Some(s) => match store.resolve_session_id(s).ok().flatten() {
            Some(id) => vec![id],
            None => {
                println!("No session '{s}'. Run: hermes-rs sessions list to find the id.");
                return 1;
            }
        },
        None => {
            let o = ListOptions {
                limit: 100_000,
                source: source.map(str::to_string),
                include_children: true,
                ..Default::default()
            };
            store
                .list_sessions_rich(&o)
                .unwrap_or_default()
                .iter()
                .map(|r| g(r, "id").to_string())
                .collect()
        }
    };
    let clean = |s: String| if redact { crate::redact_force(&s) } else { s };
    let mut text = String::new();
    for id in &ids {
        let Some(row) = store.get_session(id).ok().flatten() else {
            continue;
        };
        let msgs = store
            .get_messages(id, &Default::default())
            .unwrap_or_default();
        match format {
            "jsonl" => {
                let mut v = Value::Object(row);
                v["messages"] = json!(msgs);
                text.push_str(&clean(v.to_string()));
                text.push('\n');
            }
            "md" => {
                text.push_str(&format!(
                    "# {}\n\n",
                    if g(&row, "title").is_empty() {
                        id.as_str()
                    } else {
                        g(&row, "title")
                    }
                ));
                for m in &msgs {
                    let body = match m.get("content") {
                        Some(Value::String(s)) => s.clone(),
                        Some(other) => other.to_string(),
                        None => String::new(),
                    };
                    text.push_str(&format!("## {}\n\n{}\n\n", g(m, "role"), clean(body)));
                }
            }
            _ => {
                let esc = |s: &str| {
                    s.replace('&', "&amp;")
                        .replace('<', "&lt;")
                        .replace('>', "&gt;")
                };
                text.push_str(&format!("<section><h1>{}</h1>", esc(id)));
                for m in &msgs {
                    let body = m
                        .get("content")
                        .map(hermes_core::pyjson::py_str)
                        .unwrap_or_default();
                    text.push_str(&format!(
                        "<h3>{}</h3><pre>{}</pre>",
                        esc(g(m, "role")),
                        esc(&clean(body))
                    ));
                }
                text.push_str("</section>");
            }
        }
    }
    match output {
        None | Some("-") => {
            print!("{text}");
            0
        }
        Some(path) => match std::fs::write(path, text) {
            Ok(()) => {
                println!("Exported {} session(s) to {path}", ids.len());
                0
            }
            Err(e) => {
                println!("Error: {e}");
                1
            }
        },
    }
}

/// Entry.
pub(crate) fn run(home: &Path, a: SessionsArgs) -> i32 {
    if let Err(code) = crate::python_owner_guard(home) {
        return code;
    }
    let cmd = a.command.unwrap_or(SessionsCmd::List {
        source: None,
        all: false,
        limit: 20,
        workspace: None,
    });
    let Some(store) = crate::db::open_ro(home) else {
        println!("No sessions found.");
        return 0;
    };
    let now = hermes_core::now();
    match cmd {
        SessionsCmd::List {
            source,
            all,
            limit,
            workspace,
        } => {
            let mut o = ListOptions {
                limit: if limit > 0 { limit + 1 } else { 0 },
                source: source.clone(),
                ..Default::default()
            };
            if !all && source.is_none() {
                o.exclude_sources = ["cron", "webhook", "push", "kanban", "tool", "one-shot"]
                    .map(String::from)
                    .to_vec();
                o.min_message_count = 1;
            }
            let mut rows = store.list_sessions_rich(&o).unwrap_or_default();
            let truncated = limit > 0 && rows.len() as i64 > limit;
            rows.truncate(limit.max(0) as usize);
            if let Some(w) = workspace
                .as_deref()
                .map(str::to_lowercase)
                .filter(|w| !w.is_empty())
            {
                // ponytail: workspace key = recorded cwd (no git-root lookup), substring or basename match.
                rows.retain(|r| {
                    let cwd = g(r, "cwd").to_lowercase();
                    !cwd.is_empty()
                        && (cwd.contains(&w)
                            || cwd.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next()
                                == Some(w.as_str()))
                });
            }
            println!(
                "{}",
                list_text(
                    &rows,
                    truncated.then(|| format!("use --limit {} to see more", limit * 2)),
                    now
                )
            );
            0
        }
        SessionsCmd::Export {
            output,
            format,
            session_id,
            source,
            redact,
        } => export(
            &store,
            output.as_deref(),
            &format,
            session_id.as_deref(),
            source.as_deref(),
            redact,
        ),
        SessionsCmd::Delete { session_id, yes } => {
            let Some(id) = store.resolve_session_id(&session_id).ok().flatten() else {
                println!("No session '{session_id}'. Run: hermes-rs sessions list to find the id.");
                return 1;
            };
            match confirm(&format!("Delete session '{id}' and all its messages?"), yes) {
                None => return 1,
                Some(false) => {
                    println!("Cancelled.");
                    return 0;
                }
                Some(true) => {}
            }
            match mutate(home, &id, "delete", json!({})) {
                Ok(_) => {
                    println!("Deleted session '{id}'.");
                    0
                }
                Err(e) => {
                    println!("Cannot delete session '{id}': {e}");
                    1
                }
            }
        }
        SessionsCmd::Prune {
            older_than,
            dry_run,
            yes,
            ..
        } => {
            let days = match older_than.as_deref().map(parse_age_days) {
                Some(Some(d)) => d,
                Some(None) => {
                    println!(
                        "Error: --older-than '{}' is not a duration.",
                        older_than.unwrap_or_default()
                    );
                    return 2;
                }
                None => 90.0,
            };
            if dry_run {
                let cutoff = now - days * 86400.0;
                let o = ListOptions {
                    limit: 100_000,
                    include_children: true,
                    ..Default::default()
                };
                let rows: Vec<Record> = store
                    .list_sessions_rich(&o)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|r| {
                        r.get("ended_at").is_some_and(|v| !v.is_null())
                            && r.get("started_at")
                                .and_then(Value::as_f64)
                                .is_some_and(|s| s < cutoff)
                    })
                    .collect();
                println!(
                    "Would delete {} session(s) older than {days} day(s).",
                    rows.len()
                );
                return 0;
            }
            match confirm(
                &format!("Delete ended sessions older than {days} day(s)?"),
                yes,
            ) {
                None => return 1,
                Some(false) => {
                    println!("Cancelled.");
                    return 0;
                }
                Some(true) => {}
            }
            match owner(home, "sessions.prune", json!({"older_than_days": days})) {
                Ok(r) => {
                    println!("Deleted {} session(s).", r["removed"].as_i64().unwrap_or(0));
                    0
                }
                Err(e) => {
                    println!("Error: {e}");
                    1
                }
            }
        }
        SessionsCmd::Stats => {
            let total = store
                .session_count(&ListOptions {
                    include_children: true,
                    ..Default::default()
                })
                .unwrap_or(0);
            println!(
                "Total sessions: {total}\nTotal messages: {}",
                store.message_count(None).unwrap_or(0)
            );
            for src in ["cli", "telegram", "discord", "whatsapp", "slack"] {
                let c = store
                    .session_count(&ListOptions {
                        source: Some(src.into()),
                        include_children: true,
                        ..Default::default()
                    })
                    .unwrap_or(0);
                if c > 0 {
                    println!("  {src}: {c} sessions");
                }
            }
            if let Ok(m) = std::fs::metadata(home.join("state.db")) {
                println!(
                    "Database size: {:.1} MB",
                    m.len() as f64 / (1024.0 * 1024.0)
                );
            }
            0
        }
        SessionsCmd::Rename { session_id, title } => {
            let title = title.join(" ");
            if title.trim().is_empty() {
                println!("Error: title cannot be empty or whitespace-only.");
                return 1;
            }
            if title.contains('\n') {
                println!("Error: title cannot contain newlines.");
                return 1;
            }
            let Some(id) = store.resolve_session_id(&session_id).ok().flatten() else {
                println!("No session '{session_id}'. Run: hermes-rs sessions list to find the id.");
                return 1;
            };
            match mutate(home, &id, "title", json!({"title": title})) {
                Ok(_) => {
                    println!("Session '{id}' renamed to: {title}");
                    0
                }
                Err(e) => {
                    println!("Error: {e}");
                    1
                }
            }
        }
        SessionsCmd::Pin { session_ids } => pin(home, &store, session_ids, true),
        SessionsCmd::Unpin { session_ids } => pin(home, &store, session_ids, false),
    }
}

fn pin(home: &Path, store: &hermes_state::Store, ids: Vec<String>, on: bool) -> i32 {
    if ids.is_empty() {
        return 2;
    }
    let mut code = 0;
    for s in ids {
        let Some(id) = store.resolve_session_id(&s).ok().flatten() else {
            println!("No session '{s}'. Run: hermes-rs sessions list to find the id.");
            code = 1;
            continue;
        };
        match mutate(home, &id, "pin", json!({"pinned": on})) {
            Ok(_) => println!("{} {id}", if on { "Pinned" } else { "Unpinned" }),
            Err(e) => {
                println!("Error: {e}");
                code = 1;
            }
        }
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_time_buckets() {
        let now = 1_000_000.0;
        assert_eq!(relative_time(None, now), "?");
        assert_eq!(relative_time(Some(now - 10.0), now), "just now");
        assert_eq!(relative_time(Some(now - 300.0), now), "5m ago");
        assert_eq!(relative_time(Some(now - 7200.0), now), "2h ago");
        assert_eq!(relative_time(Some(now - 90_000.0), now), "yesterday");
        assert_eq!(relative_time(Some(now - 3.0 * 86400.0), now), "3d ago");
    }

    #[test]
    fn ages() {
        assert_eq!(parse_age_days("2d"), Some(2.0));
        assert_eq!(parse_age_days("12h"), Some(0.5));
        assert_eq!(parse_age_days("1w"), Some(7.0));
        assert_eq!(parse_age_days("30"), Some(30.0));
        assert_eq!(parse_age_days("x"), None);
    }

    #[test]
    fn list_layout_without_titles() {
        let mut r = Record::new();
        r.insert("id".into(), json!("s1"));
        r.insert("source".into(), json!("cli"));
        r.insert("preview".into(), json!("hello"));
        let t = list_text(&[r], None, 0.0);
        assert!(t.starts_with("Preview"));
        assert!(
            t.lines().nth(2).unwrap().ends_with("cli              s1"),
            "{t}"
        );
    }
}
