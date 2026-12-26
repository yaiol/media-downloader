//! The speed relay: a small HTTP proxy on this computer that every download goes through, so that the speed limit can change while they
//! run. It holds ONE budget of bytes per second for all of them together (`Pacer`); what one download does not use, the others get.
//!
//! An `https` address arrives as `CONNECT host:port` and the relay only carries the bytes: the encryption stays between yt-dlp (or the
//! ffmpeg it starts) and the site. Only what comes FROM the site is paced. The relay listens on the loopback address alone.
//!
//! A computer that reaches the internet through a proxy keeps doing so: the relay passes through it (`Upstream`), found where yt-dlp
//! itself looks, in the `*_PROXY` variables, then in the Windows settings. A proxy the relay cannot speak to (SOCKS, `https://`) means
//! no relay at all, so the downloads behave as they would without it.

use std::{
    io::{self, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// The most bytes moved in one go, and the least (a very low limit still moves whole small pieces).
const MOST: usize = 16 * 1024;
const LEAST: usize = 1024;

/// The longest a connection sleeps before it looks at the limit again, so a change is felt at once.
const NAP: Duration = Duration::from_millis(50);

#[derive(Debug)]
struct Budget {
    /// Bytes per second; `None` = no limit.
    rate: Option<u64>,
    /// Bytes that may be moved now.
    ready: f64,
    since: Instant,
    /// Every byte that came from a site since the start.
    moved: u64,
}

/// The shared budget: a bucket that fills at the limit and is emptied by every connection.
#[derive(Debug)]
pub struct Pacer(Mutex<Budget>);

impl Default for Pacer {
    fn default() -> Self {
        Pacer(Mutex::new(Budget { rate: None, ready: 0.0, since: Instant::now(), moved: 0 }))
    }
}

impl Pacer {
    fn budget(&self) -> std::sync::MutexGuard<'_, Budget> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_rate(&self, rate: Option<u64>) {
        let mut b = self.budget();
        b.rate = rate.filter(|r| *r > 0);
        // What was saved up under the old limit is not owed under the new one.
        b.ready = 0.0;
        b.since = Instant::now();
    }

    pub fn rate(&self) -> Option<u64> {
        self.budget().rate
    }

    /// How many bytes came from the sites so far, through every connection.
    pub fn moved(&self) -> u64 {
        self.budget().moved
    }

    fn count(&self, bytes: usize) {
        self.budget().moved += bytes as u64;
    }

    /// Wait until some bytes may be moved, and say how many (never more than `MOST`).
    fn take(&self) -> usize {
        loop {
            let wait = {
                let mut b = self.budget();
                let Some(rate) = b.rate else { return MOST };
                let piece = usize::try_from(rate / 10).unwrap_or(MOST).clamp(LEAST, MOST);
                let now = Instant::now();
                // No more than a fifth of a second is saved up, so a quiet moment is not followed by a burst.
                let cap = (rate as f64 / 5.0).max(piece as f64);
                b.ready = (b.ready + now.duration_since(b.since).as_secs_f64() * rate as f64).min(cap);
                b.since = now;
                if b.ready >= piece as f64 {
                    b.ready -= piece as f64;
                    return piece;
                }
                Duration::from_secs_f64((piece as f64 - b.ready) / rate as f64)
            };
            std::thread::sleep(wait.min(NAP));
        }
    }

    /// Give back what was taken and not moved.
    fn give(&self, unused: usize) {
        let mut b = self.budget();
        if b.rate.is_some() {
            b.ready += unused as f64;
        }
    }
}

/// The proxy the computer itself uses, which the relay passes through.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Upstream {
    /// `host:port`.
    pub address: String,
    /// The `Proxy-Authorization` value, when the proxy wants a name and a password.
    pub auth: Option<String>,
    /// Hosts reached without it.
    pub skip: Vec<String>,
}

impl Upstream {
    /// Is this host reached directly? The computer itself always is.
    fn skips(&self, host: &str) -> bool {
        let host = host.trim_matches(['[', ']']).to_ascii_lowercase();
        if host == "localhost" || host == "::1" || host.starts_with("127.") {
            return true;
        }
        self.skip.iter().any(|s| {
            let s = s.trim().to_ascii_lowercase();
            if s == "<local>" {
                return !host.contains('.');
            }
            if s == "*" {
                return true;
            }
            let end = s.trim_start_matches('*').trim_start_matches('.');
            !end.is_empty() && (host == end || host.ends_with(&format!(".{end}")))
        })
    }

    /// Read a proxy written as `[http://][name:password@]host[:port][/]`. `None` = a kind the relay cannot speak to.
    pub fn parse(text: &str, skip: Vec<String>) -> Option<Upstream> {
        let text = text.trim();
        let rest = match text.split_once("://") {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("http") => rest,
            Some(_) => return None,
            None => text,
        };
        let rest = rest.split('/').next().unwrap_or_default();
        let (auth, host) = match rest.rsplit_once('@') {
            Some((who, host)) => (Some(format!("Basic {}", base64(&unescape(who)))), host),
            None => (None, rest),
        };
        if host.is_empty() {
            return None;
        }
        let has_port = host.rsplit_once(':').is_some_and(|(_, p)| p.parse::<u16>().is_ok());
        let address = if has_port { host.to_owned() } else { format!("{host}:80") };
        Some(Upstream { address, auth, skip })
    }
}

/// What the computer says about a proxy.
#[derive(Debug, PartialEq)]
pub enum Proxy {
    None,
    Through(Upstream),
    /// One the relay cannot speak to.
    Other,
}

impl Proxy {
    fn of(text: &str, skip: Vec<String>) -> Proxy {
        Upstream::parse(text, skip).map_or(Proxy::Other, Proxy::Through)
    }
}

/// The computer's proxy: the variables first (`https`, `http`, `all`), then the Windows settings.
pub fn system_proxy() -> Proxy {
    let var = |name: &str| {
        std::env::var(name.to_ascii_lowercase()).or_else(|_| std::env::var(name)).ok().filter(|v| !v.trim().is_empty())
    };
    if let Some(p) = var("HTTPS_PROXY").or_else(|| var("HTTP_PROXY")).or_else(|| var("ALL_PROXY")) {
        let skip = var("NO_PROXY").map(|s| s.split(',').map(str::to_owned).collect()).unwrap_or_default();
        return Proxy::of(&p, skip);
    }
    windows_proxy()
}

/// The `ProxyServer` of the Windows settings is one address, or a list `http=a:1;https=b:2`.
fn server_of(list: &str) -> Option<&str> {
    if !list.contains('=') {
        return Some(list);
    }
    let named = |want: &str| list.split(';').find_map(|p| p.split_once('=').filter(|(k, _)| k.trim() == want).map(|(_, v)| v));
    named("https").or_else(|| named("http"))
}

#[cfg(windows)]
fn windows_proxy() -> Proxy {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegGetValueW};
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }
    let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
    let read = |name: &str, kind: u32, into: *mut core::ffi::c_void, size: &mut u32| unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), wide(name).as_ptr(), kind, std::ptr::null_mut(), into, size) == 0
    };
    let mut on = 0u32;
    let mut size = 4u32;
    if !read("ProxyEnable", RRF_RT_REG_DWORD, (&raw mut on).cast(), &mut size) || on == 0 {
        return Proxy::None;
    }
    let text = |name: &str| {
        let mut buf = [0u16; 2048];
        let mut size = (buf.len() * 2) as u32;
        read(name, RRF_RT_REG_SZ, buf.as_mut_ptr().cast(), &mut size).then(|| String::from_utf16_lossy(&buf[..(size as usize / 2).saturating_sub(1)]))
    };
    let Some(list) = text("ProxyServer").filter(|s| !s.trim().is_empty()) else { return Proxy::None };
    let skip = text("ProxyOverride").map(|s| s.split(';').map(str::to_owned).collect()).unwrap_or_default();
    match server_of(&list) {
        Some(server) => Proxy::of(server, skip),
        None => Proxy::Other,
    }
}

#[cfg(not(windows))]
fn windows_proxy() -> Proxy {
    Proxy::None
}

/// Start the relay on a free port of this computer and give the address yt-dlp's `--proxy` takes. It runs as long as the app does.
pub fn start(pacer: Arc<Pacer>, upstream: Option<Upstream>) -> io::Result<String> {
    let listener = TcpListener::bind(("127.0.0.1", 0))?;
    let address = format!("http://{}", listener.local_addr()?);
    let upstream = Arc::new(upstream);
    std::thread::Builder::new().name("relay".to_owned()).spawn(move || {
        for client in listener.incoming().flatten() {
            let (pacer, upstream) = (Arc::clone(&pacer), Arc::clone(&upstream));
            std::thread::spawn(move || {
                // A connection that breaks is yt-dlp's to report: it sees it close.
                let _ = serve(client, &pacer, upstream.as_ref().as_ref());
            });
        }
    })?;
    Ok(address)
}

/// The head of a request or an answer, up to and with its empty line, read byte by byte so nothing after it is taken.
fn read_head(from: &mut TcpStream) -> io::Result<String> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 64 * 1024 || from.read(&mut byte)? == 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        head.push(byte[0]);
    }
    Ok(String::from_utf8_lossy(&head).into_owned())
}

fn connect(address: &str) -> io::Result<TcpStream> {
    let mut last: io::Error = io::ErrorKind::NotFound.into();
    for a in address.to_socket_addrs()?.collect::<Vec<SocketAddr>>() {
        match TcpStream::connect_timeout(&a, Duration::from_secs(15)) {
            Ok(s) => return Ok(s),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Tell the program why the site was not reached: it shows the status line in its error.
fn refuse(client: &mut TcpStream, why: &str) -> io::Result<()> {
    let why: String = why.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    write!(client, "HTTP/1.1 502 {why}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
}

fn host_of(authority: &str) -> &str {
    authority.rsplit_once(':').filter(|(_, p)| p.parse::<u16>().is_ok()).map_or(authority, |(h, _)| h)
}

/// One connection from a program: open the way to the site, then carry the bytes.
fn serve(mut client: TcpStream, pacer: &Pacer, upstream: Option<&Upstream>) -> io::Result<()> {
    let head = read_head(&mut client)?;
    let mut lines = head.trim_end().split("\r\n");
    let first = lines.next().unwrap_or_default();
    let mut words = first.split(' ');
    let (Some(method), Some(target), Some(version)) = (words.next(), words.next(), words.next()) else { return Err(io::ErrorKind::InvalidData.into()) };
    let tunnel = method == "CONNECT";
    // A plain `http` address comes whole; anything else is not a request made to a proxy.
    let (authority, path) = if tunnel {
        (target.to_owned(), String::new())
    } else {
        let Some(rest) = target.strip_prefix("http://") else { return refuse(&mut client, "Not a proxy request") };
        let (a, p) = rest.find('/').map_or((rest, "/"), |i| rest.split_at(i));
        let a = a.rsplit_once('@').map_or(a, |(_, h)| h);
        (if host_of(a) == a { format!("{a}:80") } else { a.to_owned() }, p.to_owned())
    };
    let through = upstream.filter(|u| !u.skips(host_of(&authority)));
    let mut server = match connect(through.map_or(authority.as_str(), |u| u.address.as_str())) {
        Ok(s) => s,
        Err(e) => return refuse(&mut client, &format!("{authority}: {e}")),
    };
    let auth = through.and_then(|u| u.auth.as_deref()).map(|a| format!("Proxy-Authorization: {a}\r\n")).unwrap_or_default();
    if tunnel {
        if through.is_some() {
            write!(server, "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n{auth}\r\n")?;
            let answer = read_head(&mut server)?;
            let status = answer.split("\r\n").next().unwrap_or_default();
            if status.split(' ').nth(1) != Some("200") {
                return refuse(&mut client, &format!("The proxy answered {status}"));
            }
        }
        client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")?;
    } else {
        // One request per connection: the next one may be for another site.
        let kept: String = lines
            .filter(|l| {
                let name = l.split(':').next().unwrap_or_default().trim().to_ascii_lowercase();
                !matches!(name.as_str(), "connection" | "proxy-connection" | "proxy-authorization" | "keep-alive")
            })
            .map(|l| format!("{l}\r\n"))
            .collect();
        let asked = if through.is_some() { target } else { &path };
        write!(server, "{method} {asked} {version}\r\n{kept}{auth}Connection: close\r\n\r\n")?;
    }
    carry(client, server, pacer)
}

/// Both directions until one side ends: what the program sends goes as it comes, what the site sends is paced.
fn carry(mut client: TcpStream, mut server: TcpStream, pacer: &Pacer) -> io::Result<()> {
    let _ = client.set_nodelay(true);
    let _ = server.set_nodelay(true);
    let (mut up_from, mut up_to) = (client.try_clone()?, server.try_clone()?);
    let up = std::thread::spawn(move || {
        let _ = io::copy(&mut up_from, &mut up_to);
        // The program left: close the site's side too, which ends the reading below.
        let _ = up_to.shutdown(Shutdown::Both);
    });
    let mut buf = vec![0u8; MOST];
    let result = loop {
        let may = pacer.take();
        let got = match server.read(&mut buf[..may]) {
            Ok(0) => break Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => 0,
            Err(e) => break Err(e),
        };
        pacer.give(may - got);
        pacer.count(got);
        if let Err(e) = client.write_all(&buf[..got]) {
            break Err(e);
        }
    };
    let _ = client.shutdown(Shutdown::Both);
    let _ = server.shutdown(Shutdown::Both);
    let _ = up.join();
    result
}

fn unescape(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let hex = (b[i] == b'%').then(|| b.get(i + 1..i + 3)).flatten();
        match hex.and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok()) {
            Some(v) => {
                out.push(v);
                i += 3;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    out
}

fn base64(data: &[u8]) -> String {
    const SET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= chunk.len() { SET[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A site on this computer that sends `len` bytes to whoever asks, and reports the request it got.
    fn site(len: usize) -> (String, std::sync::mpsc::Receiver<String>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for mut c in listener.incoming().flatten() {
                let tx = tx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(read_head(&mut c).unwrap());
                    let _ = c.write_all(&vec![7u8; len]);
                });
            }
        });
        (address, rx)
    }

    /// Ask the relay for a tunnel to `to` and send one request through it.
    fn tunnel(relay: &str, to: &str) -> TcpStream {
        let mut c = TcpStream::connect(relay.trim_start_matches("http://")).unwrap();
        write!(c, "CONNECT {to} HTTP/1.1\r\nHost: {to}\r\n\r\n").unwrap();
        assert!(read_head(&mut c).unwrap().starts_with("HTTP/1.1 200"));
        c.write_all(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        c
    }

    fn drain(mut c: TcpStream) -> usize {
        let mut all = Vec::new();
        c.read_to_end(&mut all).unwrap();
        all.len()
    }

    #[test]
    fn a_tunnel_carries_everything() {
        let (to, _) = site(300_000);
        let pacer: Arc<Pacer> = Arc::default();
        let relay = start(Arc::clone(&pacer), None).unwrap();
        assert_eq!(drain(tunnel(&relay, &to)), 300_000);
        assert_eq!(pacer.moved(), 300_000, "what the speed is worked out from");
    }

    #[test]
    fn all_connections_together_keep_to_the_limit() {
        let (to, _) = site(100_000);
        let pacer: Arc<Pacer> = Arc::default();
        pacer.set_rate(Some(200_000));
        let relay = start(Arc::clone(&pacer), None).unwrap();
        let begin = Instant::now();
        let both: Vec<_> = (0..2)
            .map(|_| {
                let c = tunnel(&relay, &to);
                std::thread::spawn(move || drain(c))
            })
            .collect();
        assert_eq!(both.into_iter().map(|t| t.join().unwrap()).sum::<usize>(), 200_000);
        let took = begin.elapsed().as_secs_f64();
        assert!((0.8..2.5).contains(&took), "200 000 bytes at 200 000 a second took {took} s");
    }

    #[test]
    fn a_new_limit_is_felt_by_a_connection_already_open() {
        let (to, _) = site(400_000);
        let pacer: Arc<Pacer> = Arc::default();
        pacer.set_rate(Some(2_000));
        let relay = start(Arc::clone(&pacer), None).unwrap();
        let mut c = tunnel(&relay, &to);
        let reader = std::thread::spawn(move || {
            let mut all = Vec::new();
            c.read_to_end(&mut all).unwrap();
            all.len()
        });
        std::thread::sleep(Duration::from_millis(600));
        assert!(!reader.is_finished(), "at 2 000 a second it is far from done");
        let begin = Instant::now();
        pacer.set_rate(None);
        assert_eq!(reader.join().unwrap(), 400_000);
        assert!(begin.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn a_plain_address_is_asked_of_the_site_by_its_path() {
        let (to, asked) = site(10);
        let relay = start(Arc::default(), None).unwrap();
        let mut c = TcpStream::connect(relay.trim_start_matches("http://")).unwrap();
        write!(c, "GET http://{to}/a?b=1 HTTP/1.1\r\nHost: {to}\r\nProxy-Connection: keep-alive\r\n\r\n").unwrap();
        assert_eq!(drain(c), 10);
        let head = asked.recv().unwrap();
        assert!(head.starts_with("GET /a?b=1 HTTP/1.1\r\n"), "{head}");
        assert!(head.contains("Connection: close") && !head.contains("Proxy-Connection"), "{head}");
    }

    #[test]
    fn the_computers_proxy_is_passed_through_with_its_password() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let proxy = listener.local_addr().unwrap().to_string();
        let asked = std::thread::spawn(move || {
            let mut c = listener.accept().unwrap().0;
            let head = read_head(&mut c).unwrap();
            c.write_all(b"HTTP/1.1 200 OK\r\n\r\nhello").unwrap();
            head
        });
        let up = Upstream::parse(&format!("http://me:p%40ss@{proxy}"), Vec::new()).unwrap();
        let relay = start(Arc::default(), Some(up)).unwrap();
        let mut c = TcpStream::connect(relay.trim_start_matches("http://")).unwrap();
        write!(c, "CONNECT example.test:443 HTTP/1.1\r\n\r\n").unwrap();
        assert!(read_head(&mut c).unwrap().starts_with("HTTP/1.1 200"));
        assert_eq!(drain(c), 5);
        let head = asked.join().unwrap();
        assert!(head.starts_with("CONNECT example.test:443 HTTP/1.1"), "{head}");
        assert!(head.contains("Proxy-Authorization: Basic bWU6cEBzcw=="), "{head}");
    }

    #[test]
    fn a_proxy_is_read_as_the_computer_writes_it() {
        assert_eq!(Upstream::parse("10.0.0.1:3128", Vec::new()).unwrap().address, "10.0.0.1:3128");
        assert_eq!(Upstream::parse("http://gate/", Vec::new()).unwrap().address, "gate:80");
        assert_eq!(Upstream::parse("socks5://gate:1080", Vec::new()), None);
        assert_eq!(Upstream::parse("https://gate:443", Vec::new()), None);
        assert_eq!(server_of("http=a:1;https=b:2"), Some("b:2"));
        assert_eq!(server_of("socks=c:3"), None);
        let u = Upstream::parse("gate:1", vec!["*.corp.test".into(), "<local>".into()]).unwrap();
        assert!(u.skips("x.corp.test") && u.skips("intranet") && u.skips("127.0.0.1"));
        assert!(!u.skips("youtube.com"));
    }
}
