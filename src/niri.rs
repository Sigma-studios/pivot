//! niri backend: window state, most-recently-used order, activation and closing through niri's
//! IPC socket (`$NIRI_SOCKET`, JSON lines). The window list and previews still come from the ext
//! foreign-toplevel and image-capture protocols; niri's `ext_foreign_toplevel_handle_v1`
//! identifier is its IPC window id in decimal, which is how the two are joined.
//!
//! The event stream is read without blocking from the daemon's poll loop, so idle cost stays a
//! single sleeping `poll()`.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{json, Value};

pub struct Niri {
    socket: PathBuf,
    events: UnixStream,
    buf: Vec<u8>,
    /// Window id -> window size, for every window niri reported.
    windows: HashMap<u64, Option<(i32, i32)>>,
    /// Most-recently-used order, front = focused (or last focused, while a layer surface such
    /// as pivot's has the keyboard). Seeded from niri's `focus_timestamp`s, then moved on every
    /// focus change. niri debounces its timestamps (750 ms by default), which would make quick
    /// Alt+Tab taps lose track of the window they came from.
    mru: Vec<u64>,
}

impl Niri {
    /// Connects to `$NIRI_SOCKET` and subscribes to the event stream. niri starts the stream with
    /// the full window list, which arrives through [`Niri::dispatch`].
    pub fn connect() -> io::Result<Self> {
        let socket = PathBuf::from(std::env::var_os("NIRI_SOCKET").ok_or_else(|| io::Error::other("NIRI_SOCKET is not set"))?);
        let mut events = UnixStream::connect(&socket)?;
        events.set_read_timeout(Some(Duration::from_secs(5)))?;
        events.write_all(b"\"EventStream\"\n")?;
        let mut reader = BufReader::new(&events);
        let mut reply = String::new();
        reader.read_line(&mut reply)?;
        check_reply(&reply)?;
        // Anything read past the reply line belongs to the event stream.
        let buf = reader.buffer().to_vec();
        events.set_nonblocking(true)?;
        let mut niri = Self { socket, events, buf: Vec::new(), windows: HashMap::new(), mru: Vec::new() };
        niri.feed(&buf);
        Ok(niri)
    }

    pub fn fd(&self) -> BorrowedFd<'_> {
        self.events.as_fd()
    }

    /// Reads whatever the event stream has ready. An error means niri went away.
    pub fn dispatch(&mut self) -> io::Result<()> {
        let mut chunk = [0u8; 16384];
        loop {
            match self.events.read(&mut chunk) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "niri closed the event stream")),
                Ok(n) => self.feed(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
        while let Some(nl) = self.buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=nl).collect();
            match serde_json::from_slice::<Value>(&line) {
                Ok(v) => self.event(&v),
                Err(e) => log::warn!("niri: unparsable event: {e}"),
            }
        }
    }

    fn event(&mut self, v: &Value) {
        let Some((name, ev)) = v.as_object().and_then(|o| o.iter().next()) else { return };
        match name.as_str() {
            "WindowsChanged" => {
                let mut list: Vec<&Value> = ev["windows"].as_array().into_iter().flatten().collect();
                // Focused first, then the most recently focused; never-focused windows last.
                list.sort_by_key(|w| (w["is_focused"].as_bool() != Some(true), std::cmp::Reverse(timestamp(&w["focus_timestamp"]))));
                self.windows.clear();
                self.mru.clear();
                for w in list {
                    self.window_changed(w);
                }
            }
            "WindowOpenedOrChanged" => self.window_changed(&ev["window"]),
            "WindowClosed" => {
                if let Some(id) = ev["id"].as_u64() {
                    self.windows.remove(&id);
                    self.mru.retain(|&w| w != id);
                }
            }
            "WindowFocusChanged" => {
                if let Some(id) = ev["id"].as_u64() {
                    self.touch(id);
                }
            }
            "WindowLayoutsChanged" => {
                for change in ev["changes"].as_array().into_iter().flatten() {
                    if let Some(size) = change[0].as_u64().and_then(|id| self.windows.get_mut(&id)) {
                        *size = window_size(&change[1]).or(*size);
                    }
                }
            }
            _ => {}
        }
    }

    fn window_changed(&mut self, w: &Value) {
        let Some(id) = w["id"].as_u64() else { return };
        let size = self.windows.entry(id).or_default();
        *size = window_size(&w["layout"]).or(*size);
        if w["is_focused"].as_bool() == Some(true) {
            self.touch(id);
        } else if !self.mru.contains(&id) {
            self.mru.push(id);
        }
    }

    fn touch(&mut self, id: u64) {
        self.mru.retain(|&w| w != id);
        self.mru.insert(0, id);
    }

    pub fn size(&self, id: u64) -> Option<(i32, i32)> {
        *self.windows.get(&id)?
    }

    /// Position in most-recently-used order (0 = current window); unknown windows sort last.
    pub fn recency(&self, id: u64) -> usize {
        self.mru.iter().position(|&w| w == id).unwrap_or(usize::MAX)
    }

    pub fn focus(&mut self, id: u64) {
        // Optimistic: the WindowFocusChanged event confirms it shortly.
        self.touch(id);
        self.action(json!({ "FocusWindow": { "id": id } }));
    }

    pub fn close(&self, id: u64) {
        self.action(json!({ "CloseWindow": { "id": id } }));
    }

    /// Sends an action on its own connection, as `niri msg` does (the event stream connection
    /// can't carry requests). The request is written right away, so actions keep their order;
    /// a thread waits for the reply so a busy niri never stalls the daemon.
    fn action(&self, action: Value) {
        let sent = UnixStream::connect(&self.socket).and_then(|mut s| {
            s.write_all(format!("{}\n", json!({ "Action": action })).as_bytes())?;
            s.shutdown(std::net::Shutdown::Write)?;
            Ok(s)
        });
        match sent {
            Ok(s) => {
                std::thread::spawn(move || {
                    let mut reply = String::new();
                    let res = s.set_read_timeout(Some(Duration::from_secs(5)))
                        .and_then(|()| BufReader::new(&s).read_line(&mut reply))
                        .and_then(|_| check_reply(&reply));
                    if let Err(e) = res {
                        log::warn!("niri: {action} failed: {e}");
                    }
                });
            }
            Err(e) => log::warn!("niri: {action} failed: {e}"),
        }
    }
}

fn check_reply(line: &str) -> io::Result<()> {
    let v: Value = serde_json::from_str(line).map_err(|e| io::Error::other(format!("bad reply {line:?}: {e}")))?;
    match v.get("Err") {
        Some(e) => Err(io::Error::other(format!("niri: {e}"))),
        None => Ok(()),
    }
}

fn timestamp(v: &Value) -> Option<Duration> {
    Some(Duration::new(v["secs"].as_u64()?, v["nanos"].as_u64()? as u32))
}

fn window_size(layout: &Value) -> Option<(i32, i32)> {
    let s = &layout["window_size"];
    Some((s[0].as_i64()? as i32, s[1].as_i64()? as i32))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn niri() -> Niri {
        let (a, _b) = UnixStream::pair().unwrap();
        Niri { socket: PathBuf::new(), events: a, buf: Vec::new(), windows: HashMap::new(), mru: Vec::new() }
    }

    fn order(n: &Niri, mut ids: Vec<u64>) -> Vec<u64> {
        ids.sort_by_key(|&id| n.recency(id));
        ids
    }

    #[test]
    fn mru_from_events() {
        let mut n = niri();
        n.feed(concat!(r#"{"WindowsChanged":{"windows":["#,
            r#"{"id":1,"is_focused":false,"focus_timestamp":{"secs":10,"nanos":0},"layout":{"window_size":[800,600]}},"#,
            r#"{"id":2,"is_focused":true,"focus_timestamp":{"secs":5,"nanos":0},"layout":{"window_size":[1000,500]}},"#,
            r#"{"id":3,"is_focused":false,"focus_timestamp":{"secs":20,"nanos":0},"layout":{"window_size":[640,480]}},"#,
            r#"{"id":4,"is_focused":false,"focus_timestamp":null,"layout":{"window_size":[640,480]}}]}}"#, "\n").as_bytes());
        assert_eq!(order(&n, vec![1, 2, 3, 4]), vec![2, 3, 1, 4]);
        assert_eq!(n.size(2), Some((1000, 500)));
        // Quick switches count even though niri hasn't updated the debounced timestamps.
        n.feed(b"{\"WindowFocusChanged\":{\"id\":1}}\n{\"WindowFocusChanged\":{\"id\":null}}\n");
        n.feed(b"{\"WindowFocusChanged\":{\"id\":3}}\n");
        assert_eq!(order(&n, vec![1, 2, 3, 4]), vec![3, 1, 2, 4]);
        // Split across reads.
        n.feed(b"{\"WindowClosed\":");
        n.feed(b"{\"id\":1}}\n");
        assert_eq!(n.recency(1), usize::MAX);
        assert_eq!(order(&n, vec![2, 3, 4]), vec![3, 2, 4]);
        n.feed(br#"{"WindowOpenedOrChanged":{"window":{"id":5,"is_focused":true,"focus_timestamp":null,"layout":{"window_size":[10,10]}}}}"#);
        n.feed(b"\n{\"WindowLayoutsChanged\":{\"changes\":[[3,{\"window_size\":[100,50]}]]}}\n");
        assert_eq!(order(&n, vec![2, 3, 4, 5]), vec![5, 3, 2, 4]);
        assert_eq!(n.size(3), Some((100, 50)));
    }
}
