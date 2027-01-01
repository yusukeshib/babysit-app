//! The status line of pi's interactive footer, from what pi answers over
//! RPC: `$246.322 (sub) 54.6%/1.0M (auto)` and
//! `anthropic/claude-opus-5-5 • high`.
//!
//! pi (1.9.0, `modes/interactive/components/footer.js`) builds its footer
//! from the parts below and, before them, the session's token totals and
//! the latest message's cache hit rate, which the app leaves out:
//! - the session's cost (`get_session_stats` `cost`, which adds up the same
//!   entries the footer does);
//! - the context usage (`get_session_stats` `contextUsage`: percent, or
//!   `?` right after a compaction, and the window, else the model's);
//! - the provider and model id (pi shows the id alone) and, for reasoning
//!   models, the thinking level (`get_state`), and ` (auto)` while auto-compaction is on.
//!
//! Until pi has answered `get_session_stats` (a deck session right after it
//! opens, a read-only session whose output holds no answer yet), the line
//! shows what the transcript itself tells ([`Observed`]): the context the
//! latest assistant message used, as pi's `getContextUsage` counts it, and
//! its model. The cost is left out: a read-only
//! transcript may hold only part of the session.
//!
//! Every number is formatted as pi formats it (see
//! [`crate::agent::status`]: [`format_tokens`], one decimal for
//! percentages, three for the cost). pi adds ` (sub)` to the
//! cost while the model's provider is used through a subscription, which
//! RPC does not tell (pi's `isUsingSubscription` reads its auth store); so
//! the app adds it only where pi decides it without the auth store: the
//! `kimi-coding` provider.

use serde_json::Value;

use crate::agent::status::{StatsData, context_text, cost_text, format_tokens};

fn num(v: Option<&Value>) -> u64 {
    v.and_then(|v| v.as_f64()).map_or(0, |f| f.max(0.0) as u64)
}

/// pi's context tokens of an assistant message's `usage`
/// (`calculateContextTokens`): its `totalTokens`, else the sum of its parts
/// (at most `u64::MAX`: the numbers come from the output).
fn context_tokens(usage: &Value) -> u64 {
    let get = |k: &str| num(usage.get(k));
    match get("totalTokens") {
        0 => ["input", "output", "cacheRead", "cacheWrite"]
            .into_iter()
            .fold(0u64, |sum, k| sum.saturating_add(get(k))),
        total => total,
    }
}

/// What the transcript itself tells about the status line, as pi's footer
/// reads it from the session's entries: the context the latest assistant
/// message used and its model. Kept by the reducer for every kind of
/// session, the same way.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Observed {
    /// The context tokens of the latest assistant message that counts for
    /// pi's context usage (not aborted or failed, more than 0 tokens);
    /// `Some(None)` after a compaction, until the next such message.
    pub context_tokens: Option<Option<u64>>,
    /// The `model` id of the latest assistant message.
    pub model: Option<String>,
    /// The `provider` of the latest assistant message that has a model.
    pub provider: Option<String>,
}

impl Observed {
    /// Takes in an assistant message (its `message` object).
    pub fn assistant(&mut self, message: &Value) {
        if let Some(u) = message.get("usage").filter(|u| u.is_object()) {
            let stop = message.get("stopReason").and_then(Value::as_str);
            let tokens = context_tokens(u);
            if !matches!(stop, Some("aborted" | "error")) && tokens > 0 {
                self.context_tokens = Some(Some(tokens));
            }
        }
        if let Some(m) = message
            .get("model")
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
        {
            self.model = Some(m.to_owned());
            self.provider = message
                .get("provider")
                .and_then(Value::as_str)
                .filter(|p| !p.is_empty())
                .map(str::to_owned);
        }
    }

    /// The session was compacted: the context is unknown until the next
    /// assistant message (as pi shows it).
    pub fn compacted(&mut self) {
        self.context_tokens = Some(None);
    }
}

/// `$.current.stats`: the footer's parts and texts. `stats`: the data of
/// the last `get_session_stats` response; `state`: of the last `get_state`;
/// `observed`: what the transcript tells. Without `stats` the line has the
/// context usage and the model from `observed` (and the window and the
/// thinking level from `state`); without either it is not `available` (and
/// the texts are empty).
pub fn data(stats: Option<&Value>, state: Option<&Value>, observed: &Observed) -> StatsData {
    let model = state.and_then(|s| s.get("model")).filter(|m| m.is_object());
    let auto = state
        .and_then(|s| s.get("autoCompactionEnabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let auto_compact = auto;
    let auto = if auto { " (auto)" } else { "" };
    let model_window = model
        .and_then(|m| m.get("contextWindow"))
        .and_then(Value::as_f64);
    let usage = match stats {
        Some(stats) => from_stats(stats, model, model_window, auto),
        None if observed.context_tokens.is_none() && observed.model.is_none() => {
            return StatsData::default();
        }
        None => {
            let window = model_window.map_or(0, |w| w.max(0.0) as u64);
            let (context_text, percent) = match observed.context_tokens {
                Some(Some(tokens)) if window > 0 => {
                    let p = tokens as f64 / window as f64 * 100.0;
                    (context_text(Some(p), window, auto), Some(p))
                }
                Some(None) if window > 0 => (context_text(None, window, auto), None),
                Some(Some(tokens)) => (format!("{} context{auto}", format_tokens(tokens)), None),
                Some(None) => (format!("? context{auto}"), None),
                None => (String::new(), None),
            };
            Usage {
                context_text,
                percent,
                tokens: observed.context_tokens.flatten(),
                window: Some(window).filter(|w| *w > 0),
                ..Usage::default()
            }
        }
    };

    // The model with its provider (`anthropic/claude-opus-5-5`), which
    // tells which account a session bills when one service has several
    // providers (`anthropic`, `anthropic-personal`).
    let qualified = |provider: Option<&str>, id: &str| match provider.filter(|p| !p.is_empty()) {
        Some(p) => format!("{p}/{id}"),
        None => id.to_owned(),
    };
    let mut level = None;
    let id = match model.and_then(|m| m.get("id")).and_then(Value::as_str) {
        Some(id) => {
            let provider = model
                .and_then(|m| m.get("provider"))
                .and_then(Value::as_str);
            let reasoning = model
                .and_then(|m| m.get("reasoning"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let thinking = state
                .and_then(|s| s.get("thinkingLevel"))
                .and_then(Value::as_str)
                .unwrap_or("off");
            level = reasoning.then(|| thinking.to_owned());
            Some(qualified(provider, id))
        }
        // Not asked yet (or a read-only session's parent has not): the
        // model of the latest assistant message, without the thinking
        // level it does not tell.
        None => observed
            .model
            .as_deref()
            .map(|m| qualified(observed.provider.as_deref(), m)),
    };
    let model_text = match (id.as_deref().unwrap_or("no-model"), level.as_deref()) {
        (id, None) => id.to_owned(),
        (id, Some("off")) => format!("{id} • thinking off"),
        (id, Some(level)) => format!("{id} • {level}"),
    };
    StatsData {
        cost: usage.cost,
        subscription: usage.subscription,
        context_window: usage.window,
        auto_compact,
        model: id,
        thinking: level,
        ..StatsData::from_parts(
            usage.cost_text,
            usage.context_text,
            usage.percent,
            model_text,
        )
        .with_tokens(usage.tokens)
    }
}

/// The cost and the context usage, and their texts.
#[derive(Default)]
struct Usage {
    cost: Option<f64>,
    subscription: bool,
    cost_text: String,
    context_text: String,
    percent: Option<f64>,
    tokens: Option<u64>,
    window: Option<u64>,
}

/// The cost and the context usage of a `get_session_stats` answer.
fn from_stats(
    stats: &Value,
    model: Option<&Value>,
    model_window: Option<f64>,
    auto: &str,
) -> Usage {
    let cost = stats.get("cost").and_then(Value::as_f64).unwrap_or(0.0);
    let provider = model
        .and_then(|m| m.get("provider"))
        .and_then(Value::as_str);
    let subscription = provider == Some("kimi-coding");
    let cost_text = if cost != 0.0 || subscription {
        let sub = if subscription { " (sub)" } else { "" };
        format!("{}{sub}", cost_text(cost))
    } else {
        String::new()
    };
    let context = stats.get("contextUsage").filter(|c| c.is_object());
    let window = context
        .and_then(|c| c.get("contextWindow"))
        .and_then(Value::as_f64)
        .or(model_window)
        .map_or(0, |w| w.max(0.0) as u64);
    // No context usage at all: 0 (pi's default); a null percent (just
    // after a compaction): unknown.
    let percent = match context.map(|c| c.get("percent")) {
        Some(Some(Value::Null)) => None,
        Some(Some(p)) => Some(p.as_f64().unwrap_or(0.0)),
        _ => Some(0.0),
    };
    Usage {
        cost: Some(cost),
        subscription,
        cost_text,
        context_text: context_text(percent, window, auto),
        percent,
        tokens: context
            .and_then(|c| c.get("tokens"))
            .and_then(Value::as_f64)
            .map(|t| t.max(0.0) as u64),
        window: Some(window),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn status(stats: Option<&Value>, state: Option<&Value>) -> Value {
        serde_json::to_value(data(stats, state, &Observed::default())).unwrap()
    }

    /// Before `get_session_stats`: the context usage and the model of the
    /// latest assistant message that counts (pi's `getContextUsage`), the
    /// window and thinking level from `get_state` when it is known.
    #[test]
    fn before_session_stats_from_the_transcript() {
        let mut o = Observed::default();
        assert_eq!(data(None, None, &o), StatsData::default());
        o.assistant(&json!({"role": "assistant", "model": "claude-opus-5-5",
            "usage": {"input": 10, "output": 2_000, "cacheRead": 44_000, "cacheWrite": 4_000}}));
        let v = data(None, None, &o);
        assert!(v.available);
        assert_eq!(v.cost_text, "");
        assert_eq!(v.text, "50k context (auto)");
        assert_eq!(v.model_text, "claude-opus-5-5");
        assert_eq!(v.context_percent, None);
        // `totalTokens` counts when present; an aborted or failed message,
        // or one of 0 tokens, does not count (its model does).
        o.assistant(
            &json!({"role": "assistant", "model": "m2", "stopReason": "aborted",
            "usage": {"input": 1, "totalTokens": 1}}),
        );
        o.assistant(&json!({"role": "assistant", "model": "m2",
            "usage": {"input": 0, "output": 0}}));
        assert_eq!(o.context_tokens, Some(Some(50_010)));
        assert_eq!(o.model.as_deref(), Some("m2"));
        o.assistant(&json!({"role": "assistant", "model": "claude-opus-5-5",
            "usage": {"input": 1, "totalTokens": 160_000}}));
        // With get_state: the window (percent and pi's thresholds), the
        // model with its thinking level, the auto-compaction mark.
        let v = data(None, Some(&state("anthropic", false)), &o);
        assert_eq!(v.text, "80.0%/200k");
        assert_eq!(v.context_text, v.text);
        assert_eq!(v.model_text, "anthropic/claude-opus-5-5 • high");
        assert!(v.context_warning);
        // After a compaction: unknown until the next assistant message.
        o.compacted();
        assert_eq!(
            data(None, Some(&state("anthropic", true)), &o).text,
            "?/200k (auto)"
        );
        assert_eq!(data(None, None, &o).text, "? context (auto)");
        // pi's answer replaces it all.
        let v = data(Some(&stats()), Some(&state("anthropic", false)), &o);
        assert_eq!(v.text, "$246.322 54.6%/1.0M");
        // Its model id stands in for a missing get_state.
        assert_eq!(data(Some(&stats()), None, &o).model_text, "claude-opus-5-5");
        // With the message's provider, the model is qualified by it.
        o.assistant(&json!({"role": "assistant", "model": "claude-opus-5-5",
            "provider": "anthropic-personal", "usage": {"input": 1}}));
        assert_eq!(
            data(Some(&stats()), None, &o).model_text,
            "anthropic-personal/claude-opus-5-5"
        );
    }

    /// Token counts too large to add up saturate instead of overflowing.
    #[test]
    fn huge_usage_saturates() {
        let mut o = Observed::default();
        o.assistant(&json!({"role": "assistant", "model": "m",
            "usage": {"input": 1e30, "output": u64::MAX, "cacheRead": 1, "cacheWrite": 1}}));
        assert_eq!(o.context_tokens, Some(Some(u64::MAX)));
        assert!(data(None, None, &o).available);
    }

    fn stats() -> Value {
        json!({
            "tokens": {"input": 945_000, "output": 2_600_000, "cacheRead": 645_000_000,
                       "cacheWrite": 7_600_000, "total": 0},
            "cost": 246.3216,
            "contextUsage": {"tokens": 546_000, "contextWindow": 1_000_000, "percent": 54.6},
        })
    }

    fn state(provider: &str, auto: bool) -> Value {
        json!({
            "model": {"id": "claude-opus-5-5", "provider": provider, "reasoning": true,
                      "contextWindow": 200_000},
            "thinkingLevel": "high",
            "autoCompactionEnabled": auto,
        })
    }

    #[test]
    fn the_footer_line() {
        let v = status(Some(&stats()), Some(&state("anthropic", false)));
        assert_eq!(v["available"], true);
        // The token totals and the cache hit rate are left out.
        assert_eq!(v["text"], "$246.322 54.6%/1.0M");
        assert_eq!(v["cost_text"], "$246.322");
        assert_eq!(v["model_text"], "anthropic/claude-opus-5-5 • high");
        assert_eq!(v["context_warning"], false);
        // Auto-compaction, subscription (kimi-coding only), thinking off.
        let mut st = state("kimi-coding", true);
        st["thinkingLevel"] = json!("off");
        let v = status(Some(&stats()), Some(&st));
        assert_eq!(v["text"], "$246.322 (sub) 54.6%/1.0M (auto)");
        assert_eq!(
            v["model_text"],
            "kimi-coding/claude-opus-5-5 • thinking off"
        );
    }

    #[test]
    fn missing_parts_are_left_out() {
        // No usage yet, no cost, context unknown after a compaction, a
        // model without reasoning, the window from the model.
        let s = json!({"tokens": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
                       "cost": 0, "contextUsage": {"tokens": null, "contextWindow": 200_000, "percent": null}});
        let st = json!({"model": {"id": "m", "provider": "p", "reasoning": false}});
        let v = status(Some(&s), Some(&st));
        assert_eq!(v["text"], "?/200k (auto)");
        assert_eq!(v["model_text"], "p/m");
        // No context usage at all: 0%, window from the model.
        let s = json!({"tokens": {"input": 5, "output": 0, "cacheRead": 100, "cacheWrite": 0}, "cost": 0.0004});
        let st =
            json!({"model": {"id": "m", "contextWindow": 128_000}, "autoCompactionEnabled": false});
        let v = status(Some(&s), Some(&st));
        assert_eq!(v["text"], "$0.000 0.0%/128k");
        // Nothing from get_session_stats: not shown.
        let v = status(None, Some(&st));
        assert_eq!(v["available"], false);
        assert_eq!(v["text"], "");
        // Warning and error levels as pi colors them.
        let s = json!({"contextUsage": {"contextWindow": 100, "percent": 91.0}});
        assert_eq!(status(Some(&s), None)["context_error"], true);
        assert_eq!(status(Some(&s), None)["model_text"], "no-model");
    }
}
