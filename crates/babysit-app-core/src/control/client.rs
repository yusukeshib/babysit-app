//! A client of the control socket (a second start of the app; the CLI).

use std::io::{self, BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixStream;
use std::path::Path;

use serde_json::Value;

use super::protocol::{Call, Request, Response};
use crate::engine::Event;

/// A connection to the running app's control socket.
pub struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
}

impl Client {
    /// Connects to the socket at `path`.
    pub fn connect(path: &Path) -> io::Result<Self> {
        Self::new(UnixStream::connect(path)?)
    }

    pub(super) fn new(stream: UnixStream) -> io::Result<Self> {
        Ok(Self {
            reader: BufReader::new(stream.try_clone()?),
            writer: stream,
            next_id: 1,
        })
    }

    /// Sends `call` and waits for its response: the outer error is the
    /// connection's, the inner one the request's.
    pub fn call(&mut self, call: Call) -> io::Result<Result<Value, String>> {
        let id = self.next_id;
        let request = serde_json::to_value(Request { id, call }).map_err(io::Error::other)?;
        self.send(request)
    }

    /// Sends a request given as JSON, `{"method": ..., ...}` without its
    /// `id`, and waits for its response, as [`Self::call`] does. The app
    /// reads it: a request this client's [`Call`] would not take (an
    /// action of a newer app) still goes, and a bad one is the app's
    /// error.
    pub fn call_json(
        &mut self,
        mut request: serde_json::Map<String, Value>,
    ) -> io::Result<Result<Value, String>> {
        request.insert("id".to_owned(), self.next_id.into());
        self.send(Value::Object(request))
    }

    fn send(&mut self, request: Value) -> io::Result<Result<Value, String>> {
        let id = self.next_id;
        self.next_id += 1;
        let mut line = serde_json::to_vec(&request).map_err(io::Error::other)?;
        line.push(b'\n');
        self.writer.write_all(&line)?;
        self.writer.flush()?;
        loop {
            let response: Response = serde_json::from_str(&self.read_line()?)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if response.id == Some(id) || response.id.is_none() {
                return Ok(response.outcome.into_result());
            }
        }
    }

    /// The next event of a subscribed connection ([`Call::Subscribe`]);
    /// `None` once the app closed it.
    pub fn next_event(&mut self) -> io::Result<Option<Event>> {
        match self.read_line() {
            Ok(line) => serde_json::from_str(&line)
                .map(Some)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Sets a timeout for reading responses and events.
    pub fn set_read_timeout(&self, timeout: Option<std::time::Duration>) -> io::Result<()> {
        self.writer.set_read_timeout(timeout)
    }

    fn read_line(&mut self) -> io::Result<String> {
        let mut line = String::new();
        if self.reader.read_line(&mut line)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the app closed the connection",
            ));
        }
        Ok(line)
    }
}
