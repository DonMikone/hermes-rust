//! `todo_list` (`tools/todo_tool.py`): in-memory, revisioned task list, one per agent.

use futures::FutureExt;
use serde_json::{Map, Value, json};

use crate::registry::tool_error;
use crate::spec::{ToolCtx, ToolResult};
use hermes_core::pyjson;

pub const VALID_STATUSES: [&str; 4] = ["pending", "in_progress", "completed", "cancelled"];
pub const MAX_TODO_CONTENT_CHARS: usize = 4000;
pub const MAX_TODO_ITEMS: usize = 256;
const TRUNCATION_MARKER: &str = "… [truncated]";
pub const TODO_INJECTION_HEADER: &str =
    "[Your active task list was preserved across context compression]";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TodoItem {
    pub id: String,
    pub content: String,
    pub status: String,
    pub parent: Option<String>,
}

impl TodoItem {
    pub fn to_value(&self) -> Value {
        let mut m = Map::new();
        m.insert("id".into(), self.id.clone().into());
        m.insert("content".into(), self.content.clone().into());
        m.insert("status".into(), self.status.clone().into());
        if let Some(p) = &self.parent {
            m.insert("parent".into(), p.clone().into());
        }
        Value::Object(m)
    }
}

/// Python `str(x).strip()` for a JSON field (missing → "").
fn field_str(item: &Map<String, Value>, key: &str) -> String {
    item.get(key)
        .map(pyjson::py_str)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

#[derive(Debug, Default, Clone)]
pub struct TodoStore {
    items: Vec<TodoItem>,
    revision: u64,
}

impl TodoStore {
    pub fn read(&self) -> Vec<TodoItem> {
        self.items.clone()
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    fn fresh_items(todos: &[Value]) -> Result<Vec<TodoItem>, String> {
        let items = dedupe_by_id(todos)
            .into_iter()
            .map(validate)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(normalize_order(items))
    }

    /// Replace (default) or merge by id; an invalid item leaves the list untouched.
    pub fn write(&mut self, todos: &[Value], merge: bool) -> Result<Vec<TodoItem>, String> {
        let before = self.items.clone();
        let res = if merge {
            self.merge(todos)
        } else {
            Self::fresh_items(todos).map(|i| self.items = i)
        };
        if let Err(e) = res {
            self.items = before;
            return Err(e);
        }
        self.settle();
        if self.items != before {
            self.revision += 1;
        }
        Ok(self.read())
    }

    fn settle(&mut self) {
        self.items.truncate(MAX_TODO_ITEMS);
        sanitize_parents(&mut self.items);
    }

    fn merge(&mut self, todos: &[Value]) -> Result<(), String> {
        for t in dedupe_by_id(todos) {
            let Some(obj) = t.as_object() else { continue };
            let item_id = field_str(obj, "id");
            if item_id.is_empty() {
                continue;
            }
            let Some(cur) = self.items.iter_mut().find(|i| i.id == item_id) else {
                let v = validate(t)?;
                self.items.push(v);
                continue;
            };
            if obj.get("content").is_some_and(hermes_core::config::truthy) {
                cur.content = cap_content(pyjson::py_str(&obj["content"]).trim());
            }
            if obj.get("status").is_some_and(hermes_core::config::truthy) {
                let s = pyjson::py_str(&obj["status"]).trim().to_lowercase();
                if VALID_STATUSES.contains(&s.as_str()) {
                    cur.status = s;
                }
            }
            if let Some(p) = obj.get("parent") {
                let p = if hermes_core::config::truthy(p) {
                    pyjson::py_str(p).trim().to_owned()
                } else {
                    String::new()
                };
                cur.parent = (!p.is_empty()).then_some(p);
            }
        }
        // First occurrence wins in the rebuild.
        let mut seen = std::collections::HashSet::new();
        let items = std::mem::take(&mut self.items)
            .into_iter()
            .filter(|i| seen.insert(i.id.clone()))
            .collect();
        self.items = normalize_order(items);
        Ok(())
    }

    /// Restore a trusted snapshot without manufacturing a new revision.
    pub fn restore(&mut self, todos: &[Value], revision: &Value) -> Result<Vec<TodoItem>, String> {
        self.items = Self::fresh_items(todos)?;
        self.settle();
        self.revision = match revision {
            Value::Number(n) => n.as_f64().map_or(0, |f| f.max(0.0) as u64),
            Value::String(s) => s.trim().parse::<i64>().map_or(0, |n| n.max(0) as u64),
            Value::Bool(b) => *b as u64,
            _ => 0,
        };
        Ok(self.read())
    }
}

fn cap_content(content: &str) -> String {
    let n = content.chars().count();
    if n > MAX_TODO_CONTENT_CHARS {
        let keep = MAX_TODO_CONTENT_CHARS - TRUNCATION_MARKER.chars().count();
        let mut s: String = content.chars().take(keep).collect();
        s.push_str(TRUNCATION_MARKER);
        s
    } else {
        content.to_owned()
    }
}

fn validate(item: &Value) -> Result<TodoItem, String> {
    let Some(obj) = item.as_object() else {
        return Ok(TodoItem {
            id: "?".into(),
            content: "(invalid item)".into(),
            status: "pending".into(),
            parent: None,
        });
    };
    let mut id = field_str(obj, "id");
    if id.is_empty() {
        id = "?".into();
    }
    let content = field_str(obj, "content");
    if content.is_empty() {
        return Err(format!(
            "Todo item '{id}' has empty or missing content. Each item must have a non-empty description."
        ));
    }
    let status = obj.get("status").map_or_else(
        || "pending".into(),
        |s| pyjson::py_str(s).trim().to_lowercase(),
    );
    let parent = if obj.get("parent").is_some_and(hermes_core::config::truthy) {
        field_str(obj, "parent")
    } else {
        String::new()
    };
    Ok(TodoItem {
        content: cap_content(&content),
        status: if VALID_STATUSES.contains(&status.as_str()) {
            status
        } else {
            "pending".into()
        },
        parent: (!parent.is_empty() && parent != id).then_some(parent),
        id,
    })
}

fn sanitize_parents(items: &mut [TodoItem]) {
    let ids: std::collections::HashSet<String> = items.iter().map(|i| i.id.clone()).collect();
    for item in items.iter_mut() {
        if item.parent.as_ref().is_some_and(|p| !ids.contains(p)) {
            item.parent = None;
        }
    }
    // by_id: last item with a given id (Python dict comprehension semantics).
    for start in 0..items.len() {
        let by_id = |items: &[TodoItem], id: &str| items.iter().rposition(|i| i.id == id);
        let mut walked: Vec<(String, usize)> = vec![(items[start].id.clone(), start)];
        let mut node = start;
        while let Some(parent) = items[node].parent.clone() {
            if let Some(&(_, idx)) = walked.iter().find(|(id, _)| *id == parent) {
                items[idx].parent = None;
                break;
            }
            let Some(next) = by_id(items, &parent) else {
                break;
            };
            node = next;
            let nid = items[node].id.clone();
            match walked.iter_mut().find(|(id, _)| *id == nid) {
                Some(slot) => slot.1 = node,
                None => walked.push((nid, node)),
            }
        }
    }
}

fn dedupe_by_id(todos: &[Value]) -> Vec<&Value> {
    let mut last: Vec<(String, usize)> = Vec::new();
    for (i, item) in todos.iter().enumerate() {
        let mut key = match item.as_object() {
            Some(o) => field_str(o, "id"),
            None => format!("__invalid_{i}"),
        };
        if key.is_empty() {
            key = "?".into();
        }
        match last.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = i,
            None => last.push((key, i)),
        }
    }
    let mut idx: Vec<usize> = last.into_iter().map(|(_, i)| i).collect();
    idx.sort_unstable();
    idx.into_iter().map(|i| &todos[i]).collect()
}

fn normalize_order(mut items: Vec<TodoItem>) -> Vec<TodoItem> {
    if items.iter().any(|i| i.parent.is_some()) {
        return items;
    }
    let Some(active) = items.iter().position(|i| i.status == "in_progress") else {
        return items;
    };
    let Some(first_pending) = items[..active].iter().position(|i| i.status == "pending") else {
        return items;
    };
    let it = items.remove(active);
    items.insert(first_pending, it);
    items
}

/// `todo_tool(todos, merge, store)`.
pub fn todo_tool(store: &mut TodoStore, todos: Option<&Value>, merge: bool) -> String {
    let items = match todos {
        None | Some(Value::Null) => store.read(),
        Some(Value::Array(list)) => match store.write(list, merge) {
            Ok(items) => items,
            Err(e) => return tool_error(&e),
        },
        Some(other) => {
            return tool_error(&format!(
                "todos must be a list, got {}",
                pyjson::py_type_name(other)
            ));
        }
    };
    let count = |s: &str| items.iter().filter(|i| i.status == s).count();
    let summary = json!({
        "total": items.len(),
        "pending": count("pending"),
        "in_progress": count("in_progress"),
        "completed": count("completed"),
        "cancelled": count("cancelled"),
    });
    pyjson::dumps(
        &json!({
            "todos": items.iter().map(TodoItem::to_value).collect::<Vec<_>>(),
            "revision": store.revision(),
            "summary": summary,
        }),
        pyjson::Style::UNICODE,
    )
}

pub(crate) fn handle(ctx: ToolCtx, args: Value) -> futures::future::BoxFuture<'static, ToolResult> {
    async move {
        let merge = args.get("merge").is_some_and(hermes_core::config::truthy);
        let mut store = ctx.todo.lock().map_err(|e| e.to_string())?;
        Ok(todo_tool(&mut store, args.get("todos"), merge))
    }
    .boxed()
}
