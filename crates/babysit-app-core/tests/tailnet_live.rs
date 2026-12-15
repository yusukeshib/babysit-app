//! [`TailnetTransport`] against a real `babysit serve`, read-only: set
//! `BABYSIT_APP_TAILNET_HOST=ts://<name>` on a machine whose OS Tailscale is
//! logged in as the host's owner. Skipped without it (CI has no tailnet).

use std::time::Duration;

use babysit_app_core::transport::{SessionScope, TailnetTransport, Transport as _};
use futures::io::AsyncReadExt as _;

#[test]
fn reads_hosts_list_events_status_and_log() {
    let Ok(host) = std::env::var("BABYSIT_APP_TAILNET_HOST") else {
        eprintln!("BABYSIT_APP_TAILNET_HOST is not set; skipped");
        return;
    };
    let t = TailnetTransport::new();
    async_io::block_on(async {
        let hosts = t.hosts(std::slice::from_ref(&host)).await.unwrap();
        assert!(hosts.iter().any(|h| h.host == host), "{hosts:?}");
        eprintln!("hosts: {hosts:?}");

        let rows = t.list(&host, SessionScope::ALL).await.unwrap();
        eprintln!("{} sessions on {host}", rows.len());
        assert!(rows.iter().all(|r| r.host == host));

        // The event stream starts with `hello`.
        let mut events = t.events(&host, SessionScope::ALL).unwrap();
        let mut first = Vec::new();
        let mut byte = [0u8; 1];
        while first.last() != Some(&b'\n') {
            events.reader.read_exact(&mut byte).await.unwrap();
            first.push(byte[0]);
        }
        let hello: serde_json::Value = serde_json::from_slice(&first).unwrap();
        eprintln!("first event: {hello}");
        drop(events);

        // The first of a few sessions that has output.
        let mut found = None;
        for row in rows.iter().take(10) {
            let session = row.session_ref();
            let status = t.status(&session).await.unwrap();
            if status.output_bytes > 0 {
                found = Some((session, status));
                break;
            }
        }
        if let Some((session, status)) = found {
            eprintln!("{}: {status:?}", session.id);
            // The last few KiB of its output, to the current end.
            let since = status.output_bytes.saturating_sub(4096);
            let mut log = t.log(&session, since, false).unwrap();
            let mut out = Vec::new();
            let read = log.reader.read_to_end(&mut out);
            let timer = async {
                async_io::Timer::after(Duration::from_secs(20)).await;
                Ok(0)
            };
            futures::pin_mut!(read, timer);
            futures::future::select(read, timer)
                .await
                .factor_first()
                .0
                .unwrap();
            eprintln!("read {} bytes of {}", out.len(), session.id);
            assert_eq!(out.len() as u64, status.output_bytes - since);
        }
    });
}
