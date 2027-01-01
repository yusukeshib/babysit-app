//! `app.fetch` where there is no curl (iOS): through the system's
//! `NSURLSession`.

use std::time::Duration;

use block2::RcBlock;
use objc2_foundation::{
    NSData, NSError, NSHTTPURLResponse, NSMutableURLRequest, NSString, NSURL, NSURLResponse,
    NSURLSession, NSURLSessionConfiguration,
};

use super::jobs::Reply;

/// Blocks until the answer is there; redirects are followed. Nothing is
/// kept between two requests: no cookies, no cache.
pub(super) fn fetch(
    url: &str,
    method: &str,
    headers: &[(String, String)],
    body: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<Reply, String> {
    let at = NSURL::URLWithString(&NSString::from_str(url))
        .ok_or_else(|| format!("`{url}` is not a URL"))?;
    let config = NSURLSessionConfiguration::ephemeralSessionConfiguration();
    config.setTimeoutIntervalForRequest(timeout.as_secs_f64());
    config.setTimeoutIntervalForResource(timeout.as_secs_f64());
    let session = NSURLSession::sessionWithConfiguration(&config);
    let request = NSMutableURLRequest::requestWithURL(&at);
    request.setHTTPMethod(&NSString::from_str(method));
    for (k, v) in headers {
        let (k, v) = (NSString::from_str(k), NSString::from_str(v));
        request.setValue_forHTTPHeaderField(Some(&v), &k);
    }
    if let Some(body) = body {
        request.setHTTPBody(Some(&NSData::from_vec(body)));
    }
    let (send, done) = std::sync::mpsc::channel();
    let answer = RcBlock::new(
        move |data: *mut NSData, response: *mut NSURLResponse, error: *mut NSError| {
            // SAFETY: each is null or valid during the call.
            let (data, response, error) =
                unsafe { (data.as_ref(), response.as_ref(), error.as_ref()) };
            let _ = send.send(read(data, response, error));
        },
    );
    // SAFETY: the block has the signature asked for, and what it holds can
    // go to another thread.
    let task = unsafe { session.dataTaskWithRequest_completionHandler(&request, &answer) };
    task.resume();
    let out = done.recv_timeout(timeout + Duration::from_secs(5));
    // Lets go of the session, and of a request that still runs.
    session.invalidateAndCancel();
    out.unwrap_or_else(|_| Err(format!("took longer than {} s", timeout.as_secs_f64())))
}

fn read(
    data: Option<&NSData>,
    response: Option<&NSURLResponse>,
    error: Option<&NSError>,
) -> Result<Reply, String> {
    if let Some(e) = error {
        return Err(e.localizedDescription().to_string());
    }
    let response = response
        .and_then(|r| r.downcast_ref::<NSHTTPURLResponse>())
        .ok_or("no answer")?;
    let all = response.allHeaderFields();
    let (names, values) = all.to_vecs();
    let headers = names
        .iter()
        .zip(&values)
        .filter_map(|(k, v)| {
            let k = k.downcast_ref::<NSString>()?.to_string();
            Some((
                k.to_ascii_lowercase(),
                v.downcast_ref::<NSString>()?.to_string(),
            ))
        })
        .collect();
    Ok(Reply::Fetch {
        status: u16::try_from(response.statusCode()).map_err(|e| e.to_string())?,
        headers,
        body: data.map(NSData::to_vec).unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};

    use super::*;

    #[test]
    fn a_request_goes_out_and_its_answer_comes_back() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", server.local_addr().unwrap());
        let served = std::thread::spawn(move || {
            let (mut to, _) = server.accept().unwrap();
            let mut from = BufReader::new(to.try_clone().unwrap());
            let (mut head, mut len) = (String::new(), 0);
            loop {
                let mut line = String::new();
                from.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                let lower = line.to_ascii_lowercase();
                if let Some(n) = lower.strip_prefix("content-length:") {
                    len = n.trim().parse().unwrap();
                }
                head += &lower;
            }
            let mut body = vec![0; len];
            from.read_exact(&mut body).unwrap();
            to.write_all(b"HTTP/1.1 404 No\r\nX-Mine: Yes\r\nContent-Length: 2\r\n\r\n\xff!")
                .unwrap();
            (head, body)
        });
        let sent = [("X-Key".to_owned(), "k1".to_owned())];
        let t = Duration::from_secs(20);
        let got = fetch(&format!("{url}/a"), "PUT", &sent, Some(vec![0, 0xfe]), t).unwrap();
        let (head, body) = served.join().unwrap();
        assert!(
            head.starts_with("put /a ") && head.contains("x-key: k1"),
            "{head}"
        );
        assert_eq!(body, [0, 0xfe]);
        let Reply::Fetch {
            status,
            headers,
            body,
        } = got
        else {
            panic!("{got:?}")
        };
        assert_eq!((status, body), (404, vec![0xff, b'!']));
        assert!(
            headers.contains(&("x-mine".into(), "Yes".into())),
            "{headers:?}"
        );
        // Nobody listens there now.
        assert!(fetch(&url, "GET", &[], None, t).is_err());
    }
}
