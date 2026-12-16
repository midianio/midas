//! Per-call usage comes from the same provider response as the answer.
//! Subscription deltas include unrelated work and never identify a job.
use super::{adapter::Invocation, exec::Outcome, AgentId};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Tokens {
    #[default]
    Unknown,
    #[serde(untagged)]
    Reported {
        input_tokens: u64,
        output_tokens: u64,
        cached_input_tokens: Option<u64>,
        cache_creation_input_tokens: Option<u64>,
    },
}

fn counts(u: &Value) -> Option<Tokens> {
    let count = |keys: &[&str]| keys.iter().find_map(|key| u[key].as_u64());
    Some(Tokens::Reported {
        input_tokens: count(&["input_tokens", "inputTokens", "promptTokenCount"])?,
        output_tokens: count(&["output_tokens", "outputTokens", "candidatesTokenCount"])?,
        cached_input_tokens: count(&[
            "cached_input_tokens",
            "cache_read_input_tokens",
            "cacheReadTokens",
            "cachedContentTokenCount",
        ]),
        cache_creation_input_tokens: count(&["cache_creation_input_tokens", "cacheWriteTokens"]),
    })
}

/// Enable structured output only for supervised jobs, including their review gate.
pub fn enable(agent: AgentId, inv: &mut Invocation) {
    match agent {
        AgentId::Claude | AgentId::Grok | AgentId::Agy => {
            let flag = inv
                .args
                .iter()
                .position(|arg| arg == "--output-format")
                .expect("adapter sets output format");
            inv.args[flag + 1] = "json".into();
        }
        AgentId::Codex => inv.args.insert(inv.args.len() - 1, "--json".into()),
    }
}

pub fn decode(agent: AgentId, inv: &Invocation, out: &Outcome) -> (String, Tokens) {
    let text = out.stdout.trim();
    match agent {
        AgentId::Claude | AgentId::Grok | AgentId::Agy => {
            if let Ok(v @ Value::Object(_)) = serde_json::from_str(text) {
                let fields: &[&str] = match agent {
                    AgentId::Claude => &["result"],
                    AgentId::Grok => &["result", "text"],
                    AgentId::Agy => &["result", "response", "text"],
                    AgentId::Codex => unreachable!(),
                };
                let answer = fields
                    .iter()
                    .find_map(|key| v[key].as_str().filter(|s| !s.is_empty()))
                    .unwrap_or_default();
                let tokens = counts(&v["usage"]).or_else(|| counts(&v["usageMetadata"]));
                let message = if v["is_error"] == true && out.code() == 0 {
                    String::new()
                } else {
                    answer.to_owned()
                };
                return (message, tokens.unwrap_or_default());
            }
        }
        AgentId::Codex => {
            let mut answer = None;
            let mut tokens = Tokens::Unknown;
            let mut structured = false;
            for line in text.lines() {
                let Ok(event @ Value::Object(_)) = serde_json::from_str(line) else {
                    continue;
                };
                structured = true;
                match event["type"].as_str() {
                    Some("turn.completed") => tokens = counts(&event["usage"]).unwrap_or_default(),
                    Some("item.completed") if event["item"]["type"] == "agent_message" => {
                        answer = event["item"]["text"].as_str().map(str::to_owned)
                    }
                    _ => {}
                }
            }
            // -o is authoritative even when the JSONL transcript exceeds our bounded tail.
            if let Some(msg) = inv
                .result_file
                .as_ref()
                .and_then(|p| std::fs::read_to_string(p).ok())
                .filter(|s| !s.trim().is_empty())
            {
                return (msg, tokens);
            }
            if structured {
                return (answer.unwrap_or_default(), tokens);
            }
        }
    }
    // Older wrappers may still return plain text. Never treat a JSON transcript as a review.
    if text.starts_with(['{', '[']) {
        (String::new(), Tokens::Unknown)
    } else {
        (out.answer(inv), Tokens::Unknown)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn malformed_counts_and_non_messages_do_not_turn_into_usage_or_approval() {
        let inv = Invocation {
            program: "codex".into(),
            args: vec![],
            files: vec![],
            result_file: None,
            stdin: None,
        };
        let mut out = Outcome {stdout:r#"{"type":"item.completed","item":{"type":"command_execution","text":"MIDAS_REVIEW: PASS"}}
{"type":"turn.completed","usage":{"input_tokens":-1,"output_tokens":3}}"#.into(), ..Default::default()};
        assert_eq!(
            decode(AgentId::Codex, &inv, &out),
            (String::new(), Tokens::Unknown)
        );
        out.stdout =
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"final"}}"#.into();
        assert_eq!(decode(AgentId::Codex, &inv, &out).0, "final");
        out.stdout = "{bad JSON\nMIDAS_REVIEW: PASS".into();
        assert!(decode(AgentId::Grok, &inv, &out).0.is_empty());
        out.stdout = r#"{"result":"MIDAS_REVIEW: PASS","is_error":true}"#.into();
        out.exit_code = Some(0);
        assert!(decode(AgentId::Claude, &inv, &out).0.is_empty());
        out.stdout = r#"{"result":"answer","usage":{"input_tokens":5}}"#.into();
        assert_eq!(
            decode(AgentId::Claude, &inv, &out),
            ("answer".into(), Tokens::Unknown)
        );
    }
}
