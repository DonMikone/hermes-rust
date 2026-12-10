//! Stdin / POST payload shape (`_payload_fields`, `_serialize_payload`) and Python `json.dumps`
//! byte formatting. Serialized straight from the borrowed kwargs: the conversation history in a
//! `pre_llm_call` payload is never copied.

use std::io;

use hermes_core::config::truthy;
use serde::Serialize;
use serde::ser::{SerializeMap, Serializer};
use serde_json::{Map, Value};

/// kwargs promoted to top-level payload keys; everything else lands under `extra`.
const TOP_LEVEL_PAYLOAD_KEYS: [&str; 4] = ["tool_name", "args", "session_id", "parent_session_id"];

/// The board task this execution owns (`delegation_context.owned_kanban_task`).
// ponytail: kanban is out of scope, so only the env side of the predicate (a delegated child never
// owns the task) is ported; upgrade when in-process kanban workers exist.
pub(crate) fn owned_kanban_task() -> String {
    if std::env::var_os("HERMES_DELEGATED_CHILD_CONTEXT").is_some_and(|v| !v.is_empty()) {
        return String::new();
    }
    std::env::var("HERMES_KANBAN_TASK")
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// Current directory as Python's `str(Path.cwd())`, `""` on error.
pub(crate) fn cwd() -> String {
    std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// One hook payload. Key order is wire order: `hook_event_name, [profile,] tool_name, tool_input,
/// session_id, cwd, profile, extra[, delivery_id, timestamp]` (outbound webhooks put `profile`
/// second; a dict update keeps its first position).
pub struct Payload<'a> {
    pub event: &'a str,
    pub kwargs: &'a Map<String, Value>,
    pub profile: &'a str,
    pub cwd: &'a str,
    /// `(delivery_id, timestamp)` for outbound webhook bodies.
    pub delivery: Option<(&'a str, &'a str)>,
}

struct Extra<'a>(&'a Map<String, Value>, String);

impl Serialize for Extra<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut m = s.serialize_map(None)?;
        for (k, v) in self.0 {
            if !TOP_LEVEL_PAYLOAD_KEYS.contains(&k.as_str()) {
                m.serialize_entry(k, v)?;
            }
        }
        m.serialize_entry("kanban_task_id", &self.1)?;
        m.end()
    }
}

impl Serialize for Payload<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let kw = self.kwargs;
        let mut m = s.serialize_map(None)?;
        m.serialize_entry("hook_event_name", self.event)?;
        if self.delivery.is_some() {
            m.serialize_entry("profile", self.profile)?;
        }
        m.serialize_entry("tool_name", kw.get("tool_name").unwrap_or(&Value::Null))?;
        let tool_input = kw
            .get("args")
            .filter(|a| a.is_object())
            .unwrap_or(&Value::Null);
        m.serialize_entry("tool_input", tool_input)?;
        let empty = Value::String(String::new());
        let session = [kw.get("session_id"), kw.get("parent_session_id")]
            .into_iter()
            .flatten()
            .find(|v| truthy(v))
            .unwrap_or(&empty);
        m.serialize_entry("session_id", session)?;
        m.serialize_entry("cwd", self.cwd)?;
        if self.delivery.is_none() {
            m.serialize_entry("profile", self.profile)?;
        }
        m.serialize_entry("extra", &Extra(kw, owned_kanban_task()))?;
        if let Some((id, ts)) = self.delivery {
            m.serialize_entry("delivery_id", id)?;
            m.serialize_entry("timestamp", ts)?;
        }
        m.end()
    }
}

/// Shell-hook stdin JSON (`_serialize_payload`).
pub fn serialize_payload(
    event: &str,
    kwargs: &Map<String, Value>,
    profile: &str,
    cwd: &str,
) -> String {
    py_dumps(&Payload {
        event,
        kwargs,
        profile,
        cwd,
        delivery: None,
    })
}

/// `json.dumps(v, ensure_ascii=False)`: `", "` and `": "` separators.
pub fn py_dumps<T: Serialize + ?Sized>(v: &T) -> String {
    let mut buf = Vec::with_capacity(256);
    let mut ser = serde_json::Serializer::with_formatter(&mut buf, PyFormatter);
    v.serialize(&mut ser)
        .expect("JSON values serialize infallibly");
    String::from_utf8(buf).expect("serde_json writes UTF-8")
}

struct PyFormatter;

impl serde_json::ser::Formatter for PyFormatter {
    fn begin_array_value<W: ?Sized + io::Write>(
        &mut self,
        w: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first { Ok(()) } else { w.write_all(b", ") }
    }
    fn begin_object_key<W: ?Sized + io::Write>(
        &mut self,
        w: &mut W,
        first: bool,
    ) -> io::Result<()> {
        if first { Ok(()) } else { w.write_all(b", ") }
    }
    fn begin_object_value<W: ?Sized + io::Write>(&mut self, w: &mut W) -> io::Result<()> {
        w.write_all(b": ")
    }
}
