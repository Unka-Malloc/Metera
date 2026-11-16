//! One alias inventory and one checked fold for vendor usage counters.
//!
//! Two consumers above this crate answer the same question — "what did this
//! `usage` object count?" — for different transports: a provider response
//! ([`crate::provider`]) and the native agent-history readers in
//! `agent-statistics`. Keeping the spellings here means a new vendor spelling
//! is added once and every reader sees it; keeping the fold here means the
//! readers cannot drift on additive cache categories, subset capping, named
//! but uncounted fields, or overflow.
//!
//! The fold is deliberately a plain value: it never names a source, epoch,
//! scope or measurement, and it never turns an absent counter into zero.

use serde_json::{Map, Value};

/// Base input counters — the provider's own input count, before additive
/// cache categories are folded in.
pub const BASE_INPUT_ALIASES: &[&str] = &[
    "input_tokens",
    "inputTokens",
    "prompt_tokens",
    "promptTokens",
    "promptTokenCount",
    "prompt_token_count",
    "total_input_tokens",
    "totalInputTokens",
    "input_other",
    "inputOther",
    "input",
];

/// Cache-read counters a provider reports *outside* its input count: they
/// fold into `input` and into the cached subset alike. Anthropic's
/// `cache_read_input_tokens` sits here beside `cache_creation_input_tokens`,
/// outside `input_tokens`.
pub const ADDITIVE_CACHE_READ_ALIASES: &[&str] = &[
    "cache_read_input_tokens",
    "cacheReadInputTokens",
    "cache_read_tokens",
    "cacheReadTokens",
    "cache_read",
    "cacheRead",
    "input_cache_read",
    "inputCacheRead",
    "cache.read",
];

/// Cache-write and cache-creation counters a provider reports outside its
/// input count: they fold into `input`.
pub const ADDITIVE_CACHE_WRITE_ALIASES: &[&str] = &[
    "cache_creation_input_tokens",
    "cacheCreationInputTokens",
    "cache_write_input_tokens",
    "cacheWriteInputTokens",
    "cache_write_tokens",
    "cacheWriteTokens",
    "cache_write",
    "cacheWrite",
    "input_cache_creation",
    "inputCacheCreation",
    "input_cache_write_tokens",
    "inputCacheWriteTokens",
    "cache.write",
];

/// Cache-read counters the provider reports *inside* its input count: they
/// map to the cached subset only, capped by the base count so a subset can
/// never exceed the whole it claims to be part of. A spelling that lives
/// outside the base count belongs to the additive set instead.
pub const CACHED_SUBSET_ALIASES: &[&str] = &[
    "cached_input_tokens",
    "cachedInputTokens",
    "input_cached_tokens",
    "inputCachedTokens",
    "total_cached_tokens",
    "totalCachedTokens",
    "cached_content_token_count",
    "cachedContentTokenCount",
    "cached_tokens",
    "prompt_cache_hit_tokens",
    "promptCacheHitTokens",
    "prompt_tokens_details.cached_tokens",
    "input_tokens_details.cached_tokens",
];

/// Base output counters — the provider's own output count, before additive
/// reasoning and tool-use categories are folded in.
pub const BASE_OUTPUT_ALIASES: &[&str] = &[
    "output_tokens",
    "outputTokens",
    "completion_tokens",
    "completionTokens",
    "candidatesTokenCount",
    "candidates_token_count",
    "total_output_tokens",
    "totalOutputTokens",
    "response_tokens",
    "responseTokens",
    "output",
];

/// Reasoning counters reported outside the output count. The bare `reasoning`
/// spelling belongs to the normalized `{input, output, reasoning}` shape and
/// is only folded when that shape is present; [`fold_usage_counters`] applies
/// that rule, the list stays the inventory.
pub const ADDITIVE_REASONING_ALIASES: &[&str] = &[
    "reasoning_tokens",
    "reasoningTokens",
    "thoughtsTokenCount",
    "thoughts_token_count",
    "total_thought_tokens",
    "totalThoughtTokens",
    "reasoning",
];

/// Tool-use counters reported outside the output count: they fold into the
/// output but are not reasoning.
pub const ADDITIVE_TOOL_USE_ALIASES: &[&str] = &["total_tool_use_tokens", "totalToolUseTokens"];

/// Reasoning counters reported *inside* the output count: they name the
/// subset and are never added twice.
pub const REASONING_SUBSET_ALIASES: &[&str] = &[
    "completion_tokens_details.reasoning_tokens",
    "output_tokens_details.reasoning_tokens",
];

/// Total counters. A total is only ever the count the record wrote: the fold
/// never derives one from the parts and never treats the field as one of the
/// counts it reconciles.
pub const TOTAL_ALIASES: &[&str] = &[
    "total_tokens",
    "totalTokens",
    "totalTokenCount",
    "total_token_count",
    "total",
];

/// The checked result of folding one usage object.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct UsageCounterFold {
    /// Input count, with additive cache categories folded in.
    pub prompt_tokens: u64,
    /// The cache-read share, capped where it is a subset and added where it
    /// is an outside category.
    pub cached_input_tokens: u64,
    /// Output count, with additive reasoning/tool-use categories folded in.
    pub completion_tokens: u64,
    /// The total the record itself wrote, when it wrote a counted one.
    pub reported_total: Option<u64>,
    /// Recognized counters that carried a count (the total included).
    pub explicit_fields: usize,
    /// The record spells categories outside the base counts, so its own
    /// total predates or excludes them and cannot reconcile them down.
    pub additive: bool,
    /// A recognized counter was named without a count, or an addition
    /// overflowed: the record admits no number at all.
    pub tainted: bool,
}

impl UsageCounterFold {
    fn add_prompt(&mut self, amount: u64) {
        match self.prompt_tokens.checked_add(amount) {
            Some(sum) => self.prompt_tokens = sum,
            None => self.tainted = true,
        }
    }

    fn add_cached(&mut self, amount: u64) {
        match self.cached_input_tokens.checked_add(amount) {
            Some(sum) => self.cached_input_tokens = sum,
            None => self.tainted = true,
        }
    }

    fn add_completion(&mut self, amount: u64) {
        match self.completion_tokens.checked_add(amount) {
            Some(sum) => self.completion_tokens = sum,
            None => self.tainted = true,
        }
    }
}

/// Fold one usage object through the shared alias inventory.
///
/// Absent aliases contribute nothing; a named-but-uncounted alias taints the
/// record; every addition is checked; additive categories fold into their
/// base count and a subset is capped by the base it belongs to.
pub fn fold_usage_counters(object: &Map<String, Value>) -> UsageCounterFold {
    let mut fold = UsageCounterFold::default();
    let normalized_input_output = object.contains_key("input") && object.contains_key("output");
    let nested_cache = object.get("cache").is_some_and(Value::is_object);
    fold.additive = object.contains_key("inputOther")
        || object.contains_key("input_other")
        || ADDITIVE_CACHE_READ_ALIASES
            .iter()
            .chain(ADDITIVE_CACHE_WRITE_ALIASES)
            .any(|alias| lookup(object, alias).is_some())
        || (normalized_input_output && nested_cache);

    let base_prompt = count_field(object, BASE_INPUT_ALIASES, &mut fold).unwrap_or(0);
    let cached_subset = count_field(object, CACHED_SUBSET_ALIASES, &mut fold).unwrap_or(0);
    let cache_read = count_field(object, ADDITIVE_CACHE_READ_ALIASES, &mut fold).unwrap_or(0);
    let cache_write = count_field(object, ADDITIVE_CACHE_WRITE_ALIASES, &mut fold).unwrap_or(0);

    fold.add_prompt(base_prompt);
    fold.add_prompt(cache_read);
    fold.add_prompt(cache_write);
    // A subset is capped by the base it claims to be part of; the additive
    // cache-read share sits outside the base and joins the cached reading
    // without a cap.
    fold.add_cached(cached_subset.min(base_prompt));
    fold.add_cached(cache_read);

    let base_output = count_field(object, BASE_OUTPUT_ALIASES, &mut fold).unwrap_or(0);
    fold.add_completion(base_output);
    // The bare `reasoning` spelling is the normalized input/output shape's
    // own output category; the vendor spellings fold everywhere.
    let reasoning = if normalized_input_output {
        count_field(object, ADDITIVE_REASONING_ALIASES, &mut fold).unwrap_or(0)
    } else {
        count_field(
            object,
            ADDITIVE_REASONING_ALIASES
                .iter()
                .copied()
                .filter(|alias| *alias != "reasoning")
                .collect::<Vec<_>>()
                .as_slice(),
            &mut fold,
        )
        .unwrap_or(0)
    };
    fold.add_completion(reasoning);
    let tool_use = count_field(object, ADDITIVE_TOOL_USE_ALIASES, &mut fold).unwrap_or(0);
    fold.add_completion(tool_use);

    // The reported total reconciles the folded counts but is not one of
    // them: a named-but-uncounted total leaves the fold honest.
    fold.reported_total = total_field(object, TOTAL_ALIASES, &mut fold);
    fold
}

/// The total the record wrote, when it wrote a counted one. A missing or
/// uncounted total is `None`, never zero and never a reason to taint.
fn total_field(
    object: &Map<String, Value>,
    aliases: &[&str],
    fold: &mut UsageCounterFold,
) -> Option<u64> {
    for alias in aliases {
        let Some(raw) = lookup(object, alias) else {
            continue;
        };
        if let Some(count) = number(raw) {
            fold.explicit_fields += 1;
            return Some(count);
        }
        return None;
    }
    None
}

/// Read the first counted alias, tainting the fold when an alias was present
/// but none carried a count.
fn count_field(
    object: &Map<String, Value>,
    aliases: &[&str],
    fold: &mut UsageCounterFold,
) -> Option<u64> {
    let mut named = false;
    for alias in aliases {
        let Some(raw) = lookup(object, alias) else {
            continue;
        };
        named = true;
        if let Some(count) = number(raw) {
            fold.explicit_fields += 1;
            return Some(count);
        }
    }
    if named {
        fold.tainted = true;
    }
    None
}

/// Resolve one alias path (`cache.read`, `prompt_tokens_details.cached_tokens`)
/// inside the object. Objects only: an array is not a counter.
fn lookup<'a>(object: &'a Map<String, Value>, alias: &str) -> Option<&'a Value> {
    let mut segments = alias.split('.');
    let first = segments.next()?;
    let mut value = object.get(first)?;
    for segment in segments {
        value = value.as_object()?.get(segment)?;
    }
    Some(value)
}

/// A JSON number, a non-negative integer or decimal text: the spellings the
/// native history readers already accepted.
fn number(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| {
            value
                .as_i64()
                .filter(|number| *number >= 0)
                .map(|value| value as u64)
        })
        .or_else(|| value.as_str()?.trim().parse::<u64>().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn folded(value: Value) -> UsageCounterFold {
        fold_usage_counters(value.as_object().expect("usage object"))
    }

    #[test]
    fn the_same_record_folds_to_the_same_counters_across_vendor_spellings() {
        let gemini = folded(json!({
            "promptTokenCount": 100,
            "cachedContentTokenCount": 40,
            "candidatesTokenCount": 12,
            "thoughtsTokenCount": 3,
            "totalTokenCount": 115
        }));
        assert_eq!(gemini.prompt_tokens, 100);
        assert_eq!(gemini.cached_input_tokens, 40);
        assert_eq!(gemini.completion_tokens, 15);
        assert_eq!(gemini.reported_total, Some(115));
        assert!(!gemini.tainted);

        let kimi = folded(json!({
            "input_other": 80,
            "input_cache_read": 20,
            "input_cache_creation": 5,
            "output": 15
        }));
        assert_eq!(kimi.prompt_tokens, 105);
        assert_eq!(kimi.cached_input_tokens, 20);
        assert_eq!(kimi.completion_tokens, 15);
        assert!(kimi.additive);
    }

    #[test]
    fn a_named_but_uncounted_counter_taints_the_whole_record() {
        let fold = folded(json!({"prompt_tokens": 10, "cached_tokens": null}));
        assert!(fold.tainted);
        let fold =
            folded(json!({"prompt_tokens": 10, "prompt_tokens_details": {"cached_tokens": "n/a"}}));
        assert!(fold.tainted);
        let fold = folded(json!({"prompt_tokens": 10, "total_tokens": null}));
        assert!(!fold.tainted, "a total only reconciles, it is never folded");
    }

    #[test]
    fn additive_and_subset_categories_never_double_count() {
        let fold = folded(json!({
            "input_tokens": 10,
            "cache_read_input_tokens": 30,
            "cache_creation_input_tokens": 5,
            "output_tokens": 8
        }));
        assert_eq!(fold.prompt_tokens, 45);
        assert_eq!(fold.cached_input_tokens, 30);
        assert_eq!(fold.completion_tokens, 8);
        assert!(fold.additive);
        let fold = folded(json!({
            "prompt_tokens": 100,
            "prompt_tokens_details": {"cached_tokens": 40},
            "completion_tokens": 5
        }));
        assert_eq!(fold.prompt_tokens, 100);
        assert_eq!(fold.cached_input_tokens, 40);
        assert_eq!(fold.completion_tokens, 5);
    }
}
