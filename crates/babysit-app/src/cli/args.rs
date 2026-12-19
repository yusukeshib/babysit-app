//! Parsers of the control commands' arguments (clap value parsers: a bad
//! value is a usage error, exit status 2).

use std::time::Duration;

use serde_json::Value;

/// An action's argument: `key=value` (the value is a string) or
/// `key:=json` (the value is JSON), as httpie takes them.
pub fn parse_pair(s: &str) -> Result<(String, Value), String> {
    let (key, value) = s
        .split_once('=')
        .ok_or_else(|| format!("`{s}`: expected key=value or key:=json"))?;
    let (key, value) = match key.strip_suffix(':') {
        Some(key) => (
            key,
            serde_json::from_str(value).map_err(|e| format!("`{s}`: the value is no JSON: {e}"))?,
        ),
        None => (key, Value::String(value.to_owned())),
    };
    if key.is_empty() {
        return Err(format!("`{s}`: the key is empty"));
    }
    Ok((key.to_owned(), value))
}

/// A JSON value.
pub fn parse_json(s: &str) -> Result<Value, String> {
    serde_json::from_str(s).map_err(|e| format!("not JSON: {e}"))
}

/// How long to wait: `None` waits for ever.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Timeout(pub Option<Duration>);

impl std::fmt::Display for Timeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            None => f.write_str("never"),
            Some(d) => write!(f, "{d:?}"),
        }
    }
}

/// A duration: a number with `ms`, `s` (the default), `m` or `h`, e.g.
/// `30s`, `1.5m`, `500ms`; `0` is no timeout.
pub fn parse_timeout(s: &str) -> Result<Timeout, String> {
    let t = s.trim();
    let (number, unit) = match t.find(|c: char| !(c.is_ascii_digit() || c == '.')) {
        Some(i) => t.split_at(i),
        None => (t, "s"),
    };
    let n: f64 = number
        .parse()
        .map_err(|_| format!("`{s}`: expected a duration such as 30s, 500ms, 2m or 1h"))?;
    let seconds = match unit {
        "ms" => n / 1000.,
        "s" => n,
        "m" => n * 60.,
        "h" => n * 3600.,
        _ => return Err(format!("`{s}`: the unit is one of ms, s, m and h")),
    };
    if !seconds.is_finite() || seconds < 0. {
        return Err(format!("`{s}`: not a duration"));
    }
    Ok(Timeout(
        (seconds > 0.).then(|| Duration::from_secs_f64(seconds)),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pairs_are_strings_or_json() {
        assert_eq!(
            parse_pair("host=local"),
            Ok(("host".into(), json!("local")))
        );
        // Only the first `=` splits.
        assert_eq!(parse_pair("text=a=b"), Ok(("text".into(), json!("a=b"))));
        assert_eq!(parse_pair("text="), Ok(("text".into(), json!(""))));
        // A string that looks like JSON stays a string.
        assert_eq!(parse_pair("n=1"), Ok(("n".into(), json!("1"))));
        assert_eq!(parse_pair("n:=1"), Ok(("n".into(), json!(1))));
        assert_eq!(
            parse_pair("confirmed:=true"),
            Ok(("confirmed".into(), json!(true)))
        );
        assert_eq!(
            parse_pair(r#"files:=["a", "b"]"#),
            Ok(("files".into(), json!(["a", "b"])))
        );
        assert_eq!(parse_pair(r#"id:="x""#), Ok(("id".into(), json!("x"))));
        assert!(parse_pair("n:=nope").is_err());
        assert!(parse_pair("noequals").is_err());
        assert!(parse_pair("=v").is_err());
        assert!(parse_pair(":=1").is_err());
    }

    #[test]
    fn timeouts_have_units_and_zero_is_none() {
        let secs = |s: f64| Timeout(Some(Duration::from_secs_f64(s)));
        assert_eq!(parse_timeout("30s"), Ok(secs(30.)));
        assert_eq!(parse_timeout("30"), Ok(secs(30.)));
        assert_eq!(parse_timeout("500ms"), Ok(secs(0.5)));
        assert_eq!(parse_timeout("1.5m"), Ok(secs(90.)));
        assert_eq!(parse_timeout("2h"), Ok(secs(7200.)));
        assert_eq!(parse_timeout("0"), Ok(Timeout(None)));
        assert_eq!(parse_timeout("0s"), Ok(Timeout(None)));
        assert!(parse_timeout("soon").is_err());
        assert!(parse_timeout("5d").is_err());
        assert!(parse_timeout("").is_err());
    }
}
