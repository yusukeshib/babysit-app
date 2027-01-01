//! The status line under the composer, in a shape common to every agent:
//! its parts ([`StatsData`], `$.current.stats`) and the line as spans
//! ([`FooterData`], `$.current.footer`), with the number formats both
//! backends use. Each backend fills them from what its agent tells
//! (pi's in [`crate::pi::stats`], Claude's in [`crate::claude::reducer`]).
//!
//! The formats are pi's footer's (pi 1.9.0,
//! `modes/interactive/components/footer.js`): token counts as
//! [`format_tokens`], percentages with one decimal, the cost as `$` and
//! three decimals, the context usage tinted over 70 % and 90 %.

use schemars::JsonSchema;
use serde::Serialize;

use crate::ui::Tint;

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
pub fn js_round(x: f64) -> i64 {
    (x + 0.5).floor() as i64
}

/// JavaScript's `Number.prototype.toFixed`: the exact value of `x` rounded
/// to `digits` decimals, an exact half away from zero. Rust's formatting
/// rounds the exact value too, but an exact half to even, so only exact
/// halves differ. (Rounding `x * 10^digits` instead is wrong: the double
/// 2.65 is below 2.65, so `(2.65).toFixed(1)` is `2.6`, but `2.65 * 10`
/// rounds to exactly 26.5.)
pub fn js_fixed(x: f64, digits: usize) -> String {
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

/// A cost in US dollars as the status line shows it (`$246.322`).
pub fn cost_text(usd: f64) -> String {
    format!("${}", js_fixed(usd, 3))
}

/// The context usage / window (`54.6%/1.0M (auto)`, `?/200k`); `suffix`
/// follows it (pi's ` (auto)`, else empty).
pub fn context_text(percent: Option<f64>, window: u64, suffix: &str) -> String {
    match percent {
        Some(p) => format!("{}%/{}{suffix}", js_fixed(p, 1), format_tokens(window)),
        None => format!("?/{}{suffix}", format_tokens(window)),
    }
}

/// Over this percent of the context window the usage is a warning.
pub const CONTEXT_WARNING_PERCENT: f64 = 70.0;
/// Over this percent of the context window the usage is an error.
pub const CONTEXT_ERROR_PERCENT: f64 = 90.0;

/// `$.current.stats`: the status line's parts, formatted as the agent's
/// own status line formats them (see the [module](self)).
#[derive(Debug, Clone, Default, PartialEq, Serialize, JsonSchema)]
pub struct StatsData {
    /// There is a line to show (else the texts are empty).
    pub available: bool,
    /// `$246.322 54.6%/1.0M (auto)`: the cost, context usage / window.
    pub text: String,
    /// The context usage / window (`54.6%/1.0M (auto)`), colored on its
    /// own.
    pub context_text: String,
    /// The session's cost (`$246.322`, `$0.000 (sub)` on a subscription);
    /// empty while the agent has not told one.
    pub cost_text: String,
    /// The cost in US dollars; null while the agent has not told one.
    pub cost: Option<f64>,
    /// The model is used on a subscription.
    pub subscription: bool,
    /// The context tokens in use; null when unknown.
    pub context_tokens: Option<u64>,
    /// `context_tokens` in short (`45k`); empty when unknown.
    pub context_tokens_text: String,
    /// The context window in tokens; null when unknown.
    pub context_window: Option<u64>,
    /// The agent compacts the context on its own when it is full.
    pub auto_compact: bool,
    /// The model, with its provider when there are several; null when
    /// unknown.
    pub model: Option<String>,
    /// The thinking level (`off`: none); null for a model without one, and
    /// while unknown.
    pub thinking: Option<String>,
    /// `anthropic/claude-opus-5-5 • high`: the model and thinking level.
    pub model_text: String,
    /// `text` and `model_text` on one line.
    pub line: String,
    /// Context usage in percent; null when unknown (right after a
    /// compaction, or without the context window).
    pub context_percent: Option<f64>,
    /// The context usage rounded to a whole percent (`55%`); empty when
    /// unknown.
    pub context_percent_text: String,
    /// Over 70 % (shown as a warning) / over 90 % (as an error).
    pub context_warning: bool,
    pub context_error: bool,
}

/// The context part of a status line: the tokens used, the window when
/// known, and what follows the text.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Context<'a> {
    /// The context tokens in use; `None`: nothing to show.
    pub tokens: Option<u64>,
    /// The context window; without one the line shows `45k context`.
    pub window: Option<u64>,
    pub suffix: &'a str,
}

impl StatsData {
    /// The line of `cost_text` (empty: none), `context` and `model_text`,
    /// every field filled as pi's footer fills it for the same parts.
    pub fn compose(cost_text: String, context: Context<'_>, model_text: String) -> StatsData {
        let suffix = context.suffix;
        let window = context.window.unwrap_or(0);
        let (context_text, percent) = match context.tokens {
            Some(tokens) if window > 0 => {
                let p = tokens as f64 / window as f64 * 100.0;
                (context_text(Some(p), window, suffix), Some(p))
            }
            Some(tokens) => (format!("{} context{suffix}", format_tokens(tokens)), None),
            None => (String::new(), None),
        };
        Self {
            context_window: context.window.filter(|w| *w > 0),
            ..Self::from_parts(cost_text, context_text, percent, model_text)
        }
        .with_tokens(context.tokens)
    }

    /// With the context tokens in use.
    pub fn with_tokens(self, tokens: Option<u64>) -> Self {
        Self {
            context_tokens: tokens,
            context_tokens_text: tokens.map(format_tokens).unwrap_or_default(),
            ..self
        }
    }

    /// The line of its texts and the context percent.
    pub fn from_parts(
        cost_text: String,
        context_text: String,
        percent: Option<f64>,
        model_text: String,
    ) -> StatsData {
        let text = [cost_text.as_str(), context_text.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let p = percent.unwrap_or(0.0);
        StatsData {
            available: true,
            line: format!("{text}  {model_text}"),
            text,
            context_text,
            cost_text,
            model_text,
            context_percent: percent,
            context_percent_text: percent
                .map_or_else(String::new, |p| format!("{}%", js_fixed(p, 0))),
            context_warning: p > CONTEXT_WARNING_PERCENT && p <= CONTEXT_ERROR_PERCENT,
            context_error: p > CONTEXT_ERROR_PERCENT,
            ..Self::default()
        }
    }
}

/// `$.current.footer`: the status line under the composer, composed by the
/// session's backend.
#[derive(Debug, Serialize, JsonSchema)]
pub struct FooterData {
    /// The line's runs in order (show them with a `spans` node).
    spans: Vec<SpanData>,
    /// The line as plain text (empty: nothing to show).
    text: String,
}

impl FooterData {
    /// The line made of `spans`.
    pub fn from_spans(spans: Vec<SpanData>) -> Self {
        FooterData {
            text: spans.iter().map(|s| s.text.as_str()).collect(),
            spans,
        }
    }
}

/// A run of a `spans` node's text.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct SpanData {
    pub text: String,
    /// A link: clicking the text opens it.
    pub url: Option<String>,
    /// A system color that means something (e.g. orange for a warning).
    pub tint: Option<Tint>,
    /// Less important (a separator): tertiary label.
    pub quiet: bool,
}

impl SpanData {
    /// A run without link, tint or emphasis.
    pub fn plain(text: String) -> Self {
        SpanData {
            text,
            url: None,
            tint: None,
            quiet: false,
        }
    }
}

/// The start of a footer: the cost (followed by a space) and the context
/// usage, tinted orange over 70 % and red over 90 %.
pub fn stats_spans(stats: &StatsData) -> Vec<SpanData> {
    let mut spans = Vec::new();
    if !stats.cost_text.is_empty() {
        spans.push(SpanData::plain(format!("{} ", stats.cost_text)));
    }
    if !stats.context_text.is_empty() {
        spans.push(SpanData {
            tint: if stats.context_error {
                Some(Tint::Red)
            } else if stats.context_warning {
                Some(Tint::Orange)
            } else {
                None
            },
            ..SpanData::plain(stats.context_text.clone())
        });
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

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

    /// The parts composed into the line, with the thresholds, and the
    /// footer's first spans.
    #[test]
    fn compose_and_spans() {
        let ctx = |tokens, window| Context {
            tokens,
            window,
            suffix: "",
        };
        let v = StatsData::compose(
            cost_text(0.0055),
            ctx(Some(800_000), Some(1_000_000)),
            "m".into(),
        );
        assert_eq!(v.text, "$0.005 80.0%/1.0M");
        assert_eq!(v.line, "$0.005 80.0%/1.0M  m");
        assert_eq!(v.context_percent_text, "80%");
        assert!(v.context_warning && !v.context_error);
        let spans = stats_spans(&v);
        assert_eq!(spans[0].text, "$0.005 ");
        assert_eq!(spans[1].tint, Some(Tint::Orange));
        let v = StatsData::compose(String::new(), ctx(Some(45_000), None), "m".into());
        assert_eq!(v.text, "45k context");
        assert_eq!(v.context_percent, None);
        let v = StatsData::compose(String::new(), ctx(None, None), "m".into());
        assert_eq!(v.text, "");
        assert!(v.available);
        assert!(stats_spans(&v).is_empty());
    }
}
