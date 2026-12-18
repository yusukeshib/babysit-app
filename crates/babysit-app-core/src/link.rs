//! `babysit://` URLs, which babysit's pi extension puts on its widget rows.
//!
//! `babysit://open?host=<host>&session=<id>` names one babysit session; both
//! values are percent-encoded (`ts://` hosts contain `://`). `host` is
//! `local`, an SSH destination or `ts://<name>`, and defaults to `local`.
//! Other query parameters are ignored. A link comes from any session's
//! output, and its host becomes an argument of `babysit` (and of `ssh`),
//! so a host that is empty, starts with `-` (an option) or holds
//! whitespace or control characters is refused ([`check_host`]).
//!
//! `local` is relative: it is the machine that made the link. A pi session
//! on another host names the sessions it starts there `local`, so a link
//! shown in a session's view means that session's host ([`resolve`]).
//! babysit names this machine `ts://<name>` on other machines' links; that
//! is this machine's `local`.

use std::fmt;

use url::Url;

use crate::transport::SessionRef;

/// The URL scheme the app registers for.
pub const SCHEME: &str = "babysit";

/// What a `babysit://` URL asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Link {
    /// Open the session in the window.
    Open(SessionRef),
}

/// Why a URL is not a usable `babysit://` link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkError {
    Malformed(String),
    Scheme(String),
    UnknownAction(String),
    MissingSession,
    Empty(&'static str),
    Repeated(&'static str),
    /// The host is not one babysit could be given (see [`check_host`]).
    BadHost(String),
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Malformed(e) => write!(f, "malformed URL: {e}"),
            Self::Scheme(s) => write!(f, "not a {SCHEME}:// URL (scheme {s:?})"),
            Self::UnknownAction(a) => write!(f, "unknown action {a:?}"),
            Self::MissingSession => write!(f, "no session parameter"),
            Self::Empty(p) => write!(f, "empty {p} parameter"),
            Self::Repeated(p) => write!(f, "repeated {p} parameter"),
            Self::BadHost(h) => write!(f, "not a host: {h:?}"),
        }
    }
}

impl std::error::Error for LinkError {}

/// The schemes of the links the app opens: web links, and `babysit://`
/// links, which open a session in the window.
pub const OPENABLE_SCHEMES: [&str; 3] = ["http", "https", SCHEME];

/// Whether the app opens `url` when it is clicked. Links come from any pi
/// session on any host (extension texts, transcripts), so only web and
/// `babysit://` links open: the system opener would also launch an app
/// for a `file:` URL or a custom scheme, and a text that is not a URL is
/// not a link at all.
pub fn is_openable(url: &str) -> bool {
    Url::parse(url).is_ok_and(|u| OPENABLE_SCHEMES.contains(&u.scheme()))
}

/// The file a link names when its target is a path on the session's host
/// rather than a URL: absolute (`/a/b.png`), from the home directory
/// (`~/a/b.png`) or relative to the session's working directory
/// (`a/b.png`), percent-decoded (`a%20b.png` is `a b.png`). Clicked in a
/// session's view, the app downloads it and opens it, as a file a tool
/// names. `None` for a URL (it has a scheme), an anchor or query of the
/// page (`#x`, `?x`), a network-path reference (`//host/x`), or a path
/// that is empty or holds control characters.
pub fn file_path(target: &str) -> Option<String> {
    let target = target.trim();
    if Url::parse(target) != Err(url::ParseError::RelativeUrlWithoutBase)
        || target.starts_with(['#', '?'])
        || target.starts_with("//")
    {
        return None;
    }
    let path = percent_encoding::percent_decode_str(target)
        .decode_utf8()
        .ok()?;
    (!path.is_empty() && !path.chars().any(char::is_control)).then(|| path.into_owned())
}

/// Parses a `babysit://` URL.
pub fn parse(url: &str) -> Result<Link, LinkError> {
    let url = Url::parse(url).map_err(|e| LinkError::Malformed(e.to_string()))?;
    if url.scheme() != SCHEME {
        return Err(LinkError::Scheme(url.scheme().to_owned()));
    }
    let action = url.host_str().unwrap_or_default();
    if action != "open" || !matches!(url.path(), "" | "/") {
        return Err(LinkError::UnknownAction(format!("{action}{}", url.path())));
    }
    let mut host = None;
    let mut session = None;
    for (key, value) in url.query_pairs() {
        let (slot, name) = match key.as_ref() {
            "host" => (&mut host, "host"),
            "session" => (&mut session, "session"),
            _ => continue,
        };
        if slot.is_some() {
            return Err(LinkError::Repeated(name));
        }
        if value.is_empty() {
            return Err(LinkError::Empty(name));
        }
        *slot = Some(value.into_owned());
    }
    let session = session.ok_or(LinkError::MissingSession)?;
    let host = host.unwrap_or_else(|| "local".to_owned());
    check_host(&host)?;
    Ok(Link::Open(SessionRef::new(host, session)))
}

/// Refuses a link's host that is empty (a `ts://` without a name too),
/// starts with `-` (`ssh` and `babysit` would read it as an option) or
/// holds whitespace or control characters: none names a host, and a
/// link's text comes from any session's output.
pub fn check_host(host: &str) -> Result<(), LinkError> {
    let name = host.strip_prefix("ts://").unwrap_or(host);
    let bad = name.is_empty()
        || name.starts_with('-')
        || host.chars().any(|c| c.is_whitespace() || c.is_control());
    if bad {
        return Err(LinkError::BadHost(host.to_owned()));
    }
    Ok(())
}

/// The `babysit://open` URL naming `session` (the inverse of [`parse`]).
pub fn open_url(session: &SessionRef) -> String {
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("host", &session.host)
        .append_pair("session", &session.id)
        .finish();
    format!("{SCHEME}://open?{query}")
}

/// The host of the session a link names, as the app's sessions are keyed:
/// `local` (the host's default) is the host of the session whose view shows
/// the link (`from`; `None` for a link from outside a session's view, such
/// as the system URL handler, which keeps `local`), and this machine's own
/// tailnet host (`this_host`, `ts://<name>`) is `local`. Other hosts are
/// unchanged.
pub fn resolve(session: SessionRef, from: Option<&str>, this_host: Option<&str>) -> SessionRef {
    let SessionRef { host, id } = session;
    let host = match from {
        Some(from) if host == "local" => from.to_owned(),
        _ => host,
    };
    let host = match this_host {
        Some(me) if host == me => "local".to_owned(),
        _ => host,
    };
    SessionRef::new(host, id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(host: &str, id: &str) -> Result<Link, LinkError> {
        Ok(Link::Open(SessionRef::new(host, id)))
    }

    #[test]
    fn local_session() {
        assert_eq!(
            parse("babysit://open?host=local&session=job-0"),
            open("local", "job-0")
        );
    }

    #[test]
    fn percent_encoded_values() {
        // As encodeURIComponent writes them.
        assert_eq!(
            parse("babysit://open?host=ts%3A%2F%2Fbox&session=a%2Fb%20c%2Bd%26e"),
            open("ts://box", "a/b c+d&e")
        );
        assert_eq!(
            parse("babysit://open?host=me%40build.example&session=x"),
            open("me@build.example", "x")
        );
        assert_eq!(
            parse("babysit://open?session=%E3%81%82"),
            open("local", "あ")
        );
        // Form encoding: `+` is a space.
        assert_eq!(parse("babysit://open?session=a+b"), open("local", "a b"));
    }

    #[test]
    fn open_url_round_trips() {
        for (host, id) in [
            ("local", "job-0"),
            ("ts://box", "a/b c+d&e"),
            ("me@x", "あ"),
        ] {
            let s = SessionRef::new(host, id);
            assert_eq!(parse(&open_url(&s)), Ok(Link::Open(s)));
        }
        assert_eq!(
            open_url(&SessionRef::new("local", "ab12")),
            "babysit://open?host=local&session=ab12"
        );
    }

    #[test]
    fn parameter_order_trailing_slash_and_extra_parameters() {
        assert_eq!(
            parse("babysit://open/?session=s&from=pi&host=ts%3A%2F%2Fbox"),
            open("ts://box", "s")
        );
    }

    #[test]
    fn host_defaults_to_local() {
        assert_eq!(parse("babysit://open?session=s"), open("local", "s"));
    }

    #[test]
    fn missing_or_bad_parameters() {
        assert_eq!(
            parse("babysit://open?host=local"),
            Err(LinkError::MissingSession)
        );
        assert_eq!(parse("babysit://open"), Err(LinkError::MissingSession));
        assert_eq!(
            parse("babysit://open?session="),
            Err(LinkError::Empty("session"))
        );
        assert_eq!(
            parse("babysit://open?host=&session=s"),
            Err(LinkError::Empty("host"))
        );
        assert_eq!(
            parse("babysit://open?session=a&session=b"),
            Err(LinkError::Repeated("session"))
        );
    }

    /// A host that could be read as an option, or is no name at all, is
    /// refused.
    #[test]
    fn bad_hosts() {
        for host in [
            "-oProxyCommand=touch%20x",
            "ts%3A%2F%2F-x",
            "ts%3A%2F%2F",
            "a%20b",
            "a%09b",
            "box%0A",
            "box%00",
            "box%7F",
            "%E2%80%83box",
        ] {
            let url = format!("babysit://open?host={host}&session=s");
            assert!(
                matches!(parse(&url), Err(LinkError::BadHost(_))),
                "{url}: {:?}",
                parse(&url)
            );
        }
        // Spaces as `+` (form encoding) too.
        assert!(matches!(
            parse("babysit://open?host=a+b&session=s"),
            Err(LinkError::BadHost(_))
        ));
        // A dash inside a name is fine.
        assert_eq!(
            parse("babysit://open?host=ts%3A%2F%2Fyusuke-t4&session=s"),
            open("ts://yusuke-t4", "s")
        );
        assert_eq!(
            parse("babysit://open?host=me%40a-b.example&session=s"),
            open("me@a-b.example", "s")
        );
    }

    #[test]
    fn other_urls() {
        assert_eq!(
            parse("babysit://close?session=s"),
            Err(LinkError::UnknownAction("close".into()))
        );
        assert_eq!(
            parse("babysit://open/extra?session=s"),
            Err(LinkError::UnknownAction("open/extra".into()))
        );
        assert_eq!(
            parse("babysit-app://open?session=s"),
            Err(LinkError::Scheme("babysit-app".into()))
        );
        assert!(matches!(parse("not a url"), Err(LinkError::Malformed(_))));
    }

    #[test]
    fn only_web_and_babysit_links_are_openable() {
        for url in [
            "https://example.com/a",
            "http://localhost:8080",
            "HTTPS://EXAMPLE.COM",
            "babysit://open?session=ab12",
        ] {
            assert!(is_openable(url), "{url}");
        }
        for url in [
            "file:///Applications/Calculator.app",
            "javascript:alert(1)",
            "x-custom-app://do",
            "not a url",
            "",
        ] {
            assert!(!is_openable(url), "{url}");
        }
    }

    #[test]
    fn file_paths() {
        for (target, path) in [
            ("/Users/me/a.png", "/Users/me/a.png"),
            ("~/.box/w/tmp/preview/a.png", "~/.box/w/tmp/preview/a.png"),
            ("tmp/a.png", "tmp/a.png"),
            ("./a.png", "./a.png"),
            ("../a.png", "../a.png"),
            (" /a b.png ", "/a b.png"),
            ("/a%20b%E3%81%82.png", "/a bあ.png"),
            ("/a#b.png", "/a#b.png"),
            ("-x.png", "-x.png"),
        ] {
            assert_eq!(file_path(target).as_deref(), Some(path), "{target}");
        }
        for target in [
            "https://example.com/a.png",
            "babysit://open?session=s",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "mailto:a@b.c",
            "//example.com/a.png",
            "#heading",
            "?q",
            "",
            "  ",
            "/a%0Ab",
            "/a%FF",
        ] {
            assert_eq!(file_path(target), None, "{target}");
        }
    }

    /// `url` parsed and resolved as when it is clicked in the view of a
    /// session on `from` (`None`: from the URL handler), on the machine
    /// `ts://me`.
    fn resolved(url: &str, from: Option<&str>) -> SessionRef {
        let Ok(Link::Open(s)) = parse(url) else {
            panic!("{url} opens a session")
        };
        resolve(s, from, Some("ts://me"))
    }

    #[test]
    fn local_is_the_host_of_the_session_showing_the_link() {
        let url = "babysit://open?host=local&session=t42";
        assert_eq!(
            resolved(url, Some("ts://yusuke-t4")),
            SessionRef::new("ts://yusuke-t4", "t42")
        );
        assert_eq!(
            resolved("babysit://open?session=t42", Some("user@box")),
            SessionRef::new("user@box", "t42"),
            "the default host is local too"
        );
        // In the view of a session on this machine it stays local.
        assert_eq!(
            resolved(url, Some("local")),
            SessionRef::new("local", "t42")
        );
    }

    #[test]
    fn local_from_outside_a_session_is_this_machine() {
        assert_eq!(
            resolved("babysit://open?host=local&session=s", None),
            SessionRef::new("local", "s")
        );
    }

    #[test]
    fn this_machines_tailnet_host_is_local() {
        for from in [None, Some("local"), Some("ts://yusuke-t4")] {
            assert_eq!(
                resolved("babysit://open?host=ts%3A%2F%2Fme&session=s", from),
                SessionRef::new("local", "s"),
                "from {from:?}"
            );
        }
        // Not percent-encoded, as some writers leave it.
        assert_eq!(
            resolved("babysit://open?host=ts://me&session=s", None),
            SessionRef::new("local", "s")
        );
        // `local` in the view of a session shown under this machine's
        // tailnet host is local as well.
        assert_eq!(
            resolved("babysit://open?host=local&session=s", Some("ts://me")),
            SessionRef::new("local", "s")
        );
        // Without a tailnet host of its own, nothing maps to local.
        let Ok(Link::Open(s)) = parse("babysit://open?host=ts%3A%2F%2Fme&session=s") else {
            panic!()
        };
        assert_eq!(resolve(s, None, None), SessionRef::new("ts://me", "s"));
    }

    #[test]
    fn other_hosts_are_unchanged() {
        for from in [None, Some("local"), Some("ts://yusuke-t4")] {
            assert_eq!(
                resolved("babysit://open?host=ts%3A%2F%2Fyusuke-t4-2&session=s", from),
                SessionRef::new("ts://yusuke-t4-2", "s"),
                "from {from:?}"
            );
            assert_eq!(
                resolved("babysit://open?host=ts://yusuke-t4-2&session=s", from),
                SessionRef::new("ts://yusuke-t4-2", "s"),
                "not percent-encoded, from {from:?}"
            );
            assert_eq!(
                resolved("babysit://open?host=me%40build.example&session=s", from),
                SessionRef::new("me@build.example", "s"),
                "from {from:?}"
            );
            // Not this machine: `ts://me-2` is another name.
            assert_eq!(
                resolved("babysit://open?host=ts%3A%2F%2Fme-2&session=s", from),
                SessionRef::new("ts://me-2", "s"),
                "from {from:?}"
            );
        }
    }
}
