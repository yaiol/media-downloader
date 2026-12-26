//! The link to the browser extension that hands over fresh cookies, when a site wants a signed-in visitor.
//!
//! A cookies file exported from a browser goes stale: the browser rotates its session cookies while it is open. So nothing is kept.
//! The extension holds a request open on a small server of this app (`GET /wait`, up to `HOLD`); when a download or a lookup fails
//! because the site wants a sign-in, `Link::ask` hands the link to that waiting request, the extension reads the cookies from the
//! browser and answers with `POST /cookies` (a Netscape cookies file), and the answer is written to a file for the one retry.
//! The file is deleted when the last retry that uses it is over.
//!
//! Only this computer can reach the server, and only a request that carries the extension's header and names this machine as its
//! host is served: a page in a browser cannot send that header without a permission the server never gives (no CORS), and a page
//! that reached the port through a rebound name carries its own name as the host. The server never sends a cookie anywhere, it only
//! receives them.

use std::{
    collections::HashMap,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

/// The port the extension looks on. Fixed, because the extension has no other way to find the app; a second copy of the app (a dev
/// run beside an installed one) finds it taken and has no link.
pub const PORT: u16 = 47651;
/// The header every request of the extension carries.
pub const HEADER: &str = "x-yaiol-bridge";

/// How long a waiting request is held before it is answered "nothing yet" (the extension then asks again).
const HOLD: Duration = Duration::from_secs(20);
/// An extension that waited this recently is there. A browser puts the extension's script to sleep now and then; it wakes in a minute.
const PRESENT: Duration = Duration::from_secs(75);
/// How long a retry waits for the cookies once the extension was asked.
const ANSWER: Duration = Duration::from_secs(40);
/// Cookies fetched this recently, for the same site, and still in use by another retry, are used again instead of asked for again.
const REUSE: Duration = Duration::from_secs(30);
/// A link younger than this that has not met an extension yet is still looking: the extension's alarm comes round every 30 s.
const GRACE: Duration = Duration::from_secs(35);
const MAX_BODY: usize = 4 * 1024 * 1024;

#[derive(Default)]
struct State {
    /// The link a retry is waiting to get cookies for.
    asked: Option<String>,
    /// The waiting request took it.
    handed: bool,
    /// What the extension answered (empty = it had nothing).
    answer: Option<String>,
    /// When a waiting request last began or ended: the extension is there.
    seen: Option<Instant>,
    /// How many retries use the file now.
    users: usize,
    fresh: Option<(Instant, String)>,
}

/// What the window shows of the link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bridge {
    /// No extension waits on the app.
    Off,
    /// The app is asking the extension for cookies right now, or has just started and has not yet had time to meet one.
    Checking,
    /// An extension waits on the app.
    On,
}

pub struct Link {
    started: Instant,
    state: Mutex<State>,
    changed: Condvar,
    file: PathBuf,
    /// One question at a time: the extension answers the one it was last asked.
    turn: Mutex<()>,
}

/// Fresh cookies in a file, for as long as this lives; the last one to go deletes the file.
pub struct Fresh {
    link: Arc<Link>,
    path: PathBuf,
}

impl Fresh {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Fresh {
    fn drop(&mut self) {
        let mut s = lock(&self.link.state);
        s.users = s.users.saturating_sub(1);
        if s.users == 0 {
            s.fresh = None;
            let _ = std::fs::remove_file(&self.link.file);
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The host of a link, lower case: what the cookies are for.
fn host_of(url: &str) -> String {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    host.rsplit('@').next().unwrap_or("").split(':').next().unwrap_or("").to_ascii_lowercase()
}

impl Link {
    /// A link that keeps its cookies in `file` (one left behind by a crash is removed).
    pub fn new(file: PathBuf) -> Arc<Link> {
        let _ = std::fs::remove_file(&file);
        Arc::new(Link { started: Instant::now(), state: Mutex::new(State::default()), changed: Condvar::new(), file, turn: Mutex::new(()) })
    }

    /// `new`, listening on [`PORT`]. When the port is taken the link is made all the same and no extension ever reaches it.
    pub fn start(file: PathBuf) -> Arc<Link> {
        let link = Link::new(file);
        match TcpListener::bind(("127.0.0.1", PORT)) {
            Ok(listener) => link.listen(listener),
            Err(e) => crate::log::error("cookie link", &format!("port {PORT} is not free, no extension can be reached: {e}")),
        }
        link
    }

    pub fn listen(self: &Arc<Self>, listener: TcpListener) {
        let port = listener.local_addr().map(|a| a.port()).unwrap_or(PORT);
        let link = self.clone();
        thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let link = link.clone();
                thread::spawn(move || link.serve(conn, port));
            }
        });
    }

    /// What to show: asking now or still looking for the extension = checking; an extension seen lately = on; else off.
    pub fn state(&self) -> Bridge {
        let s = lock(&self.state);
        if s.asked.is_some() {
            Bridge::Checking
        } else if s.seen.is_some_and(|t| t.elapsed() < PRESENT) {
            Bridge::On
        } else if s.seen.is_none() && self.started.elapsed() < GRACE {
            Bridge::Checking
        } else {
            Bridge::Off
        }
    }

    /// Is an extension waiting on this link (or was one a moment ago)?
    pub fn present(&self) -> bool {
        lock(&self.state).seen.is_some_and(|t| t.elapsed() < PRESENT)
    }

    /// Ask the extension for the cookies of the site `url` is on. `None` when there is no extension, it has none for that site, or it
    /// did not answer in time: the caller goes on to the next sign-in.
    pub fn ask(self: &Arc<Self>, url: &str) -> Option<Fresh> {
        let _turn = lock(&self.turn);
        let host = host_of(url);
        let mut s = lock(&self.state);
        if s.users > 0 && s.fresh.as_ref().is_some_and(|(at, h)| *h == host && at.elapsed() < REUSE) && self.file.is_file() {
            s.users += 1;
            return Some(Fresh { link: self.clone(), path: self.file.clone() });
        }
        if s.seen.is_none_or(|t| t.elapsed() >= PRESENT) {
            return None;
        }
        s.asked = Some(url.to_owned());
        s.handed = false;
        s.answer = None;
        self.changed.notify_all();
        let deadline = Instant::now() + ANSWER;
        while s.answer.is_none() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            s = self.changed.wait_timeout(s, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        s.asked = None;
        let text = s.answer.take().filter(|t| t.lines().any(|l| !l.trim().is_empty() && !l.starts_with("# ")))?;
        if let Some(dir) = self.file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(e) = std::fs::write(&self.file, text) {
            crate::log::error("cookie link", &format!("cannot write the cookies file: {e}"));
            return None;
        }
        s.users += 1;
        s.fresh = Some((Instant::now(), host));
        Some(Fresh { link: self.clone(), path: self.file.clone() })
    }

    fn serve(&self, mut conn: TcpStream, port: u16) {
        let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
        let Some((method, path, headers, body)) = read_request(&mut conn) else { return };
        let host_ok = headers.get("host").is_some_and(|h| *h == format!("127.0.0.1:{port}") || *h == format!("localhost:{port}"));
        if !host_ok || !headers.contains_key(HEADER) {
            respond(&mut conn, 403, "text/plain", b"");
            return;
        }
        match (method.as_str(), path.as_str()) {
            ("GET", "/wait") => {
                let mut s = lock(&self.state);
                s.seen = Some(Instant::now());
                let deadline = Instant::now() + HOLD;
                loop {
                    if s.asked.is_some() && !s.handed {
                        s.handed = true;
                        let said = serde_json::json!({ "url": s.asked.clone().unwrap_or_default() }).to_string();
                        drop(s);
                        respond(&mut conn, 200, "application/json", said.as_bytes());
                        return;
                    }
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    s = self.changed.wait_timeout(s, left).unwrap_or_else(|e| e.into_inner()).0;
                }
                s.seen = Some(Instant::now());
                drop(s);
                respond(&mut conn, 204, "text/plain", b"");
            }
            ("POST", "/cookies") => {
                let mut s = lock(&self.state);
                if s.asked.is_some() && s.answer.is_none() {
                    s.answer = Some(String::from_utf8_lossy(&body).into_owned());
                    self.changed.notify_all();
                }
                drop(s);
                respond(&mut conn, 204, "text/plain", b"");
            }
            _ => respond(&mut conn, 404, "text/plain", b""),
        }
    }
}

type Request = (String, String, HashMap<String, String>, Vec<u8>);

/// The method, the path, the headers (names in lower case) and the body of one request; `None` for anything malformed or too large.
fn read_request(conn: &mut TcpStream) -> Option<Request> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 16 * 1024 {
            return None;
        }
        match conn.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => return None,
        }
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split_whitespace();
    let (method, path) = (first.next()?.to_owned(), first.next()?.to_owned());
    let headers: HashMap<String, String> = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned())).collect();
    let length: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    if length > MAX_BODY {
        return None;
    }
    let mut body = vec![0u8; length];
    conn.read_exact(&mut body).ok()?;
    Some((method, path, headers, body))
}

fn respond(conn: &mut TcpStream, status: u16, kind: &str, body: &[u8]) {
    let reason = match status {
        200 => "OK",
        204 => "No Content",
        403 => "Forbidden",
        _ => "Not Found",
    };
    let head = format!("HTTP/1.1 {status} {reason}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n", body.len());
    let _ = conn.write_all(head.as_bytes()).and_then(|_| conn.write_all(body));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(port: u16, method: &str, path: &str, host: &str, header: bool, body: &str) -> (u16, String) {
        let mut conn = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let bridge = if header { format!("{HEADER}: 1\r\n") } else { String::new() };
        write!(conn, "{method} {path} HTTP/1.1\r\nHost: {host}\r\n{bridge}Content-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        let mut said = String::new();
        conn.read_to_string(&mut said).unwrap();
        let status = said.split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, said.split("\r\n\r\n").nth(1).unwrap_or("").to_owned())
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("mdld-cookie-link-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn listening(name: &str) -> (Arc<Link>, u16, PathBuf) {
        let dir = scratch(name);
        let link = Link::new(dir.join("cookies.txt"));
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        link.listen(listener);
        (link, port, dir)
    }

    #[test]
    fn with_no_extension_waiting_nothing_is_asked() {
        let (link, _, dir) = listening("none");
        assert!(!link.present());
        assert!(link.ask("https://www.youtube.com/watch?v=x").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_request_without_the_header_or_for_another_host_is_refused() {
        let (_, port, dir) = listening("refused");
        assert_eq!(request(port, "POST", "/cookies", &format!("127.0.0.1:{port}"), false, "x").0, 403);
        assert_eq!(request(port, "POST", "/cookies", "evil.example:80", true, "x").0, 403);
        assert_eq!(request(port, "GET", "/nothing", &format!("localhost:{port}"), true, "").0, 404);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_extension_is_asked_answers_and_the_file_goes_when_the_retry_is_over() {
        let (link, port, dir) = listening("flow");
        let host = format!("127.0.0.1:{port}");
        // The extension: waits, is told which link, answers with a cookies file.
        let extension = {
            let host = host.clone();
            thread::spawn(move || {
                let (status, body) = request(port, "GET", "/wait", &host, true, "");
                assert_eq!(status, 200);
                let cookies = "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t0\tSID\tabc\n";
                assert_eq!(request(port, "POST", "/cookies", &host, true, cookies).0, 204);
                body
            })
        };
        // The first wait has to be under way before a retry can see the extension.
        let started = Instant::now();
        while !link.present() && started.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(link.present());
        let fresh = link.ask("https://www.youtube.com/watch?v=x").expect("the extension answered");
        assert!(std::fs::read_to_string(fresh.path()).unwrap().contains("SID\tabc"));
        let told = extension.join().unwrap();
        assert!(told.contains("youtube.com/watch?v=x"), "{told}");
        // A second retry for the same site, while the first still runs, uses the same cookies without asking again.
        let again = link.ask("https://www.youtube.com/watch?v=y").expect("the same cookies");
        assert_eq!(again.path(), fresh.path());
        let file = fresh.path().to_owned();
        drop(fresh);
        assert!(file.is_file(), "still in use by the second retry");
        drop(again);
        assert!(!file.exists(), "the last retry to finish removes the cookies");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_extension_with_no_cookies_for_the_site_means_no_sign_in() {
        let (link, port, dir) = listening("empty");
        let host = format!("127.0.0.1:{port}");
        let extension = {
            let host = host.clone();
            thread::spawn(move || {
                assert_eq!(request(port, "GET", "/wait", &host, true, "").0, 200);
                request(port, "POST", "/cookies", &host, true, "").0
            })
        };
        let started = Instant::now();
        while !link.present() && started.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(link.ask("https://example.com/v").is_none());
        assert_eq!(extension.join().unwrap(), 204);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_state_is_checking_while_looking_or_asking_then_on_or_off() {
        let (link, port, dir) = listening("state");
        assert_eq!(link.state(), Bridge::Checking, "a new link is still looking for its extension");
        let host = format!("127.0.0.1:{port}");
        let extension = {
            let host = host.clone();
            thread::spawn(move || {
                assert_eq!(request(port, "GET", "/wait", &host, true, "").0, 200);
                // The retry is waiting for this answer.
                thread::sleep(Duration::from_millis(300));
                request(port, "POST", "/cookies", &host, true, "").0
            })
        };
        let started = Instant::now();
        while !link.present() && started.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(link.state(), Bridge::On);
        let asking = {
            let link = link.clone();
            thread::spawn(move || link.ask("https://example.com/v").is_none())
        };
        let started = Instant::now();
        while link.state() != Bridge::Checking && started.elapsed() < Duration::from_secs(5) {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(link.state(), Bridge::Checking, "asking");
        assert!(asking.join().unwrap());
        extension.join().unwrap();
        assert_eq!(link.state(), Bridge::On, "answered, and still there");
        // Once it has met an extension, a link that has not heard from it for a while is off, not checking.
        lock(&link.state).seen = Some(Instant::now() - PRESENT - Duration::from_secs(1));
        assert_eq!(link.state(), Bridge::Off);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_host_of_a_link_is_what_the_cookies_are_for() {
        assert_eq!(host_of("https://www.YouTube.com/watch?v=x"), "www.youtube.com");
        assert_eq!(host_of("http://user@host.example:8080/a"), "host.example");
        assert_eq!(host_of("youtu.be/abc"), "youtu.be");
    }
}
