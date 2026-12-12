//! Evidence for Lightweight's turn receipt. Model-supplied descriptions and
//! tool stdout are not proof that a validation step ran or passed.

use serde_json::Value;

#[derive(Default)]
pub(super) struct Evidence {
    edits: usize,
    writes: usize,
    exited_zero: usize,
    failed: usize,
    timed_out: usize,
    pending_check: bool,
    outcome_unobserved: usize,
}

impl Evidence {
    pub(super) fn started(&mut self, name: &str, args: &Value) {
        self.pending_check = name == "bash" && args["command"].as_str().is_some_and(known_check);
    }

    pub(super) fn ended(&mut self, event: &Value) {
        if event["ok"] == true && event["changed"] == true {
            match event["name"].as_str() {
                Some("edit") => self.edits += 1,
                Some("write") => self.writes += 1,
                _ => (),
            }
        }
        if event["name"] == "bash" && std::mem::take(&mut self.pending_check) {
            if event["timed_out"] == true {
                self.timed_out += 1;
            } else {
                match event["exit_code"].as_i64() {
                    Some(0) if event["ok"] == true => self.exited_zero += 1,
                    Some(code) if code != 0 => self.failed += 1,
                    _ => self.outcome_unobserved += 1,
                }
            }
        }
    }

    pub(super) fn receipt(&self) -> String {
        let changes = self.edits + self.writes;
        let mut parts = Vec::new();
        if changes > 0 {
            parts.push(format!(
                "{changes} file change{} via edit/write",
                plural(changes)
            ));
        }
        if self.exited_zero > 0 {
            parts.push(format!(
                "{} check{} exited 0",
                self.exited_zero,
                plural(self.exited_zero)
            ));
        }
        if self.failed > 0 {
            parts.push(format!(
                "{} check{} failed",
                self.failed,
                plural(self.failed)
            ));
        }
        if self.timed_out > 0 {
            parts.push(format!(
                "{} check{} timed out",
                self.timed_out,
                plural(self.timed_out)
            ));
        }
        let unknown = self.outcome_unobserved + usize::from(self.pending_check);
        if unknown > 0 {
            parts.push(format!(
                "{unknown} check outcome{} not observed",
                plural(unknown)
            ));
        }
        if self.exited_zero + self.failed + self.timed_out + unknown == 0 {
            parts.push("no recognized checks observed".into());
        }
        parts.join(" · ")
    }
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn known_check(command: &str) -> bool {
    // Limit this to direct, simple invocations. Not a shell parser; no attempt
    // to label a whole pipeline, script, command substitution or redirect.
    if command.is_empty()
        || !command.bytes().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(
                    c,
                    b' ' | b'\t' | b'-' | b'_' | b'.' | b'/' | b'=' | b'+' | b':' | b',' | b'@'
                )
        })
    {
        return false;
    }
    let tokens = command.split_ascii_whitespace().collect::<Vec<_>>();
    matches!(
        tokens.as_slice(),
        ["cargo", "test" | "check" | "clippy", ..]
            | ["go", "test", ..]
            | ["pytest", ..]
            | ["python" | "python3", "-m", "pytest" | "unittest", ..]
            | ["uv", "run", "pytest", ..]
            | ["npm", "test", ..]
            | ["rustfmt" | "ruff", "--check", ..]
            | ["ruff", "check", ..]
    )
}

pub(super) fn activity(name: &str, args: &Value) -> Option<String> {
    let path = || args["path"].as_str().unwrap_or(".");
    Some(match name {
        "read" => {
            let from = args["offset"].as_u64().unwrap_or(1).max(1);
            let count = args["limit"].as_u64().unwrap_or(200).clamp(1, 2000);
            format!(
                "Reading {}:{}–{}",
                path(),
                from,
                from.saturating_add(count - 1)
            )
        }
        "edit" => format!("Editing {}", path()),
        "write" => format!("Writing {}", path()),
        "find" | "grep" => {
            let pattern = args["pattern"].as_str().unwrap_or("*");
            format!("Searching {} for {pattern}", path())
        }
        "view_image" => format!("Opening image {}", path()),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lightweight_receipt_uses_execution_evidence_not_descriptions_or_stdout() {
        let mut e = Evidence::default();
        assert_eq!(e.receipt(), "no recognized checks observed");
        e.started(
            "bash",
            &json!({"description": "Running tests", "command": "echo tests passed"}),
        );
        e.ended(&json!({"name":"bash","ok":true,"exit_code":0}));
        e.ended(&json!({"name":"edit","ok":true,"changed":false}));
        e.ended(&json!({"name":"write","ok":false,"changed":true}));
        assert_eq!(e.receipt(), "no recognized checks observed");

        e.ended(&json!({"name":"edit","ok":true,"changed":true}));
        e.started("bash", &json!({"command":"cargo test --locked"}));
        assert!(e.receipt().contains("check outcome not observed"));
        e.ended(&json!({"name":"bash","ok":false,"exit_code":101}));
        assert_eq!(e.receipt(), "1 file change via edit/write · 1 check failed");
        e.started("bash", &json!({"command":"cargo test --locked"}));
        e.ended(&json!({"name":"bash","ok":true,"exit_code":0}));
        assert!(e.receipt().contains("1 check exited 0 · 1 check failed"));
        assert!(!known_check("cargo test && echo ok"));
        assert!(!known_check("pytest; true"));
    }

    #[test]
    fn lightweight_display_uses_typed_tool_arguments() {
        let args = json!({"path":"src/lib.rs","offset":40,"limit":31});
        assert_eq!(
            activity("read", &args).as_deref(),
            Some("Reading src/lib.rs:40–70")
        );
    }
}
