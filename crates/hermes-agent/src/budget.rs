//! Iteration budget (`agent/iteration_budget.py`) and the `agent.max_turns` parser
//! (`hermes_cli/config.py::resolve_turn_limit`).

use serde_json::Value;

/// `TURN_LIMIT_UNLIMITED` (`sys.maxsize`).
pub const TURN_LIMIT_UNLIMITED: u64 = i64::MAX as u64;

const UNLIMITED_SPELLINGS: &[&str] = &[
    "none",
    "null",
    "unlimited",
    "infinite",
    "infinity",
    "inf",
    "∞",
    "-1",
    "0",
];

/// `resolve_turn_limit`: normalize a raw `agent.max_turns` into an iteration cap (always ≥ 1).
pub fn resolve_turn_limit(raw: Option<&Value>, default: u64) -> u64 {
    let n: i64 = match raw {
        None | Some(Value::Null) | Some(Value::Bool(_)) => return default,
        Some(Value::Number(n)) => match n.as_i64() {
            Some(i) => i,
            None => n.as_f64().map_or(0, |f| f.trunc() as i64),
        },
        Some(Value::String(s)) => {
            let s = s.trim().to_lowercase();
            if s.is_empty() {
                return default;
            }
            if UNLIMITED_SPELLINGS.contains(&s.as_str()) {
                return TURN_LIMIT_UNLIMITED;
            }
            match s.parse::<i64>() {
                Ok(i) => i,
                Err(_) => match s.parse::<f64>() {
                    Ok(f) if f.is_finite() => f.trunc() as i64,
                    _ => return default,
                },
            }
        }
        Some(_) => return default,
    };
    if n <= 0 {
        TURN_LIMIT_UNLIMITED
    } else {
        n as u64
    }
}

/// `agent.max_turns` with the legacy root-level `max_turns` relocation (`_normalize_max_turns_config`).
pub fn max_turns_from_config(config: &hermes_core::Config) -> u64 {
    let raw = config
        .get("agent.max_turns")
        .or_else(|| config.get("max_turns"));
    resolve_turn_limit(raw, TURN_LIMIT_UNLIMITED)
}

/// `normalize_budget_warning_ratio`: a finite ratio strictly in (0, 1), else off.
pub fn normalize_budget_warning_ratio(v: Option<&Value>) -> Option<f64> {
    let r = match v? {
        Value::Number(n) => n.as_f64()?,
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    (r.is_finite() && r > 0.0 && r < 1.0).then_some(r)
}

/// Per-turn iteration counter (`IterationBudget`). The agent owns it; no lock needed.
#[derive(Debug, Clone)]
pub struct IterationBudget {
    pub max_total: u64,
    used: u64,
}

impl IterationBudget {
    pub fn new(max_total: u64) -> Self {
        IterationBudget { max_total, used: 0 }
    }

    /// Try to consume one iteration.
    pub fn consume(&mut self) -> bool {
        if self.used >= self.max_total {
            return false;
        }
        self.used += 1;
        true
    }

    /// Give one iteration back (restart that produced no assistant item).
    pub fn refund(&mut self) {
        self.used = self.used.saturating_sub(1);
    }

    pub fn used(&self) -> u64 {
        self.used
    }

    pub fn remaining(&self) -> u64 {
        self.max_total.saturating_sub(self.used)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn turn_limit_spellings() {
        let d = 7;
        for raw in [
            json!("none"),
            json!("Unlimited"),
            json!(" inf "),
            json!("∞"),
            json!("-1"),
            json!("0"),
            json!(0),
            json!(-5),
        ] {
            assert_eq!(
                resolve_turn_limit(Some(&raw), d),
                TURN_LIMIT_UNLIMITED,
                "{raw}"
            );
        }
        assert_eq!(resolve_turn_limit(None, d), d);
        assert_eq!(
            resolve_turn_limit(Some(&json!(true)), d),
            d,
            "bool is not an int"
        );
        assert_eq!(resolve_turn_limit(Some(&json!("")), d), d);
        assert_eq!(resolve_turn_limit(Some(&json!("abc")), d), d);
        assert_eq!(resolve_turn_limit(Some(&json!([1])), d), d);
        assert_eq!(resolve_turn_limit(Some(&json!(12)), d), 12);
        assert_eq!(resolve_turn_limit(Some(&json!("12.9")), d), 12);
        assert_eq!(resolve_turn_limit(Some(&json!(3.7)), d), 3);
    }

    #[test]
    fn warning_ratio_bounds() {
        assert_eq!(normalize_budget_warning_ratio(Some(&json!(0.8))), Some(0.8));
        for bad in [
            json!(0),
            json!(1),
            json!(1.5),
            json!(true),
            json!("x"),
            json!(null),
        ] {
            assert_eq!(normalize_budget_warning_ratio(Some(&bad)), None, "{bad}");
        }
    }

    #[test]
    fn budget_consume_refund() {
        let mut b = IterationBudget::new(2);
        assert!(b.consume() && b.consume() && !b.consume());
        b.refund();
        assert_eq!(b.remaining(), 1);
        assert!(b.consume());
    }
}
