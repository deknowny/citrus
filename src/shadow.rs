//! Shadow of the kernel's later rules: beside a decision of the pool, the disk
//! gate, the device pool, the cleanup or the merge queue, the kernel is asked
//! the same (`kernel::asks`) and both answers go to `kernel-shadow-rules.jsonl`.
//! Nothing here changes a decision, and no error here reaches the caller.
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::PathBuf;

/// The rules in the order they may be handed to the kernel.
pub const RULES: &[&str] = &["claim", "disk", "device", "cleanup", "batch"];

fn path() -> PathBuf {
    crate::lanes::root().join("kernel-shadow-rules.jsonl")
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |time| time.as_secs_f64())
}

/// The kernel's answer, or nothing when it panicked: the caller has decided
/// already and goes on (an agent or the merge queue must not fall over it).
pub fn guarded<T>(ask: impl FnOnce() -> T) -> Option<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(ask)).ok()
}

/// One decision: what Citrus did, what the kernel says. `known` names a rule
/// the kernel does not have; `saw` is kept with a difference only.
pub fn record(rule: &str, did: &Value, kernel: &Value, known: Option<&str>, saw: Value) {
    let agree = did == kernel;
    let mut line = json!({
        "at": now(),
        "rule": rule,
        "did": did,
        "kernel": kernel,
        "agree": agree,
    });
    if !agree {
        line["known"] = json!(known);
        line["saw"] = saw;
    }
    let _ = std::fs::create_dir_all(crate::lanes::root());
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path())
    {
        let _ = file.write_all(format!("{line}\n").as_bytes());
    }
}

/// Per rule since `since`: agreements, differences with a known reason, and
/// those without one. A rule nobody recorded has zeros: that is no clean day.
pub fn summary(since: f64) -> Value {
    let text = std::fs::read_to_string(path()).unwrap_or_default();
    summarize(&text, since)
}

fn summarize(text: &str, since: f64) -> Value {
    let lines: Vec<Value> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| line["at"].as_f64().is_some_and(|at| at >= since))
        .collect();
    let rules: BTreeMap<&str, Value> = RULES
        .iter()
        .map(|rule| {
            let mine: Vec<&Value> = lines.iter().filter(|line| line["rule"] == *rule).collect();
            let differ: Vec<&Value> = mine
                .iter()
                .copied()
                .filter(|line| line["agree"] == false)
                .collect();
            let mut known = BTreeMap::<&str, usize>::new();
            for reason in differ.iter().filter_map(|line| line["known"].as_str()) {
                *known.entry(reason).or_default() += 1;
            }
            let unexplained: Vec<&Value> = differ
                .iter()
                .copied()
                .filter(|line| line["known"].is_null())
                .collect();
            let row = json!({
                "decisions": mine.len(),
                "agree": mine.len() - differ.len(),
                "known": known,
                "unexplained": unexplained.len(),
                "last_unexplained": unexplained.iter().rev().take(3).collect::<Vec<_>>(),
            });
            (*rule, row)
        })
        .collect();
    json!(rules)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_panic_of_the_kernel_stays_in_the_shadow() {
        assert_eq!(guarded(|| 7), Some(7));
        assert_eq!(
            guarded(|| -> i32 { panic!("the kernel's own check") }),
            None
        );
    }

    #[test]
    fn the_summary_counts_each_rule_apart() {
        let line = |at: f64, rule: &str, agree: bool, known: Option<&str>| {
            json!({"at": at, "rule": rule, "agree": agree, "known": known}).to_string()
        };
        let text = [
            line(1.0, "claim", false, None),
            line(10.0, "claim", true, None),
            line(11.0, "claim", false, Some("budget")),
            line(12.0, "batch", false, None),
            "half a line".to_owned(),
        ]
        .join("\n");
        let sum = summarize(&text, 5.0);
        assert_eq!(sum["claim"]["decisions"], 2);
        assert_eq!(sum["claim"]["agree"], 1);
        assert_eq!(sum["claim"]["known"]["budget"], 1);
        assert_eq!(sum["claim"]["unexplained"], 0);
        assert_eq!(sum["batch"]["unexplained"], 1);
        assert_eq!(sum["device"]["decisions"], 0);
    }
}
