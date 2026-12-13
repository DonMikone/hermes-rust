//! Document text extraction for `read_file` (`tools/read_extract.py`): notebooks, DOCX, XLSX
//! and SQLite like upstream's in-house extractors; PDF (`pdf-extract`), legacy/other
//! spreadsheets (`calamine`), PPTX, OpenDocument, EPUB and RTF stand in for upstream's
//! firecrawl-anydoc. All formats are parsed in-process from bytes.

use std::io::{Cursor, Read};

use quick_xml::events::Event;
use serde_json::Value;

/// `EXTRACTABLE_EXTENSIONS` ∪ `ANYDOC_EXTENSIONS` handled here.
const EXTENSIONS: &[&str] = &[
    ".ipynb", ".docx", ".xlsx", ".db", ".sqlite", ".sqlite3", ".docm", ".pptx", ".pptm", ".ppsx",
    ".ppsm", ".xls", ".xlsm", ".xlsb", ".odt", ".ods", ".odp", ".rtf", ".epub", ".pdf",
];
pub const MAX_DOCUMENT_BYTES: u64 = 50 * 1024 * 1024;
const MAX_XLSX_ROWS_PER_SHEET: usize = 5000;
const MAX_XLSX_COLS: usize = 256;

pub fn is_extractable_document(path: &str) -> bool {
    EXTENSIONS.contains(&super::safety::splitext_lower(path).as_str())
}

/// Binary container formats (errors surface; `.ipynb` falls through to a text read).
pub fn is_binary_document(path: &str) -> bool {
    let e = super::safety::splitext_lower(path);
    is_extractable_document(path) && e != ".ipynb"
}

/// `extract_document_bytes`: `Err` is the `ExtractionError` text.
pub fn extract(data: &[u8], path: &str) -> Result<String, String> {
    if data.len() as u64 > MAX_DOCUMENT_BYTES {
        return Err(format!(
            "Document too large to convert ({} bytes, limit is {})",
            hermes_core::group_thousands(data.len() as u64),
            hermes_core::group_thousands(MAX_DOCUMENT_BYTES)
        ));
    }
    match super::safety::splitext_lower(path).as_str() {
        ".ipynb" => notebook(data),
        ".docx" | ".docm" => docx(data),
        ".xlsx" => xlsx(data),
        ".db" | ".sqlite" | ".sqlite3" => sqlite(data),
        ".pdf" => pdf(data),
        ".xls" | ".xlsm" | ".xlsb" | ".ods" => calamine_sheets(data),
        ".pptx" | ".pptm" | ".ppsx" | ".ppsm" => pptx(data),
        ".odt" | ".odp" => odf(data),
        ".epub" => epub(data),
        ".rtf" => rtf(data),
        _ => Err(format!("Unsupported document type: '{path}'")),
    }
}

fn joined(lines: &[String], empty: &str) -> Result<String, String> {
    if !lines.iter().any(|l| !l.trim().is_empty()) {
        return Err(empty.into());
    }
    Ok(format!("{}\n", lines.join("\n").trim_end_matches('\n')))
}

// ── Minimal namespace-agnostic XML tree ──────────────────────────────────

#[derive(Debug, Default)]
struct Node {
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<Child>,
}

#[derive(Debug)]
enum Child {
    Node(Node),
    Text(String),
}

impl Node {
    fn attr(&self, local: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == local || k.rsplit(':').next() == Some(local))
            .map(|(_, v)| v.as_str())
    }
    fn nodes(&self) -> impl Iterator<Item = &Node> {
        self.children.iter().filter_map(|c| {
            if let Child::Node(n) = c {
                Some(n)
            } else {
                None
            }
        })
    }
    /// Pre-order descendants (self included) with this local name.
    fn iter<'a>(&'a self, name: &'a str, out: &mut Vec<&'a Node>) {
        if self.name == name {
            out.push(self);
        }
        for n in self.nodes() {
            n.iter(name, out);
        }
    }
    fn all<'a>(&'a self, name: &'a str) -> Vec<&'a Node> {
        let mut v = Vec::new();
        self.iter(name, &mut v);
        v
    }
    fn text(&self) -> String {
        self.children
            .iter()
            .filter_map(|c| {
                if let Child::Text(t) = c {
                    Some(t.as_str())
                } else {
                    None
                }
            })
            .collect()
    }
    fn find_text(&self, name: &str) -> Option<String> {
        self.nodes().find(|n| n.name == name).map(Node::text)
    }
}

fn local(name: &[u8]) -> String {
    let s = String::from_utf8_lossy(name);
    s.rsplit(':').next().unwrap_or(&s).to_owned()
}

fn parse_xml(data: &[u8], part: &str) -> Result<Node, String> {
    let text = String::from_utf8_lossy(data);
    if text.contains("<!ENTITY") {
        return Err(format!("Refused XML (entity declarations) in {part}"));
    }
    let mut r = quick_xml::Reader::from_str(&text);
    let mut stack: Vec<Node> = vec![Node {
        name: "#root".into(),
        ..Default::default()
    }];
    loop {
        match r.read_event() {
            Ok(Event::Start(e)) => {
                let attrs = e
                    .attributes()
                    .flatten()
                    .map(|a| {
                        (
                            AsRef::<str>::as_ref(&a.key).to_owned(),
                            a.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                                .map(|v| v.into_owned())
                                .unwrap_or_default(),
                        )
                    })
                    .collect();
                stack.push(Node {
                    name: local(AsRef::<str>::as_ref(&e.name()).as_bytes()),
                    attrs,
                    children: vec![],
                });
            }
            Ok(Event::Empty(e)) => {
                let attrs = e
                    .attributes()
                    .flatten()
                    .map(|a| {
                        (
                            AsRef::<str>::as_ref(&a.key).to_owned(),
                            a.normalized_value(quick_xml::XmlVersion::Implicit1_0)
                                .map(|v| v.into_owned())
                                .unwrap_or_default(),
                        )
                    })
                    .collect();
                let n = Node {
                    name: local(AsRef::<str>::as_ref(&e.name()).as_bytes()),
                    attrs,
                    children: vec![],
                };
                if let Some(top) = stack.last_mut() {
                    top.children.push(Child::Node(n));
                }
            }
            Ok(Event::End(_)) => {
                if stack.len() > 1 {
                    let n = stack.pop().unwrap_or_default();
                    if let Some(top) = stack.last_mut() {
                        top.children.push(Child::Node(n));
                    }
                }
            }
            Ok(Event::Text(t)) => {
                let s = t.xml10_content().into_owned();
                if let Some(top) = stack.last_mut() {
                    top.children.push(Child::Text(s));
                }
            }
            Ok(Event::CData(t)) => {
                if let Some(top) = stack.last_mut() {
                    top.children.push(Child::Text(t.into_inner().into_owned()));
                }
            }
            Ok(Event::GeneralRef(r)) => {
                let name = r.into_inner();
                let resolved = match name.as_ref() {
                    "amp" => Some("&".to_owned()),
                    "lt" => Some("<".to_owned()),
                    "gt" => Some(">".to_owned()),
                    "quot" => Some("\"".to_owned()),
                    "apos" => Some("'".to_owned()),
                    n => n
                        .strip_prefix("#x")
                        .or_else(|| n.strip_prefix("#X"))
                        .and_then(|h| u32::from_str_radix(h, 16).ok())
                        .or_else(|| n.strip_prefix('#').and_then(|d| d.parse().ok()))
                        .and_then(char::from_u32)
                        .map(String::from),
                };
                if let (Some(t), Some(top)) = (resolved, stack.last_mut()) {
                    top.children.push(Child::Text(t));
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(e) => return Err(format!("Malformed XML in {part}: {e}")),
        }
    }
    let mut root = stack.into_iter().next().unwrap_or_default();
    Ok(root
        .children
        .drain(..)
        .find_map(|c| {
            if let Child::Node(n) = c {
                Some(n)
            } else {
                None
            }
        })
        .unwrap_or_default())
}

/// Decompressed-size caps: a zip bomb must fail the read, not abort the
/// process on allocation failure. ponytail: fixed caps, raise if real documents hit them.
const MAX_ZIP_PART_BYTES: u64 = 50 * 1024 * 1024;
const MAX_ZIP_TOTAL_BYTES: u64 = 200 * 1024 * 1024;

struct Zip(zip::ZipArchive<Cursor<Vec<u8>>>, u64);

impl Zip {
    fn open(data: &[u8], kind: &str) -> Result<Zip, String> {
        zip::ZipArchive::new(Cursor::new(data.to_vec()))
            .map(|z| Zip(z, 0))
            .map_err(|e| format!("Not a valid {kind}: {e}"))
    }
    /// `Ok(None)` when the part is missing or unreadable; `Err` when it is too large.
    fn read(&mut self, name: &str) -> Result<Option<Vec<u8>>, String> {
        let Ok(f) = self.0.by_name(name) else {
            return Ok(None);
        };
        let cap = MAX_ZIP_PART_BYTES.min(MAX_ZIP_TOTAL_BYTES - self.1);
        let too_large = || format!("Document part {name} is too large to extract");
        if f.size() > cap {
            return Err(too_large());
        }
        let mut v = Vec::new();
        if f.take(cap + 1).read_to_end(&mut v).is_err() {
            return Ok(None);
        }
        if v.len() as u64 > cap {
            return Err(too_large());
        }
        self.1 += v.len() as u64;
        Ok(Some(v))
    }
    fn xml(&mut self, name: &str) -> Result<Node, String> {
        let d = self.read(name)?.ok_or_else(|| format!("Missing {name}"))?;
        parse_xml(&d, name)
    }
    fn xml_opt(&mut self, name: &str) -> Result<Node, String> {
        Ok(self
            .read(name)?
            .and_then(|d| parse_xml(&d, name).ok())
            .unwrap_or_default())
    }
    fn names(&self) -> Vec<String> {
        self.0
            .file_names()
            .filter_map(|n| n.ok().map(|n| n.into_owned()))
            .collect()
    }
}

// ── Notebook ─────────────────────────────────────────────────────────────

fn source_text(v: &Value) -> String {
    match v {
        Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
        Value::String(s) => s.clone(),
        _ => String::new(),
    }
}

fn clean_stream(text: &str) -> String {
    let stripped = crate::terminal::strip_ansi(text).replace("\r\n", "\n");
    stripped
        .split('\n')
        .map(|line| line.split('\r').rfind(|f| !f.is_empty()).unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
}

fn human_size(n: usize) -> String {
    if n >= 1024 {
        format!("{} KB", ((n as f64) / 1024.0).round() as u64)
    } else {
        format!("{n} B")
    }
}

fn base64_bytes(p: &str) -> usize {
    let clean: String = p
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
        .collect();
    let pad = clean.len() - clean.trim_end_matches('=').len();
    ((clean.len() * 3) / 4).saturating_sub(pad.min(2))
}

fn output_text(o: &Value) -> String {
    let Some(o) = o.as_object() else {
        return String::new();
    };
    let otype = o.get("output_type").and_then(Value::as_str).unwrap_or("");
    match otype {
        "stream" => {
            let b = clean_stream(&source_text(o.get("text").unwrap_or(&Value::Null)));
            if b.trim().is_empty() {
                String::new()
            } else {
                b
            }
        }
        "error" | "pyerr" => {
            let tb = o
                .get("traceback")
                .and_then(Value::as_array)
                .map(|a| {
                    clean_stream(
                        &a.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join("\n"),
                    )
                })
                .unwrap_or_default();
            let header = format!(
                "Error: {}: {}",
                o.get("ename").and_then(Value::as_str).unwrap_or(""),
                o.get("evalue").and_then(Value::as_str).unwrap_or("")
            );
            let header = header.trim_end_matches([':', ' ']);
            format!("{header}\n{tb}").trim_end().to_owned()
        }
        "execute_result" | "display_data" | "pyout" => {
            let mut data: Vec<(String, Value)> = match o.get("data").and_then(Value::as_object) {
                Some(d) => d.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                None => {
                    let mut d = Vec::new();
                    if let Some(t) = o.get("text").filter(|t| t.is_string() || t.is_array()) {
                        d.push(("text/plain".to_owned(), t.clone()));
                    }
                    for (k, mime) in [
                        ("png", "image/png"),
                        ("jpeg", "image/jpeg"),
                        ("svg", "image/svg+xml"),
                        ("html", "text/html"),
                    ] {
                        if let Some(v) = o.get(k) {
                            d.push((mime.to_owned(), v.clone()));
                        }
                    }
                    d
                }
            };
            let get = |data: &Vec<(String, Value)>, m: &str| {
                data.iter().find(|(k, _)| k == m).map(|(_, v)| v.clone())
            };
            if get(&data, "application/vnd.jupyter.widget-view+json").is_some() {
                return "[interactive widget — omitted]".into();
            }
            for mime in ["text/plain", "text/markdown"] {
                if let Some(v) = get(&data, mime) {
                    let b = clean_stream(&source_text(&v));
                    if !b.trim().is_empty() {
                        return b;
                    }
                }
            }
            for (mime, v) in &data {
                if mime.starts_with("image/") {
                    return format!(
                        "[{mime} output — {}, omitted]",
                        human_size(base64_bytes(&source_text(v)))
                    );
                }
            }
            if let Some(h) = get(&data, "text/html") {
                return format!(
                    "[text/html output — {} chars, omitted]",
                    hermes_core::group_thousands(source_text(&h).chars().count() as u64)
                );
            }
            let names: Vec<String> = data.drain(..).map(|(k, _)| k).collect();
            format!(
                "[{} output — omitted]",
                if names.is_empty() {
                    "unknown".into()
                } else {
                    names.join(", ")
                }
            )
        }
        _ => String::new(),
    }
}

fn notebook(data: &[u8]) -> Result<String, String> {
    let text = String::from_utf8_lossy(data);
    let nb: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("Not a valid notebook: {e}"))?;
    let Some(nb) = nb.as_object() else {
        return Err("Notebook root is not an object".into());
    };
    let cells: Vec<&Value> = match nb.get("cells").and_then(Value::as_array) {
        Some(c) => c.iter().collect(),
        None => nb
            .get("worksheets")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|w| w.get("cells").and_then(Value::as_array))
            .flatten()
            .collect(),
    };
    if cells.is_empty() {
        return Err("Notebook contains no cells".into());
    }
    let mut counts = [0usize; 3];
    let mut out: Vec<String> = Vec::new();
    for cell in cells {
        let typ = cell.get("cell_type").and_then(Value::as_str).unwrap_or("");
        let (idx, label) = match typ {
            "markdown" => (0, "Markdown"),
            "code" => (1, "Code"),
            "raw" => (2, "Raw"),
            _ => continue,
        };
        counts[idx] += 1;
        let suffix = if typ != "raw" {
            format!(" {}", counts[idx])
        } else {
            String::new()
        };
        out.push(format!("# ── {label} cell{suffix} ──"));
        out.push(
            source_text(cell.get("source").unwrap_or(&Value::Null))
                .trim_end_matches('\n')
                .to_owned(),
        );
        out.push(String::new());
        if typ == "code" {
            let outputs = cell.get("outputs").and_then(Value::as_array);
            let rendered: Vec<String> = outputs
                .into_iter()
                .flatten()
                .map(output_text)
                .filter(|s| !s.is_empty())
                .collect();
            let mut joined = rendered.join("\n");
            if joined.chars().count() > 20_000 {
                let omitted = joined.chars().count() - 20_000;
                joined = joined.chars().take(20_000).collect::<String>()
                    + &format!(
                        "\n… [{} output chars truncated]",
                        hermes_core::group_thousands(omitted as u64)
                    );
            }
            if !joined.is_empty() {
                out.push(format!("# ── Output (cell {}) ──", counts[idx]));
                out.push(joined.trim_end_matches('\n').to_owned());
                out.push(String::new());
            }
        }
    }
    joined(&out, "Notebook contains no readable cells")
}

// ── OOXML ────────────────────────────────────────────────────────────────

fn docx_para_text(p: &Node, out: &mut String) {
    for c in &p.children {
        match c {
            Child::Node(n) if n.name == "rt" => {}
            Child::Node(n) if n.name == "t" => out.push_str(&n.text()),
            Child::Node(n) if n.name == "tab" => out.push('\t'),
            Child::Node(n) if n.name == "br" || n.name == "cr" => out.push('\n'),
            Child::Node(n) => docx_para_text(n, out),
            Child::Text(_) => {}
        }
    }
}

fn docx(data: &[u8]) -> Result<String, String> {
    let mut z = Zip::open(data, "DOCX")?;
    let root = z.xml("word/document.xml")?;
    let mut lines = Vec::new();
    for p in root.all("p") {
        let mut t = String::new();
        docx_para_text(p, &mut t);
        lines.extend(t.split('\n').map(str::to_owned));
    }
    joined(&lines, "DOCX contains no extractable text")
}

fn xlsx_string_text(item: &Node) -> String {
    item.nodes()
        .filter(|c| c.name == "t" || c.name == "r")
        .map(|c| {
            if c.name == "t" {
                c.text()
            } else {
                c.find_text("t").unwrap_or_default()
            }
        })
        .collect()
}

fn col_index(r: &str) -> usize {
    r.chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .fold(0usize, |acc, c| {
            acc * 26 + (c.to_ascii_uppercase() as usize - 'A' as usize + 1)
        })
        .saturating_sub(1)
}

fn xlsx(data: &[u8]) -> Result<String, String> {
    let mut z = Zip::open(data, "XLSX")?;
    let names = z.names();
    let shared: Vec<String> = z
        .xml_opt("xl/sharedStrings.xml")?
        .all("si")
        .into_iter()
        .map(xlsx_string_text)
        .collect();
    let rels_root = z.xml_opt("xl/_rels/workbook.xml.rels")?;
    let rels: Vec<(String, String)> = rels_root
        .all("Relationship")
        .into_iter()
        .filter_map(|r| {
            Some((
                r.attr("Id")?.to_owned(),
                r.attr("Target").unwrap_or("").to_owned(),
            ))
        })
        .collect();
    let wb = z.xml("xl/workbook.xml")?;
    let mut out = Vec::new();
    for sheet in wb.all("sheet") {
        let rid = sheet
            .attrs
            .iter()
            .find(|(k, _)| k.ends_with(":id"))
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        let target = rels
            .iter()
            .find(|(id, _)| id == rid)
            .map(|(_, t)| t.trim_start_matches('/'))
            .unwrap_or("");
        let raw = if target.starts_with("xl/") {
            target.to_owned()
        } else {
            format!("xl/{target}")
        };
        let part = super::safety::normpath(std::path::Path::new(&raw))
            .to_string_lossy()
            .into_owned();
        if matches!(sheet.attr("state"), Some("hidden" | "veryHidden")) || !names.contains(&part) {
            continue;
        }
        let Some(bytes) = z.read(&part)? else {
            continue;
        };
        let Ok(root) = parse_xml(&bytes, &part) else {
            continue;
        };
        let mut rows: Vec<Vec<String>> = Vec::new();
        for row in root.all("row").into_iter().take(MAX_XLSX_ROWS_PER_SHEET) {
            let mut cells: Vec<(usize, String)> = Vec::new();
            let mut max_col: isize = -1;
            for cell in row.all("c") {
                let col = cell
                    .attr("r")
                    .filter(|r| !r.is_empty())
                    .map_or((max_col + 1) as usize, col_index);
                if col < MAX_XLSX_COLS {
                    cells.push((col, cell_value(cell, &shared)));
                    max_col = max_col.max(col as isize);
                }
            }
            rows.push(
                (0..=max_col)
                    .map(|i| {
                        cells
                            .iter()
                            .rev()
                            .find(|(c, _)| *c == i as usize)
                            .map(|(_, v)| v.clone())
                            .unwrap_or_default()
                    })
                    .collect(),
            );
        }
        while rows
            .last()
            .is_some_and(|r| !r.iter().any(|v| !v.trim().is_empty()))
        {
            rows.pop();
        }
        out.push(format!(
            "# ── Sheet: {} ──",
            sheet.attr("name").unwrap_or("Sheet")
        ));
        if rows.is_empty() {
            out.push("(empty)".into());
        } else {
            out.extend(rows.iter().map(|r| r.join("\t")));
        }
        out.push(String::new());
    }
    joined(&out, "XLSX has no visible sheets with content")
}

fn cell_value(cell: &Node, shared: &[String]) -> String {
    let value = cell.find_text("v").unwrap_or_default();
    match cell.attr("t").unwrap_or("") {
        "s" => value
            .trim()
            .parse::<usize>()
            .ok()
            .and_then(|i| shared.get(i).cloned())
            .unwrap_or_default(),
        "inlineStr" => cell
            .nodes()
            .find(|n| n.name == "is")
            .map(xlsx_string_text)
            .unwrap_or_default(),
        "b" => {
            if matches!(value.trim(), "1" | "true" | "TRUE") {
                "TRUE".into()
            } else {
                "FALSE".into()
            }
        }
        "e" => {
            if value.is_empty() {
                "#ERROR".into()
            } else {
                value
            }
        }
        _ => value,
    }
}

fn pptx(data: &[u8]) -> Result<String, String> {
    let mut z = Zip::open(data, "PPTX")?;
    let mut slides: Vec<(usize, String)> = z
        .names()
        .into_iter()
        .filter_map(|n| {
            let num = n
                .strip_prefix("ppt/slides/slide")?
                .strip_suffix(".xml")?
                .parse()
                .ok()?;
            Some((num, n))
        })
        .collect();
    slides.sort();
    let mut out = Vec::new();
    for (num, name) in slides {
        let root = z.xml(&name)?;
        out.push(format!("# ── Slide {num} ──"));
        for p in root.all("p") {
            let t: String = p.all("t").into_iter().map(Node::text).collect();
            if !t.trim().is_empty() {
                out.push(t);
            }
        }
        out.push(String::new());
    }
    joined(&out, "PPTX contains no extractable text")
}

fn odf_text(n: &Node, out: &mut String) {
    for c in &n.children {
        match c {
            Child::Text(t) => out.push_str(t),
            Child::Node(k) if k.name == "tab" => out.push('\t'),
            Child::Node(k) if k.name == "line-break" => out.push('\n'),
            Child::Node(k) if k.name == "s" => {
                out.push_str(&" ".repeat(k.attr("c").and_then(|c| c.parse().ok()).unwrap_or(1)))
            }
            Child::Node(k) => odf_text(k, out),
        }
    }
}

fn odf(data: &[u8]) -> Result<String, String> {
    let mut z = Zip::open(data, "OpenDocument")?;
    let root = z.xml("content.xml")?;
    let mut lines = Vec::new();
    // Document order: one walk collecting p/h.
    fn walk<'a>(n: &'a Node, out: &mut Vec<&'a Node>) {
        for k in n.nodes() {
            if k.name == "p" || k.name == "h" {
                out.push(k);
            } else {
                walk(k, out);
            }
        }
    }
    let mut paras = Vec::new();
    walk(&root, &mut paras);
    for p in paras {
        let mut t = String::new();
        odf_text(p, &mut t);
        lines.extend(t.split('\n').map(str::to_owned));
    }
    joined(&lines, "Document contains no extractable text")
}

fn html_text(n: &Node, out: &mut String) {
    for c in &n.children {
        match c {
            Child::Text(t) => out.push_str(t),
            Child::Node(k) if matches!(k.name.as_str(), "script" | "style" | "head") => {}
            Child::Node(k) => {
                let block = matches!(
                    k.name.as_str(),
                    "p" | "div"
                        | "br"
                        | "li"
                        | "h1"
                        | "h2"
                        | "h3"
                        | "h4"
                        | "h5"
                        | "h6"
                        | "tr"
                        | "section"
                );
                html_text(k, out);
                if block {
                    out.push('\n');
                }
            }
        }
    }
}

fn epub(data: &[u8]) -> Result<String, String> {
    let mut z = Zip::open(data, "EPUB")?;
    let container = z.xml("META-INF/container.xml")?;
    let opf_path = container
        .all("rootfile")
        .first()
        .and_then(|r| r.attr("full-path"))
        .ok_or("Missing rootfile in META-INF/container.xml")?
        .to_owned();
    let opf = z.xml(&opf_path)?;
    let base = std::path::Path::new(&opf_path)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let manifest: Vec<(String, String)> = opf
        .all("item")
        .into_iter()
        .filter_map(|i| Some((i.attr("id")?.to_owned(), i.attr("href")?.to_owned())))
        .collect();
    let mut out = Vec::new();
    for itemref in opf.all("itemref") {
        let Some(href) = itemref
            .attr("idref")
            .and_then(|id| manifest.iter().find(|(i, _)| i == id))
            .map(|(_, h)| h.clone())
        else {
            continue;
        };
        let part = if base.is_empty() {
            href
        } else {
            format!("{base}/{href}")
        };
        let Some(bytes) = z.read(&part)? else {
            continue;
        };
        let Ok(doc) = parse_xml(&bytes, &part) else {
            continue;
        };
        let mut t = String::new();
        html_text(&doc, &mut t);
        out.extend(
            t.lines()
                .map(|l| l.trim().to_owned())
                .filter(|l| !l.is_empty()),
        );
        out.push(String::new());
    }
    joined(&out, "EPUB contains no extractable text")
}

fn pdf(data: &[u8]) -> Result<String, String> {
    let text = std::panic::catch_unwind(|| pdf_extract::extract_text_from_mem(data))
        .map_err(|_| "PDF parser failed".to_owned())?
        .map_err(|e| format!("PDF extraction failed: {e}"))?;
    let lines: Vec<String> = text.lines().map(str::to_owned).collect();
    // ponytail: no hosted OCR of scanned pages; an image-only PDF reports no text layer.
    joined(
        &lines,
        "PDF has no extractable text layer (scanned/image-only pages need OCR)",
    )
}

fn calamine_sheets(data: &[u8]) -> Result<String, String> {
    use calamine::Reader;
    let mut wb = calamine::open_workbook_auto_from_rs(Cursor::new(data.to_vec()))
        .map_err(|e| format!("Not a valid spreadsheet: {e}"))?;
    let mut out = Vec::new();
    for name in wb.sheet_names().clone() {
        let Ok(range) = wb.worksheet_range(&name) else {
            continue;
        };
        out.push(format!("# ── Sheet: {name} ──"));
        let rows: Vec<String> = range
            .rows()
            .take(MAX_XLSX_ROWS_PER_SHEET)
            .map(|r| {
                r.iter()
                    .take(MAX_XLSX_COLS)
                    .map(|c| c.to_string())
                    .collect::<Vec<_>>()
                    .join("\t")
            })
            .collect();
        if rows.iter().all(|r| r.trim().is_empty()) {
            out.push("(empty)".into());
        } else {
            out.extend(rows);
        }
        out.push(String::new());
    }
    joined(&out, "Spreadsheet has no sheets with content")
}

/// Plain-text RTF: drop groups that are not body text, control words and braces.
fn rtf(data: &[u8]) -> Result<String, String> {
    let s = String::from_utf8_lossy(data);
    if !s.starts_with("{\\rtf") {
        return Err("Not a valid RTF document".into());
    }
    let mut out = String::new();
    let mut skip_depth: Option<usize> = None;
    let mut depth = 0usize;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' => depth += 1,
            '}' => {
                if skip_depth == Some(depth) {
                    skip_depth = None;
                }
                depth = depth.saturating_sub(1);
            }
            '\\' => {
                let mut word = String::new();
                while let Some(&n) = chars.peek() {
                    if n.is_ascii_alphabetic() {
                        word.push(n);
                        chars.next();
                    } else {
                        break;
                    }
                }
                if word.is_empty() {
                    match chars.next() {
                        Some('\'') => {
                            let hex: String = chars.by_ref().take(2).collect();
                            if skip_depth.is_none()
                                && let Ok(b) = u8::from_str_radix(&hex, 16)
                            {
                                out.push(b as char);
                            }
                        }
                        Some('*') => skip_depth = skip_depth.or(Some(depth)),
                        Some(other) if skip_depth.is_none() && "\\{}".contains(other) => {
                            out.push(other)
                        }
                        _ => {}
                    }
                    continue;
                }
                let mut num = String::new();
                while let Some(&n) = chars.peek() {
                    if n.is_ascii_digit() || (n == '-' && num.is_empty()) {
                        num.push(n);
                        chars.next();
                    } else {
                        break;
                    }
                }
                if chars.peek() == Some(&' ') {
                    chars.next();
                }
                if matches!(
                    word.as_str(),
                    "fonttbl" | "colortbl" | "stylesheet" | "info" | "pict" | "header" | "footer"
                ) {
                    skip_depth = skip_depth.or(Some(depth));
                }
                if skip_depth.is_none() {
                    match word.as_str() {
                        "par" | "line" => out.push('\n'),
                        "tab" => out.push('\t'),
                        "u" => {
                            if let Some(ch) = num.parse::<i32>().ok().and_then(|n| {
                                char::from_u32(if n < 0 { (n + 65536) as u32 } else { n as u32 })
                            }) {
                                out.push(ch);
                            }
                            if chars
                                .peek()
                                .is_some_and(|c| *c != '\\' && *c != '{' && *c != '}')
                            {
                                chars.next();
                            }
                        }
                        _ => {}
                    }
                }
            }
            '\r' | '\n' => {}
            other if skip_depth.is_none() && depth > 0 => out.push(other),
            _ => {}
        }
    }
    let lines: Vec<String> = out.lines().map(str::to_owned).collect();
    joined(&lines, "RTF contains no extractable text")
}

// ── SQLite ───────────────────────────────────────────────────────────────

fn sqlite_cell(v: rusqlite::types::ValueRef) -> String {
    use rusqlite::types::ValueRef;
    let text = match v {
        ValueRef::Null => return "NULL".into(),
        ValueRef::Blob(b) => return format!("<blob {} bytes>", b.len()),
        ValueRef::Integer(i) => i.to_string(),
        ValueRef::Real(f) => hermes_core::pyjson::py_float(f),
        ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
    };
    let text = text.replace('|', "\\|").replace('\n', " ");
    if text.chars().count() <= 80 {
        text
    } else {
        text.chars().take(79).collect::<String>() + "…"
    }
}

fn sqlite(data: &[u8]) -> Result<String, String> {
    if !data.starts_with(b"SQLite format 3\x00") {
        return Err("not a SQLite database (magic bytes do not match)".into());
    }
    let dir = tempfile_dir()?;
    let path = dir.join("db.sqlite");
    std::fs::write(&path, data).map_err(|e| e.to_string())?;
    let res = sqlite_render(&path);
    let _ = std::fs::remove_dir_all(&dir);
    res
}

fn tempfile_dir() -> Result<std::path::PathBuf, String> {
    let d = std::env::temp_dir().join(format!(
        "hermes-extract-{}-{}",
        std::process::id(),
        uuid_like()
    ));
    std::fs::create_dir_all(&d).map_err(|e| e.to_string())?;
    Ok(d)
}

fn uuid_like() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    format!(
        "{:x}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    )
}

fn sqlite_render(path: &std::path::Path) -> Result<String, String> {
    let fail = |e: rusqlite::Error| format!("SQLite read failed: {e}");
    let con =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(fail)?;
    let mut stmt = con
        .prepare("SELECT type, name, sql FROM sqlite_master WHERE sql IS NOT NULL ORDER BY type DESC, name")
        .map_err(fail)?;
    let objs: Vec<(String, String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map_err(fail)?
        .collect::<Result<_, _>>()
        .map_err(fail)?;
    let tables: Vec<&(String, String, String)> = objs.iter().filter(|o| o.0 == "table").collect();
    let others: Vec<&(String, String, String)> = objs.iter().filter(|o| o.0 != "table").collect();
    let mut out = vec![
        "# SQLite database".to_owned(),
        String::new(),
        format!(
            "{} table(s), {} index/view/trigger(s)",
            tables.len(),
            others.len()
        ),
    ];
    for (_, name, sql) in tables.iter().take(200).map(|t| (&t.0, &t.1, &t.2)) {
        let quoted = format!("\"{}\"", name.replace('"', "\"\""));
        let count: i64 = con
            .query_row(&format!("SELECT COUNT(*) FROM {quoted}"), [], |r| r.get(0))
            .map_err(fail)?;
        out.push(String::new());
        out.push(format!(
            "## {name}  ({} rows)",
            hermes_core::group_thousands(count.max(0) as u64)
        ));
        out.push(sql.trim().to_owned());
        let mut st = con
            .prepare(&format!("SELECT * FROM {quoted} LIMIT 5"))
            .map_err(fail)?;
        let cols: Vec<String> = st.column_names().map(str::to_owned).collect();
        let mut rows = st.query([]).map_err(fail)?;
        let mut rendered = Vec::new();
        while let Some(row) = rows.next().map_err(fail)? {
            let cells: Vec<String> = (0..cols.len())
                .map(|i| row.get_ref(i).map(sqlite_cell).unwrap_or_default())
                .collect();
            rendered.push(format!("| {} |", cells.join(" | ")));
        }
        if !rendered.is_empty() {
            out.push(format!("| {} |", cols.join(" | ")));
            out.push(format!("|{}", "---|".repeat(cols.len())));
            out.extend(rendered);
        }
    }
    if tables.len() > 200 {
        out.push(format!("\n... {} more tables omitted", tables.len() - 200));
    }
    if !others.is_empty() {
        out.push(String::new());
        out.push("## Indexes / views / triggers".into());
        out.extend(others.iter().map(|o| format!("- {} {}", o.0, o.1)));
    }
    out.push(String::new());
    out.push(
        "Query it with the terminal: sqlite3 <path> 'SELECT ...'  (or Python's sqlite3 module)."
            .into(),
    );
    Ok(out.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn zip_of(parts: &[(&str, &str)]) -> Vec<u8> {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut buf);
            for (name, body) in parts {
                w.start_file(*name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                w.write_all(body.as_bytes()).unwrap();
            }
            w.finish().unwrap();
        }
        buf.into_inner()
    }

    #[test]
    fn zip_bomb_part_is_rejected() {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut w = zip::ZipWriter::new(&mut buf);
            w.start_file(
                "word/document.xml",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            let chunk = vec![b' '; 1 << 20];
            for _ in 0..=MAX_ZIP_PART_BYTES >> 20 {
                w.write_all(&chunk).unwrap();
            }
            w.finish().unwrap();
        }
        let data = buf.into_inner();
        assert!(data.len() < 1 << 20);
        let e = extract(&data, "x.docx").unwrap_err();
        assert!(e.contains("too large"), "{e}");
    }

    #[test]
    fn docx_paragraphs_tabs_breaks() {
        let doc = r#"<w:document xmlns:w="w"><w:body><w:p><w:r><w:t>Hello</w:t><w:tab/><w:t>World</w:t></w:r></w:p><w:p><w:r><w:t>a</w:t><w:br/><w:t>b</w:t></w:r></w:p></w:body></w:document>"#;
        let data = zip_of(&[("word/document.xml", doc)]);
        assert_eq!(extract(&data, "x.docx").unwrap(), "Hello\tWorld\na\nb\n");
    }

    #[test]
    fn xlsx_shared_strings_and_sheets() {
        let wb = r#"<workbook xmlns:r="r"><sheets><sheet name="Data" r:id="rId1"/><sheet name="Hidden" state="hidden" r:id="rId2"/></sheets></workbook>"#;
        let rels = r#"<Relationships><Relationship Id="rId1" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Target="worksheets/sheet2.xml"/></Relationships>"#;
        let sst = r#"<sst><si><t>name</t></si><si><t>bob</t></si></sst>"#;
        let sheet = r#"<worksheet><sheetData><row><c r="A1" t="s"><v>0</v></c><c r="C1"><v>3</v></c></row><row><c r="A2" t="s"><v>1</v></c><c r="B2" t="b"><v>1</v></c></row></sheetData></worksheet>"#;
        let data = zip_of(&[
            ("xl/workbook.xml", wb),
            ("xl/_rels/workbook.xml.rels", rels),
            ("xl/sharedStrings.xml", sst),
            ("xl/worksheets/sheet1.xml", sheet),
            ("xl/worksheets/sheet2.xml", sheet),
        ]);
        assert_eq!(
            extract(&data, "x.xlsx").unwrap(),
            "# ── Sheet: Data ──\nname\t\t3\nbob\tTRUE\n"
        );
    }

    #[test]
    fn pptx_and_odt_and_epub() {
        let slide =
            r#"<p:sld xmlns:a="a" xmlns:p="p"><a:p><a:r><a:t>Title</a:t></a:r></a:p></p:sld>"#;
        let data = zip_of(&[("ppt/slides/slide1.xml", slide)]);
        assert_eq!(
            extract(&data, "deck.pptx").unwrap(),
            "# ── Slide 1 ──\nTitle\n"
        );
        let content = r#"<office:document-content xmlns:text="t" xmlns:office="o"><office:body><text:h>Head</text:h><text:p>a<text:tab/>b</text:p></office:body></office:document-content>"#;
        assert_eq!(
            extract(&zip_of(&[("content.xml", content)]), "x.odt").unwrap(),
            "Head\na\tb\n"
        );
        let container =
            r#"<container><rootfiles><rootfile full-path="OEBPS/c.opf"/></rootfiles></container>"#;
        let opf = r#"<package><manifest><item id="c1" href="ch1.xhtml"/></manifest><spine><itemref idref="c1"/></spine></package>"#;
        let ch = r#"<html><head><title>x</title></head><body><p>Chapter one</p></body></html>"#;
        let e = zip_of(&[
            ("META-INF/container.xml", container),
            ("OEBPS/c.opf", opf),
            ("OEBPS/ch1.xhtml", ch),
        ]);
        assert_eq!(extract(&e, "b.epub").unwrap(), "Chapter one\n");
    }

    #[test]
    fn notebook_cells_and_outputs() {
        let nb = serde_json::json!({"cells": [
            {"cell_type": "markdown", "source": ["# T"]},
            {"cell_type": "code", "source": "print(1)", "outputs": [{"output_type": "stream", "text": ["1\n"]}]}
        ]});
        let out = extract(nb.to_string().as_bytes(), "n.ipynb").unwrap();
        assert_eq!(
            out,
            "# ── Markdown cell 1 ──\n# T\n\n# ── Code cell 1 ──\nprint(1)\n\n# ── Output (cell 1) ──\n1\n"
        );
    }

    #[test]
    fn sqlite_overview_and_rtf() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("t.db");
        let c = rusqlite::Connection::open(&p).unwrap();
        c.execute_batch("CREATE TABLE t (a INTEGER, b TEXT); INSERT INTO t VALUES (1, 'x|y');")
            .unwrap();
        drop(c);
        let out = extract(&std::fs::read(&p).unwrap(), "t.db").unwrap();
        assert!(out.contains("## t  (1 rows)\nCREATE TABLE t (a INTEGER, b TEXT)\n| a | b |\n|---|---|\n| 1 | x\\|y |"));
        assert!(
            extract(b"not sqlite", "x.db")
                .unwrap_err()
                .contains("magic bytes")
        );
        let r = extract(
            br"{\rtf1\ansi{\fonttbl{\f0 Arial;}}\f0 Hello\par World}",
            "a.rtf",
        )
        .unwrap();
        assert_eq!(r, "Hello\nWorld\n");
    }

    #[test]
    fn corrupt_zip_reports_kind() {
        assert!(
            extract(b"nope", "x.docx")
                .unwrap_err()
                .starts_with("Not a valid DOCX")
        );
    }
}
