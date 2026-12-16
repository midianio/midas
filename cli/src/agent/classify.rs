//! Zero-latency task classification: which kind of work a prompt is, and how well each agent fits
//! it. Pure regex — `explain` and `run` never spend a model call deciding where to route.
//!
//! Ported from `air`, with its keyword misrouting fixed: a bare "current", "latest", "today",
//! "quick" or "fast" is ordinary English, not a request for web search or a one-liner. Web and
//! quick-task signals now need an actual web/one-liner phrase, are read from the prompt only
//! (never from piped context), and bug-fix phrasing is recognized as engineering work.

use super::AgentId;
use regex::Regex;
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Task {
    DeepCode,
    Research,
    UiDesign,
    QuickWeb,
    General,
}

impl Task {
    pub fn as_str(self) -> &'static str {
        match self {
            Task::DeepCode => "deep_code",
            Task::Research => "research",
            Task::UiDesign => "ui_design",
            Task::QuickWeb => "quick_web",
            Task::General => "general",
        }
    }

    /// Base fit per agent, 0.0–1.0, in `[claude, codex, grok, agy]` order.
    fn affinities(self) -> [f64; 4] {
        match self {
            Task::DeepCode => [0.95, 0.90, 0.62, 0.72],
            Task::Research => [0.72, 0.66, 0.58, 0.95],
            Task::UiDesign => [0.80, 0.95, 0.66, 0.72],
            Task::QuickWeb => [0.64, 0.84, 0.94, 0.72],
            Task::General => [0.75, 0.75, 0.75, 0.75],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Classification {
    pub task: Task,
    pub affinities: BTreeMap<AgentId, f64>,
    pub signals: Vec<String>,
    pub confidence: f64,
    pub prompt_chars: usize,
    pub context_chars: usize,
}

/// Route a panel by the first known focus. Custom names retain the question's fit.
impl Classification {
    pub fn focus(&mut self, lenses: &[String]) {
        for lens in lenses {
            let task = match lens.as_str() {
                "arch" | "security" | "simplicity" | "testing" | "perf" => Task::DeepCode,
                "ux" | "product" => Task::UiDesign,
                "docs" | "mechanics" | "alternatives" | "risks" => Task::Research,
                _ => continue,
            };
            self.task = task;
            self.affinities = affinity_map(task.affinities());
            break;
        }
    }
}

struct Rule {
    re: Regex,
    task: Task,
    weight: f64,
    label: &'static str,
    /// Matched against the prompt only — piped context (a diff, a log) says nothing about intent.
    prompt_only: bool,
}

fn rules() -> &'static [Rule] {
    static RULES: OnceLock<Vec<Rule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let r = |pat: &str, task, weight, label, prompt_only| Rule {
            re: Regex::new(&format!("(?i){pat}")).expect("classifier rule compiles"),
            task,
            weight,
            label,
            prompt_only,
        };
        use Task::*;
        vec![
            // --- deep_code ---
            r(r"\b(refactor|architect(?:ure)?|migrate|migration|code\s+review|pr\s+review|review\s+this\s+(?:pr|diff|code))\b", DeepCode, 2.6, "architecture/refactoring", false),
            r(r"\b(debug|race\s+condition|deadlock|memory\s+leak|segfault|undefined\s+behavior|root\s+cause|stack\s*trace|traceback|flaky\s+test)\b", DeepCode, 2.4, "deep debugging", false),
            r(r"\b(security\s+audit|vulnerability|sql\s+injection|xss|csrf|penetration|threat\s+model)\b", DeepCode, 2.3, "security review", false),
            // "fix the current login redirect bug": fix … bug/regression/crash within one clause.
            r(r"\bfix(?:es|ed|ing)?\b[^.\n]{0,80}\b(bugs?|regressions?|crash(?:es)?|errors?|failures?|failing|broken|issues?)\b", DeepCode, 2.4, "bug fix", true),
            r(r"\b(unit\s+tests?|integration\s+tests?|test\s+suite|pytest|jest|vitest|cargo\s+test|type\s*check|borrow\s+checker|generics|lifetime)\b", DeepCode, 1.8, "testing/types", false),
            r(r"\b(implement|optimize\s+query|schema\s+design|state\s+machine|concurrency|async\s+pipeline)\b", DeepCode, 1.7, "software engineering", false),
            // --- research / long context ---
            r(r"\b(entire\s+codebase|whole\s+repo(?:sitory)?|across\s+all\s+files|codebase\s+(?:overview|map|audit)|summarize\s+(?:all|these|the)\s+(?:files|logs|docs|transcript))\b", Research, 2.7, "large-context synthesis", false),
            r(r"\b(android|kotlin|jetpack\s+compose|gradle|emulator|apk|aab|google\s+cloud|gcp|firebase|bigquery|vertex|flutter)\b", Research, 2.3, "Google/Android ecosystem", false),
            r(r"\b(pdf|screenshot|diagram|video|audio|multimodal|ocr)\b", Research, 2.0, "multimodal input", true),
            r(r"\b(research|deep\s+dive|literature|compare\s+options|trade-?offs|design\s+doc|rfc|specification|roadmap|plan\s+out|brainstorm)\b", Research, 1.9, "research/planning", true),
            r(r"\b(analyze\s+(?:these\s+)?logs|parse\s+transcript|write\s+docs|explain\s+how\s+this\s+project\s+works)\b", Research, 1.8, "log/doc analysis", true),
            // --- ui_design ---
            r(r"\b(ui|ux|redesign|restyle|layout|css|tailwind|figma|mockup|landing\s+page|dark\s+mode|responsive|typography|settings\s+panel|design\s+system|visual\s+design|look\s+and\s+feel)\b", UiDesign, 2.4, "UI/design work", true),
            // --- quick_web: needs a real web or one-liner phrase ---
            r(r"\b(search\s+(?:the\s+)?web|look\s+up\s+online|news|trending|twitter|x\.com|released\s+recently|what(?:'s|\s+is)\s+new\s+in|latest\s+(?:version|release|news)\s+of|current\s+(?:events|price|version\s+of))\b", QuickWeb, 2.8, "web/current-events", true),
            r(r"\b(one-?liner|bash\s+command|shell\s+command|jq\s+filter|regex\s+for|cron\s+expression|curl\s+command)\b", QuickWeb, 2.2, "quick CLI/one-liner", true),
            r(r"\b(prototype|scaffold|boilerplate|stub\s+out|mock\s+data|draft\s+an?\s+email|fix\s+(?:a\s+|the\s+)?typo|rename\s+this)\b", QuickWeb, 1.9, "rapid build/scaffolding", true),
            r(r"\b(what\s+does\s+.{1,60}?\s+mean|how\s+do\s+i\s+(?:run|install|kill|find|check|list)|tl;?dr)\b", QuickWeb, 1.7, "quick Q&A", true),
        ]
    })
}

fn hints() -> &'static [(Regex, AgentId)] {
    static HINTS: OnceLock<Vec<(Regex, AgentId)>> = OnceLock::new();
    HINTS.get_or_init(|| {
        let h = |pat: &str, id| {
            (
                Regex::new(&format!("(?i){pat}")).expect("hint compiles"),
                id,
            )
        };
        vec![
            h(r"\b(?:use|ask)\s+claude\b", AgentId::Claude),
            h(r"\b(?:use|ask)\s+codex\b", AgentId::Codex),
            h(r"\b(?:use|ask)\s+grok\b", AgentId::Grok),
            h(
                r"\b(?:use|ask)\s+(?:agy|gemini|antigravity)\b",
                AgentId::Agy,
            ),
        ]
    })
}

fn affinity_map(values: [f64; 4]) -> BTreeMap<AgentId, f64> {
    AgentId::ALL.into_iter().zip(values).collect()
}

/// Classify `prompt` (the instruction) plus optional piped `context` (a diff, a log, a file).
pub fn classify(prompt: &str, context: &str) -> Classification {
    let prompt = prompt.trim();
    let prompt_chars = prompt.chars().count();
    let context_chars = context.chars().count();
    let total = prompt_chars + context_chars;

    if total == 0 {
        return Classification {
            task: Task::General,
            affinities: affinity_map(Task::General.affinities()),
            signals: vec!["empty prompt".into()],
            confidence: 0.35,
            prompt_chars,
            context_chars,
        };
    }

    // A bounded sample of the context keeps a huge pipe instant.
    let sample_end = context
        .char_indices()
        .nth(4000)
        .map_or(context.len(), |(i, _)| i);
    let with_context = format!("{prompt}\n{}", &context[..sample_end]);

    let mut scores: BTreeMap<Task, f64> = BTreeMap::new();
    let mut signals: Vec<String> = Vec::new();
    for rule in rules() {
        let haystack = if rule.prompt_only {
            prompt
        } else {
            &with_context
        };
        if rule.re.is_match(haystack) {
            *scores.entry(rule.task).or_default() += rule.weight;
            if !signals.iter().any(|s| s == rule.label) {
                signals.push(rule.label.to_string());
            }
        }
    }

    if total >= 12_000 {
        *scores.entry(Task::Research).or_default() += 3.0;
        signals.push(format!("very large context ({total} chars)"));
    } else if total >= 5_000 {
        *scores.entry(Task::Research).or_default() += 1.6;
        signals.push(format!("large context ({total} chars)"));
    }

    static HUNK: OnceLock<Regex> = OnceLock::new();
    static SOURCE: OnceLock<Regex> = OnceLock::new();
    let hunk = HUNK.get_or_init(|| Regex::new(r"(?m)^@@ -\d+(?:,\d+)? \+\d+(?:,\d+)? @@").unwrap());
    let source = SOURCE
        .get_or_init(|| Regex::new(r"\.(py|rs|ts|tsx|svelte|go|cpp|c|java|kt|sql)\b").unwrap());
    if with_context.contains("diff --git") || hunk.is_match(&with_context) {
        *scores.entry(Task::DeepCode).or_default() += 2.0;
        signals.push("git diff detected".into());
    } else if prompt.contains("```") || source.is_match(prompt) {
        *scores.entry(Task::DeepCode).or_default() += 1.1;
        signals.push("code/source file reference".into());
    }

    let total_signal: f64 = scores.values().sum();
    let (task, mut affinities, mut confidence) = if total_signal <= 0.0 {
        signals.push("general task".into());
        (Task::General, affinity_map(Task::General.affinities()), 0.4)
    } else {
        // Highest score wins; BTreeMap order (DeepCode first) breaks ties deterministically.
        let (task, top) = scores.iter().fold((Task::General, 0.0), |best, (t, s)| {
            if *s > best.1 {
                (*t, *s)
            } else {
                best
            }
        });
        // Blend affinities by each category's share of the signal.
        let mut blended = [0.0; 4];
        for (t, s) in &scores {
            let share = s / total_signal;
            for (slot, base) in blended.iter_mut().zip(t.affinities()) {
                *slot += share * base;
            }
        }
        let confidence =
            (0.45 + 0.35 * (top / total_signal) + 0.05 * total_signal.min(4.0)).min(0.95);
        (task, affinity_map(blended), confidence)
    };

    // "use codex" / "ask gemini" in the prompt is a strong soft hint (`--agent` is the hard one).
    if let Some((_, hinted)) = hints().iter().find(|(re, _)| re.is_match(prompt)) {
        for (id, a) in affinities.iter_mut() {
            *a = if id == hinted { 1.0 } else { a.min(0.45) };
        }
        signals.push(format!("explicit mention: {hinted}"));
        confidence = confidence.max(0.92);
    }

    Classification {
        task,
        affinities,
        signals,
        confidence,
        prompt_chars,
        context_chars,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn best(c: &Classification) -> AgentId {
        *c.affinities
            .iter()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .unwrap()
            .0
    }

    /// Regression from air: this exact prompt classified as quick web work (grok 0.94, claude 0.64).
    #[test]
    fn a_bug_fix_mentioning_current_is_engineering_work() {
        let c = classify("fix the current login redirect bug in the auth flow", "");
        assert_eq!(c.task, Task::DeepCode, "{:?}", c.signals);
        assert_eq!(best(&c), AgentId::Claude);
        assert!(c.affinities[&AgentId::Claude] > c.affinities[&AgentId::Grok]);
    }

    #[test]
    fn everyday_words_are_not_web_or_quick_signals() {
        for prompt in [
            "update the current user model to store the latest login timestamp",
            "make today's report generation fast and add a quick sanity check to the parser module",
            "the current implementation of the scheduler is slow; implement a faster queue",
        ] {
            let c = classify(prompt, "");
            assert_ne!(c.task, Task::QuickWeb, "{prompt}: {:?}", c.signals);
        }
    }

    #[test]
    fn real_web_and_one_liner_requests_still_route_quick() {
        for prompt in [
            "search the web for what's new in rust 1.95",
            "give me a bash command to count lines in every .log file",
            "what is the latest version of tokio",
        ] {
            let c = classify(prompt, "");
            assert_eq!(c.task, Task::QuickWeb, "{prompt}: {:?}", c.signals);
            assert_eq!(best(&c), AgentId::Grok);
        }
    }

    /// air scanned piped stdin for web/quick keywords; a log line saying "latest" is not intent.
    #[test]
    fn piped_context_does_not_supply_intent_keywords() {
        let log = "INFO fetching latest news from twitter quickly\n".repeat(20);
        let c = classify("why does this job fail", &log);
        assert_ne!(c.task, Task::QuickWeb, "{:?}", c.signals);
    }

    #[test]
    fn a_piped_diff_is_deep_code() {
        let diff = "diff --git a/src/x.rs b/src/x.rs\n@@ -1,2 +1,3 @@\n fn main() {}\n";
        let c = classify("review this", diff);
        assert_eq!(c.task, Task::DeepCode);
        assert!(c.signals.iter().any(|s| s == "git diff detected"));
    }

    #[test]
    fn ui_work_prefers_codex() {
        let c = classify("redesign this settings panel so it feels less flat", "");
        assert_eq!(c.task, Task::UiDesign);
        assert_eq!(best(&c), AgentId::Codex);
    }

    #[test]
    fn large_context_and_android_lean_to_gemini() {
        let c = classify("summarize the logs", &"x".repeat(13_000));
        assert_eq!(c.task, Task::Research);
        assert_eq!(best(&c), AgentId::Agy);
        assert_eq!(
            classify("why does the gradle build fail on the emulator", "").task,
            Task::Research
        );
    }

    #[test]
    fn empty_and_plain_prompts_are_general() {
        assert_eq!(classify("", "").task, Task::General);
        let c = classify("hello there", "");
        assert_eq!(c.task, Task::General);
        assert!(c.affinities.values().all(|a| (*a - 0.75).abs() < 1e-9));
    }

    #[test]
    fn an_explicit_mention_is_a_strong_hint() {
        let c = classify("ask gemini to refactor the parser", "");
        assert_eq!(best(&c), AgentId::Agy);
        assert!(c.affinities[&AgentId::Claude] <= 0.45);
        assert!(c.confidence >= 0.92);
    }

    #[test]
    fn multibyte_context_is_sampled_on_a_char_boundary() {
        let c = classify("summarize", &"é".repeat(9000));
        assert_eq!(c.context_chars, 9000);
    }
}

#[test]
fn lens_routing_uses_names_and_preserves_custom_intent() {
    let mut c = classify("research", "");
    c.focus(&["custom ux".into()]);
    assert_eq!(c.task, Task::Research);
    c.focus(&["testing".into(), "ux".into()]);
    assert_eq!(c.task, Task::DeepCode);
    c.focus(&["ux".into()]);
    assert_eq!(c.task, Task::UiDesign);
}
