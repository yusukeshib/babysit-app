//! The status line of pi's interactive footer, from what pi answers over
//! RPC: `↑945k ↓2.6M R645M W7.6M CH98.8% $246.322 (sub) 54.6%/1.0M (auto)`
//! and `claude-opus-5-5 • high`.
//!
//! pi (1.9.0, `modes/interactive/components/footer.js`) builds it from
//! - the session's usage totals: input, output, cache read and cache write
//!   tokens and the cost (`get_session_stats` `tokens` / `cost`, which add up
//!   the same entries the footer does);
//! - the cache hit rate of the latest assistant message: cache read /
//!   (input + cache read + cache write) of its `usage`;
//! - the context usage (`get_session_stats` `contextUsage`: percent, or
//!   `?` right after a compaction, and the window, else the model's);
//! - the model id and, for reasoning models, the thinking level
//!   (`get_state`), and ` (auto)` while auto-compaction is on.
//!
//! Until pi has answered `get_session_stats` (a deck session right after it
//! opens, a read-only session whose output holds no answer yet), the line
//! shows what the transcript itself tells ([`Observed`]): the context the
//! latest assistant message used, as pi's `getContextUsage` counts it, and
//! its model. The usage totals and the cost are left out: a read-only
//! transcript may hold only part of the session.
//!
//! Every number is formatted as pi formats it ([`format_tokens`], one
//! decimal for percentages, three for the cost). pi adds ` (sub)` to the
//! cost while the model's provider is used through a subscription, which
//! RPC does not tell (pi's `isUsingSubscription` reads its auth store); so
//! the app adds it only where pi decides it without the auth store: the
//! `kimi-coding` provider.

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

/// A token count as pi's footer shows it: `999`, `1.2k`, `945k`, `2.6M`,
/// `645M`.
pub fn format_tokens(count: u64) -> String {
    let n = count as f64;
    if count < 1_000 {
        count.to_string()
    } else if count < 10_000 {
        format!("{}k", js_fixed(n / 1_000.0, 1))
    } else if count < 1_000_000 {
        format!("{}k", js_round(n / 1_000.0))
    } else if count < 10_000_000 {
        format!("{}M", js_fixed(n / 1_000_000.0, 1))
    } else {
        format!("{}M", js_round(n / 1_000_000.0))
    }
}

/// JavaScript's `Math.round` (halves round up).
fn js_round(x: f64) -> i64 {
    (x + 0.5).floor() as i64
}

/// JavaScript's `Number.prototype.toFixed`: the exact value of `x` rounded
/// to `digits` decimals, an exact half away from zero. Rust's formatting
/// rounds the exact value too, but an exact half to even, so only exact
/// halves differ. (Rounding `x * 10^digits` instead is wrong: the double
/// 2.65 is below 2.65, so `(2.65).toFixed(1)` is `2.6`, but `2.65 * 10`
/// rounds to exactly 26.5.)
fn js_fixed(x: f64, digits: usize) -> String {
    let rust = format!("{x:.digits$}");
    let a = x.abs();
    // An exact half, k + 1/2 units of the last decimal, has at most
    // `digits + 1` fractional bits, so its decimal expansion has at most
    // `digits + 1` digits and is printed exactly with them.
    let half_bits = (a * 2f64.powi(digits as i32 + 1)).fract() == 0.0;
    let longer = format!("{a:.prec$}", prec = digits + 1);
    if !a.is_finite() || !half_bits || !longer.ends_with('5') {
        return rust;
    }
    // `a * scale` is exactly k + 1/2 here.
    let scale = 10u64.pow(digits as u32);
    let n = (a * scale as f64).floor() as u64 + 1;
    let sign = if x < 0.0 { "-" } else { "" };
    if digits == 0 {
        format!("{sign}{n}")
    } else {
        format!("{sign}{}.{:0digits$}", n / scale, n % scale)
    }
}

fn num(v: Option<&Value>) -> u64 {
    v.and_then(|v| v.as_f64()).map_or(0, |f| f.max(0.0) as u64)
}

/// The cache hit rate in percent of an assistant message's `usage`, when it
/// had prompt tokens.
pub fn cache_hit_rate(usage: &Value) -> Option<f64> {
    let get = |k: &str| usage.get(k).and_then(Value::as_f64).unwrap_or(0.0);
    let prompt = get("input") + get("cacheRead") + get("cacheWrite");
    (prompt > 0.0).then(|| get("cacheRead") / prompt * 100.0)
}

/// pi's context tokens of an assistant message's `usage`
/// (`calculateContextTokens`): its `totalTokens`, else the sum of its parts.
fn context_tokens(usage: &Value) -> u64 {
    let get = |k: &str| num(usage.get(k));
    match get("totalTokens") {
        0 => get("input") + get("output") + get("cacheRead") + get("cacheWrite"),
        total => total,
    }
}

/// What the transcript itself tells about the status line, as pi's footer
/// reads it from the session's entries: the latest assistant message's
/// `usage` (pi's `CH`), the context it used and its model. Kept by the
/// reducer for every kind of session, the same way.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Observed {
    /// The `usage` of the latest assistant message.
    pub usage: Option<Value>,
    /// The context tokens of the latest assistant message that counts for
    /// pi's context usage (not aborted or failed, more than 0 tokens);
    /// `Some(None)` after a compaction, until the next such message.
    pub context_tokens: Option<Option<u64>>,
    /// The `model` id of the latest assistant message.
    pub model: Option<String>,
}

impl Observed {
    /// Takes in an assistant message (its `message` object).
    pub fn assistant(&mut self, message: &Value) {
        if let Some(u) = message.get("usage").filter(|u| u.is_object()) {
            self.usage = Some(u.clone());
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
        }
    }

    /// The session was compacted: the context is unknown until the next
    /// assistant message (as pi shows it).
    pub fn compacted(&mut self) {
        self.context_tokens = Some(None);
    }
}

/// pi's footer status line, from pi's `get_session_stats` and `get_state`
/// (asked when a deck session opens and after each assistant message and
/// run; read-only sessions show the latest answers their output holds,
/// asked by their parent) and the transcript ([`Observed`]), formatted as
/// pi formats it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, JsonSchema)]
pub struct StatsData {
    /// There is a line to show: pi has answered `get_session_stats`, or
    /// the transcript has an assistant message (else the texts are empty).
    pub available: bool,
    /// `↑945k ↓2.6M R645M W7.6M CH98.8% $246.322 54.6%/1.0M (auto)`:
    /// input, output, cache read and cache write tokens, the latest
    /// message's cache hit rate, the cost, context usage / window.
    pub text: String,
    /// `text` without the context usage (`↑945k ... $246.322`), which pi
    /// colors on its own.
    pub usage_text: String,
    /// The context usage / window (`54.6%/1.0M (auto)`).
    pub context_text: String,
    /// The session's cost as in `usage_text` (`$246.322`, `$0.000 (sub)`
    /// on a subscription); empty while pi has not told one.
    pub cost_text: String,
    /// `claude-opus-5-5 • high`: the model id and thinking level.
    pub model_text: String,
    /// `text` and `model_text` on one line.
    pub line: String,
    /// Context usage in percent; null when unknown (right after a
    /// compaction, or without the context window).
    pub context_percent: Option<f64>,
    /// The context usage rounded to a whole percent (`55%`); empty when
    /// unknown.
    pub context_percent_text: String,
    /// Over 70 % (pi shows it as a warning) / over 90 % (as an error).
    pub context_warning: bool,
    pub context_error: bool,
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
    let auto = if auto { " (auto)" } else { "" };
    let model_window = model
        .and_then(|m| m.get("contextWindow"))
        .and_then(Value::as_f64);
    let (usage_text, cost_text, context_text, percent) = match stats {
        Some(stats) => from_stats(stats, model, observed.usage.as_ref(), model_window, auto),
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
            (String::new(), String::new(), context_text, percent)
        }
    };

    let model_text = match model.and_then(|m| m.get("id")).and_then(Value::as_str) {
        Some(id) => {
            let reasoning = model
                .and_then(|m| m.get("reasoning"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let thinking = state
                .and_then(|s| s.get("thinkingLevel"))
                .and_then(Value::as_str)
                .unwrap_or("off");
            if !reasoning {
                id.to_owned()
            } else if thinking == "off" {
                format!("{id} • thinking off")
            } else {
                format!("{id} • {thinking}")
            }
        }
        // Not asked yet (or a read-only session's parent has not): the
        // model of the latest assistant message, without the thinking
        // level it does not tell.
        None => observed
            .model
            .clone()
            .unwrap_or_else(|| "no-model".to_owned()),
    };
    let text = [usage_text.as_str(), context_text.as_str()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let p = percent.unwrap_or(0.0);
    StatsData {
        available: true,
        line: format!("{text}  {model_text}"),
        text,
        usage_text,
        context_text,
        cost_text,
        model_text,
        context_percent: percent,
        context_percent_text: percent.map_or_else(String::new, |p| format!("{}%", js_fixed(p, 0))),
        context_warning: p > 70.0 && p <= 90.0,
        context_error: p > 90.0,
    }
}

/// The context usage / window as pi shows it (`54.6%/1.0M (auto)`, `?/200k`).
fn context_text(percent: Option<f64>, window: u64, auto: &str) -> String {
    match percent {
        Some(p) => format!("{}%/{}{auto}", js_fixed(p, 1), format_tokens(window)),
        None => format!("?/{}{auto}", format_tokens(window)),
    }
}

/// The usage totals and cost, the cost alone, the context usage text and
/// percent of a `get_session_stats` answer.
fn from_stats(
    stats: &Value,
    model: Option<&Value>,
    usage: Option<&Value>,
    model_window: Option<f64>,
    auto: &str,
) -> (String, String, String, Option<f64>) {
    let tokens = stats.get("tokens");
    let t = |k: &str| num(tokens.and_then(|t| t.get(k)));
    let (input, output, cache_read, cache_write) =
        (t("input"), t("output"), t("cacheRead"), t("cacheWrite"));
    let cost = stats.get("cost").and_then(Value::as_f64).unwrap_or(0.0);
    let provider = model
        .and_then(|m| m.get("provider"))
        .and_then(Value::as_str);
    let subscription = provider == Some("kimi-coding");
    let hit = usage.and_then(cache_hit_rate);

    let mut parts = Vec::new();
    if input > 0 {
        parts.push(format!("↑{}", format_tokens(input)));
    }
    if output > 0 {
        parts.push(format!("↓{}", format_tokens(output)));
    }
    if cache_read > 0 {
        parts.push(format!("R{}", format_tokens(cache_read)));
    }
    if cache_write > 0 {
        parts.push(format!("W{}", format_tokens(cache_write)));
    }
    if (cache_read > 0 || cache_write > 0)
        && let Some(h) = hit
    {
        parts.push(format!("CH{}%", js_fixed(h, 1)));
    }
    let cost_text = if cost != 0.0 || subscription {
        let sub = if subscription { " (sub)" } else { "" };
        format!("${}{sub}", js_fixed(cost, 3))
    } else {
        String::new()
    };
    if !cost_text.is_empty() {
        parts.push(cost_text.clone());
    }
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
    (
        parts.join(" "),
        cost_text,
        context_text(percent, window, auto),
        percent,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn status(stats: Option<&Value>, state: Option<&Value>, usage: Option<&Value>) -> Value {
        let observed = Observed {
            usage: usage.cloned(),
            ..Observed::default()
        };
        serde_json::to_value(data(stats, state, &observed)).unwrap()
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
        assert_eq!(v.usage_text, "");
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
        assert_eq!(v.model_text, "claude-opus-5-5 • high");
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
        assert_eq!(v.text, "↑945k ↓2.6M R645M W7.6M CH0.0% $246.322 54.6%/1.0M");
        // Its model id stands in for a missing get_state.
        assert_eq!(data(Some(&stats()), None, &o).model_text, "claude-opus-5-5");
    }

    #[test]
    fn tokens_like_pi() {
        let cases = [
            (0, "0"),
            (999, "999"),
            (1_000, "1.0k"),
            (1_250, "1.3k"),
            // The doubles of 1.15 and 2.65 are below the half.
            (1_150, "1.1k"),
            (1_450, "1.4k"),
            (2_650, "2.6k"),
            (9_999, "10.0k"),
            (10_000, "10k"),
            (945_000, "945k"),
            (999_499, "999k"),
            (999_500, "1000k"),
            (1_000_000, "1.0M"),
            (1_150_000, "1.1M"),
            (1_250_000, "1.3M"),
            (2_600_000, "2.6M"),
            (7_640_000, "7.6M"),
            (10_000_000, "10M"),
            (645_400_000, "645M"),
            (645_500_000, "646M"),
        ];
        for (n, s) in cases {
            assert_eq!(format_tokens(n), s, "{n}");
        }
    }

    /// As node prints `x.toFixed(digits)`.
    #[test]
    fn fixed_like_javascript() {
        let cases = [
            (0.125, 2, "0.13"),
            (0.375, 2, "0.38"),
            (0.0045, 3, "0.004"),
            (0.0055, 3, "0.005"),
            (1.005, 2, "1.00"),
            (2.65, 1, "2.6"),
            (2.5, 0, "3"),
            (0.5, 0, "1"),
            (-2.5, 0, "-3"),
            (2.5, 1, "2.5"),
            (98.75, 1, "98.8"),
            (246.3215, 3, "246.321"),
            (0.0, 1, "0.0"),
        ];
        for (x, digits, s) in cases {
            assert_eq!(js_fixed(x, digits), s, "{x} {digits}");
        }
    }

    #[test]
    fn cache_hit_of_the_latest_message() {
        let u = json!({"input": 10, "cacheRead": 988, "cacheWrite": 2});
        assert_eq!(format!("{:.1}", cache_hit_rate(&u).unwrap()), "98.8");
        assert_eq!(cache_hit_rate(&json!({"input": 0})), None);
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
        let usage = json!({"input": 10, "output": 5, "cacheRead": 988, "cacheWrite": 2});
        let v = status(
            Some(&stats()),
            Some(&state("anthropic", false)),
            Some(&usage),
        );
        assert_eq!(v["available"], true);
        assert_eq!(
            v["text"],
            "↑945k ↓2.6M R645M W7.6M CH98.8% $246.322 54.6%/1.0M"
        );
        assert_eq!(v["model_text"], "claude-opus-5-5 • high");
        assert_eq!(v["context_warning"], false);
        // Auto-compaction, subscription (kimi-coding only), thinking off.
        let mut st = state("kimi-coding", true);
        st["thinkingLevel"] = json!("off");
        let v = status(Some(&stats()), Some(&st), Some(&usage));
        assert_eq!(
            v["text"],
            "↑945k ↓2.6M R645M W7.6M CH98.8% $246.322 (sub) 54.6%/1.0M (auto)"
        );
        assert_eq!(v["model_text"], "claude-opus-5-5 • thinking off");
    }

    #[test]
    fn missing_parts_are_left_out() {
        // No usage yet, no cost, context unknown after a compaction, a
        // model without reasoning, the window from the model.
        let s = json!({"tokens": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
                       "cost": 0, "contextUsage": {"tokens": null, "contextWindow": 200_000, "percent": null}});
        let st = json!({"model": {"id": "m", "provider": "p", "reasoning": false}});
        let v = status(Some(&s), Some(&st), None);
        assert_eq!(v["text"], "?/200k (auto)");
        assert_eq!(v["model_text"], "m");
        // No context usage at all: 0%, window from the model.
        let s = json!({"tokens": {"input": 5, "output": 0, "cacheRead": 100, "cacheWrite": 0}, "cost": 0.0004});
        let st =
            json!({"model": {"id": "m", "contextWindow": 128_000}, "autoCompactionEnabled": false});
        let v = status(Some(&s), Some(&st), None);
        assert_eq!(v["text"], "↑5 R100 $0.000 0.0%/128k");
        // Nothing from get_session_stats: not shown.
        let v = status(None, Some(&st), None);
        assert_eq!(v["available"], false);
        assert_eq!(v["text"], "");
        // Warning and error levels as pi colors them.
        let s = json!({"contextUsage": {"contextWindow": 100, "percent": 91.0}});
        assert_eq!(status(Some(&s), None, None)["context_error"], true);
        assert_eq!(status(Some(&s), None, None)["model_text"], "no-model");
    }
}
