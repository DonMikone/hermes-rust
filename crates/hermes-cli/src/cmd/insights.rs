//! `hermes-rs insights [--days N] [--source S]` (upstream `agent/insights.py::format_terminal`).
// ponytail: overview, models, platforms and top tools only; cost, skills, activity patterns and
// notable sessions are not rendered. Upgrade by porting the remaining `_compute_*` sections.

use crate::cli::InsightsArgs;
use std::path::Path;

#[derive(Default, Debug, PartialEq)]
pub(crate) struct Overview {
    pub(crate) sessions: i64,
    pub(crate) messages: i64,
    pub(crate) user_messages: i64,
    pub(crate) tool_calls: i64,
    pub(crate) input_tokens: i64,
    pub(crate) output_tokens: i64,
    pub(crate) hours: f64,
    pub(crate) start: Option<f64>,
    pub(crate) end: Option<f64>,
}

fn section(t: &str) -> Vec<String> {
    vec![format!("  {t}"), format!("  {}", "─".repeat(56))]
}

fn duration(secs: f64) -> String {
    let s = secs as i64;
    if s >= 3600 {
        format!("{}h {}m", s / 3600, s % 3600 / 60)
    } else if s >= 60 {
        format!("{}m", s / 60)
    } else {
        format!("{s}s")
    }
}

type Rows = (
    Overview,
    Vec<(String, i64, i64)>,
    Vec<(String, i64, i64, i64)>,
    Vec<(String, i64)>,
);

fn query(home: &Path, days: i64, source: Option<&str>) -> Option<Rows> {
    let store = crate::db::open_ro(home)?;
    let cutoff = hermes_core::now() - days as f64 * 86400.0;
    let src = source.unwrap_or("").to_string();
    store
        .read(|c| {
            let filt = "started_at >= ?1 AND (?2 = '' OR source = ?2)";
            let mut ov = Overview::default();
            c.query_row(
                &format!(
                    "SELECT COUNT(*), COALESCE(SUM(message_count),0), COALESCE(SUM(tool_call_count),0),
                     COALESCE(SUM(input_tokens),0), COALESCE(SUM(output_tokens),0),
                     COALESCE(SUM(CASE WHEN ended_at > started_at THEN ended_at - started_at ELSE 0 END),0),
                     MIN(started_at), MAX(started_at) FROM sessions WHERE {filt}"
                ),
                rusqlite::params![cutoff, src],
                |r| {
                    ov.sessions = r.get(0)?;
                    ov.messages = r.get(1)?;
                    ov.tool_calls = r.get(2)?;
                    ov.input_tokens = r.get(3)?;
                    ov.output_tokens = r.get(4)?;
                    ov.hours = r.get::<_, f64>(5)? / 3600.0;
                    ov.start = r.get(6)?;
                    ov.end = r.get(7)?;
                    Ok(())
                },
            )?;
            ov.user_messages = c.query_row(
                &format!("SELECT COUNT(*) FROM messages WHERE role = 'user' AND session_id IN (SELECT id FROM sessions WHERE {filt})"),
                rusqlite::params![cutoff, src],
                |r| r.get(0),
            )?;
            let collect3 = |sql: &str| -> rusqlite::Result<Vec<(String, i64, i64)>> {
                let mut st = c.prepare(sql)?;
                let rows = st.query_map(rusqlite::params![cutoff, src], |r| Ok((r.get::<_, Option<String>>(0)?.unwrap_or_default(), r.get(1)?, r.get(2)?)))?;
                rows.collect()
            };
            let models = collect3(&format!(
                "SELECT model, COUNT(*), COALESCE(SUM(input_tokens + output_tokens),0) FROM sessions
                 WHERE {filt} AND model IS NOT NULL AND model != '' GROUP BY model ORDER BY 3 DESC"
            ))?;
            let mut st = c.prepare(&format!(
                "SELECT source, COUNT(*), COALESCE(SUM(message_count),0), COALESCE(SUM(input_tokens + output_tokens),0)
                 FROM sessions WHERE {filt} GROUP BY source ORDER BY 2 DESC"
            ))?;
            let platforms = st
                .query_map(rusqlite::params![cutoff, src], |r| {
                    Ok((r.get::<_, Option<String>>(0)?.unwrap_or_default(), r.get(1)?, r.get(2)?, r.get(3)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut st = c.prepare(&format!(
                "SELECT tool_name, COUNT(*) FROM messages WHERE role = 'tool' AND tool_name IS NOT NULL
                 AND session_id IN (SELECT id FROM sessions WHERE {filt}) GROUP BY tool_name ORDER BY 2 DESC"
            ))?;
            let tools = st
                .query_map(rusqlite::params![cutoff, src], |r| Ok((r.get::<_, String>(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok((ov, models, platforms, tools))
        })
        .ok()
}

/// The terminal report.
pub(crate) fn report(home: &Path, days: i64, source: Option<&str>) -> String {
    let empty = || {
        let src = source
            .map(|s| format!(" (source: {s})"))
            .unwrap_or_default();
        format!("  No sessions found in the last {days} days{src}.")
    };
    let Some((o, models, platforms, tools)) = query(home, days, source) else {
        return empty();
    };
    if o.sessions == 0 {
        return empty();
    }
    let mut period = format!("Last {days} days");
    if let Some(s) = source {
        period.push_str(&format!(" ({s})"));
    }
    let padding = 58usize.saturating_sub(period.chars().count() + 2);
    let left = padding / 2;
    let mut l = vec![
        String::new(),
        "  ╔══════════════════════════════════════════════════════════╗".into(),
        "  ║                    📊 Hermes Insights                    ║".into(),
        format!(
            "  ║{} {period} {}║",
            " ".repeat(left),
            " ".repeat(padding - left)
        ),
        "  ╚══════════════════════════════════════════════════════════╝".into(),
        String::new(),
    ];
    if let (Some(s), Some(e)) = (o.start, o.end) {
        let f = |t: f64| {
            chrono::DateTime::from_timestamp(t as i64, 0)
                .map(|d| {
                    d.with_timezone(&chrono::Local)
                        .format("%b %d, %Y")
                        .to_string()
                })
                .unwrap_or_default()
        };
        l.push(format!("  Period: {} — {}", f(s), f(e)));
        l.push(String::new());
    }
    l.extend(section("📋 Overview"));
    l.push(format!(
        "  Sessions:          {:<12}  Messages:        {}",
        o.sessions,
        hermes_core::group_thousands(o.messages)
    ));
    l.push(format!(
        "  Tool calls:        {:<12}  User messages:   {}",
        hermes_core::group_thousands(o.tool_calls),
        hermes_core::group_thousands(o.user_messages)
    ));
    l.push(format!(
        "  Input tokens:      {:<12}  Output tokens:   {}",
        hermes_core::group_thousands(o.input_tokens),
        hermes_core::group_thousands(o.output_tokens)
    ));
    l.push(format!(
        "  Total tokens:      {}",
        hermes_core::group_thousands(o.input_tokens + o.output_tokens)
    ));
    if o.hours > 0.0 {
        l.push(format!(
            "  Active time:       ~{:<11}  Avg session:     ~{}",
            duration(o.hours * 3600.0),
            duration(o.hours * 3600.0 / o.sessions as f64)
        ));
    }
    l.push(format!(
        "  Avg msgs/session:  {:.1}",
        o.messages as f64 / o.sessions as f64
    ));
    l.push(String::new());
    if !models.is_empty() {
        l.extend(section("🤖 Models Used"));
        l.push(format!(
            "  {:<30} {:>8} {:>12}",
            "Model", "Sessions", "Tokens"
        ));
        for (m, s, t) in &models {
            l.push(format!(
                "  {:<30} {s:>8} {:>12}",
                m.chars().take(28).collect::<String>(),
                hermes_core::group_thousands(*t)
            ));
        }
        l.push(String::new());
    }
    if platforms.len() > 1 || platforms.first().is_some_and(|p| p.0 != "cli") {
        l.extend(section("📱 Platforms"));
        l.push(format!(
            "  {:<14} {:>8} {:>10} {:>14}",
            "Platform", "Sessions", "Messages", "Tokens"
        ));
        for (p, s, m, t) in &platforms {
            l.push(format!(
                "  {p:<14} {s:>8} {:>10} {:>14}",
                hermes_core::group_thousands(*m),
                hermes_core::group_thousands(*t)
            ));
        }
        l.push(String::new());
    }
    if !tools.is_empty() {
        let total: i64 = tools.iter().map(|t| t.1).sum();
        l.extend(section("🔧 Top Tools"));
        l.push(format!("  {:<28} {:>8} {:>8}", "Tool", "Calls", "%"));
        for (t, c) in tools.iter().take(15) {
            l.push(format!(
                "  {t:<28} {:>8} {:>7.1}%",
                hermes_core::group_thousands(*c),
                *c as f64 * 100.0 / total.max(1) as f64
            ));
        }
        if tools.len() > 15 {
            l.push(format!("  ... and {} more tools", tools.len() - 15));
        }
        l.push(String::new());
    }
    l.join("\n")
}

/// Entry.
pub(crate) fn run(home: &Path, a: InsightsArgs) -> i32 {
    if let Err(code) = crate::python_owner_guard(home) {
        return code;
    }
    println!("{}", report(home, a.days, a.source.as_deref()));
    0
}

#[cfg(test)]
mod tests {
    #[test]
    fn grouping_and_duration() {
        assert_eq!(super::duration(3720.0), "1h 2m");
        assert_eq!(super::duration(59.0), "59s");
    }
}
