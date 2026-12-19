//! Built-in `relay` plugin, off unless asked for: everything the game sends to its servers goes
//! through srs. For every server that names lead to (the state `names` of `srs`), it listens at
//! an address of this PC, one of 127.83.82.x, and passes on what arrives there to the server:
//! which server a connection is for shows in the address that it arrives at.
//!
//! amdaemon does not take an address of this PC for a server. So names lead to an address that
//! nobody has instead, one of 192.0.2.x (which is for examples), and connections to that one go
//! to where the relay listens (the state `addresses` of `srs`).
//!
//! It knows no name and no server by itself. What it does know of SEGA is in [`allnet`].

mod allnet;

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use srs_plugin::plugin::register;
use srs_plugin::{config, Ctx, Error, Plugin, Registrar, Result, Srs, Subscription, Update};
use winhook::dns::{parse_line, DnsDecision};

pub const ALL: [fn(&mut Registrar<'_>); 1] = [register::<Relay>];

const NAME: &str = "relay";
/// How long a server may take to accept a connection, and to say anything.
const PATIENCE: Duration = Duration::from_secs(30);
/// How long stopping waits for connections to end.
const STOP: Duration = Duration::from_secs(2);
const HEAD_MAX: usize = 64 * 1024;

config! {
    #[name(en = "Relay", zh = "转发", ja = "中継")]
    #[doc(
        en = "Passes everything the game sends to its servers through srs, which logs it. Takes effect when the game starts again.",
        zh = "让游戏发往服务器的所有流量都经过 srs，并记录下来。重新启动游戏后生效。",
        ja = "ゲームがサーバーへ送るものをすべて srs 経由にして記録します。ゲームの再起動後に反映されます。",
    )]
    pub struct Settings {
        #[name(en = "On", zh = "启用", ja = "有効")]
        #[doc(en = "Start the relay.", zh = "启动转发。", ja = "中継を開始します。")]
        enable: bool = false,
        #[name(en = "Ports", zh = "端口", ja = "ポート")]
        #[doc(
            en = "The ports at which the game reaches the servers of [dns], separated by commas. The port of the server of the game itself is added by itself.",
            zh = "游戏连接 [dns] 里各服务器时使用的端口，以逗号分隔。游戏本体服务器的端口会自动加上。",
            ja = "ゲームが [dns] のサーバーへつなぐポート。カンマで区切ります。ゲーム本体のサーバーのポートは自動で追加されます。",
        )]
        #[advanced]
        ports: String = "80, 8443, 22345",
    }
}

impl Settings {
    fn ports(&self) -> Result<Vec<u16>> {
        let port = |text: &str| {
            text.trim().parse().map_err(|_| Error(format!("'{}' is not a port", text.trim())))
        };
        self.ports.split(',').filter(|p| !p.trim().is_empty()).map(port).collect()
    }
}

/// The servers that the relay stands in for, and where it listens for each.
#[derive(Default)]
struct Table {
    /// Server `n` is at 127.83.82.`n + 1`.
    servers: Vec<String>,
    listeners: Vec<(SocketAddr, TcpListener)>,
}

impl Table {
    fn address(&mut self, server: &str) -> std::io::Result<Ipv4Addr> {
        let at = match self.servers.iter().position(|s| s.eq_ignore_ascii_case(server)) {
            Some(at) => at,
            None if self.servers.len() < 254 => {
                self.servers.push(server.to_string());
                self.servers.len() - 1
            }
            None => return Err(std::io::Error::other("too many servers")),
        };
        Ok(Ipv4Addr::new(127, 83, 82, at as u8 + 1))
    }

    fn server(&self, address: IpAddr) -> Option<&str> {
        let IpAddr::V4(address) = address else { return None };
        let [127, 83, 82, n] = address.octets() else { return None };
        self.servers.get(usize::from(n).checked_sub(1)?).map(String::as_str)
    }
}

/// The connections that are open, so that stopping can end them.
#[derive(Default)]
struct Open {
    streams: HashMap<u64, TcpStream>,
    threads: usize,
}

struct Engine {
    log: Box<dyn Fn(String) + Send + Sync>,
    stopping: AtomicBool,
    table: Mutex<Table>,
    open: Mutex<Open>,
    closed: Condvar,
    next: AtomicU64,
}

impl Engine {
    fn new(log: impl Fn(String) + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            log: Box::new(log),
            stopping: AtomicBool::new(false),
            table: Mutex::default(),
            open: Mutex::default(),
            closed: Condvar::new(),
            next: AtomicU64::new(0),
        })
    }

    fn log(&self, message: String) {
        if !self.stopping.load(Ordering::Acquire) {
            (self.log)(message);
        }
    }

    /// Where the relay listens for `port` of `server`, from now on if it did not yet.
    fn listen(&self, server: &str, port: u16) -> std::io::Result<SocketAddr> {
        let mut table = self.table.lock().unwrap();
        let at = SocketAddr::from((table.address(server)?, port));
        if !table.listeners.iter().any(|(bound, _)| *bound == at) {
            let listener = TcpListener::bind(at)?;
            listener.set_nonblocking(true)?;
            table.listeners.push((at, listener));
        }
        Ok(at)
    }

    /// Takes on connections until `stopped`.
    fn accept(self: &Arc<Self>, stopped: impl Fn() -> bool) {
        while !stopped() && !self.stopping.load(Ordering::Acquire) {
            let mut taken = Vec::new();
            for (at, listener) in &self.table.lock().unwrap().listeners {
                while let Ok((stream, _)) = listener.accept() {
                    taken.push((stream, *at));
                }
            }
            if taken.is_empty() {
                std::thread::sleep(Duration::from_millis(5));
            }
            for (stream, at) in taken {
                let engine = Arc::clone(self);
                engine.open.lock().unwrap().threads += 1;
                std::thread::spawn(move || {
                    engine.serve(stream, at);
                    engine.open.lock().unwrap().threads -= 1;
                    engine.closed.notify_all();
                });
            }
        }
    }

    /// Ends every connection, and waits until none says anything any more.
    fn shutdown(&self) {
        self.stopping.store(true, Ordering::Release);
        let mut open = self.open.lock().unwrap();
        for stream in open.streams.values() {
            let _ = stream.shutdown(Shutdown::Both);
        }
        open = self.closed.wait_timeout_while(open, STOP, |open| open.threads > 0).unwrap().0;
        drop(open);
        self.table.lock().unwrap().listeners.clear();
    }

    /// Keeps `stream` where stopping finds it, until what is returned is dropped.
    fn keep(self: &Arc<Self>, stream: &TcpStream) -> Option<Kept> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut open = self.open.lock().unwrap();
        if self.stopping.load(Ordering::Acquire) {
            return None;
        }
        open.streams.insert(id, stream.try_clone().ok()?);
        Some(Kept(Arc::clone(self), id))
    }

    fn serve(self: &Arc<Self>, mut client: TcpStream, at: SocketAddr) {
        let Some(server) = self.table.lock().unwrap().server(at.ip()).map(String::from) else {
            return;
        };
        let to = format!("{server}:{}", at.port());
        let started = Instant::now();
        let _ = client.set_nonblocking(false);
        let Some(_client) = self.keep(&client) else { return };
        let mut upstream = match connect(&to) {
            Ok(upstream) => upstream,
            Err(why) => return self.log(format!("ERROR: cannot reach {to}: {why}")),
        };
        let Some(_upstream) = self.keep(&upstream) else { return };

        // Who speaks first tells what it is: a game that asks over HTTP does, in plain text.
        let mut first = vec![0; 16 * 1024];
        let _ = client.set_read_timeout(Some(PATIENCE));
        let n = match client.read(&mut first) {
            Ok(n @ 1..) => n,
            said => {
                let took = started.elapsed().as_millis();
                return self.log(format!("{to}: the game said nothing ({said:?}), {took} ms"));
            }
        };
        let _ = client.set_read_timeout(None);
        first.truncate(n);
        let outcome = match is_http(&first) {
            true => self.http(&mut client, &mut upstream, first, &server, at.port()),
            false => upstream.write_all(&first).map(|()| {
                let (up, down) = pump_both(&mut client, &mut upstream);
                format!("{} bytes there, {down} back", up + n as u64)
            }),
        };
        let _ = client.shutdown(Shutdown::Both);
        let _ = upstream.shutdown(Shutdown::Both);
        let took = started.elapsed().as_millis();
        match outcome {
            Ok(what) => self.log(format!("{to}: {what}, {took} ms")),
            Err(why) => self.log(format!("ERROR: {to}: {why}, {took} ms")),
        }
    }

    /// One question over HTTP and its answer, for the log: the connection ends with it.
    fn http(
        self: &Arc<Self>,
        client: &mut TcpStream,
        upstream: &mut TcpStream,
        mut request: Vec<u8>,
        server: &str,
        port: u16,
    ) -> std::io::Result<String> {
        let wrong = |what: &str| std::io::Error::new(ErrorKind::InvalidData, what.to_string());
        while allnet::split(&request).is_none() {
            let mut more = [0; 4096];
            let n = client.read(&mut more)?;
            if n == 0 || request.len() > HEAD_MAX {
                return Err(wrong("not a whole HTTP request"));
            }
            request.extend_from_slice(&more[..n]);
        }
        let (head, body) = allnet::split(&request).ok_or_else(|| wrong("not HTTP"))?;
        let line = head.lines().next().unwrap_or_default().to_string();
        let path = line.split(' ').nth(1).unwrap_or_default().to_string();
        let mut sent = for_server(head, server, port).into_bytes();
        sent.extend_from_slice(body);
        upstream.write_all(&sent)?;

        // The rest of what the game sends, while the server answers.
        let (mut from, mut to) = (client.try_clone()?, upstream.try_clone()?);
        let rest = std::thread::spawn(move || pump(&mut from, &mut to));
        upstream.set_read_timeout(Some(PATIENCE))?;
        let (status, back) = if path.starts_with("/sys/servlet/PowerOn") {
            let mut answer = Vec::new();
            upstream.read_to_end(&mut answer)?;
            let mut relay = |host: &str, port: u16| match self.listen(host, port) {
                Ok(at) => Some(at),
                Err(why) => {
                    self.log(format!("ERROR: cannot listen for {host}:{port}: {why}"));
                    None
                }
            };
            if let Some((new, had)) = allnet::rewrite(&answer, &mut relay) {
                self.log(format!("the server of the game is {had}"));
                answer = new;
            }
            client.write_all(&answer)?;
            (status_of(&answer), answer.len() as u64)
        } else {
            let mut start = [0; 4096];
            let n = upstream.read(&mut start)?;
            client.write_all(&start[..n])?;
            (status_of(&start[..n]), n as u64 + pump(upstream, client))
        };
        let _ = client.shutdown(Shutdown::Both);
        let _ = upstream.shutdown(Shutdown::Both);
        let there = sent.len() as u64 + rest.join().unwrap_or(0);
        Ok(format!("{line}: {status}, {there} bytes there, {back} back"))
    }
}

struct Kept(Arc<Engine>, u64);

impl Drop for Kept {
    fn drop(&mut self) {
        self.0.open.lock().unwrap().streams.remove(&self.1);
    }
}

fn connect(to: &str) -> std::io::Result<TcpStream> {
    let mut last = std::io::Error::new(ErrorKind::NotFound, "no address");
    for address in to.to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, PATIENCE) {
            Ok(stream) => return Ok(stream),
            Err(why) => last = why,
        }
    }
    Err(last)
}

fn is_http(start: &[u8]) -> bool {
    const METHODS: [&[u8]; 7] =
        [b"GET ", b"POST ", b"PUT ", b"HEAD ", b"DELETE ", b"OPTIONS ", b"PATCH "];
    METHODS.iter().any(|method| start.starts_with(method))
}

/// `head` of a request as the server gets it: for the name of the server, since the game asked an
/// address of this PC, and for this one question, so that every question shows.
fn for_server(head: &str, server: &str, port: u16) -> String {
    const OURS: [&str; 4] = ["Host", "Connection", "Proxy-Connection", "Keep-Alive"];
    let mut out = String::new();
    for (n, line) in head.lines().enumerate() {
        let name = line.split(':').next().unwrap_or("").trim();
        if n == 0 || !OURS.iter().any(|ours| name.eq_ignore_ascii_case(ours)) {
            out.push_str(line);
            out.push_str("\r\n");
        }
    }
    let host = if port == 80 { server.to_string() } else { format!("{server}:{port}") };
    out.push_str(&format!("Host: {host}\r\nConnection: close\r\n\r\n"));
    out
}

/// The status of an answer, such as `200`: the one after those that only say to go on.
fn status_of(answer: &[u8]) -> String {
    let text = String::from_utf8_lossy(answer);
    let lines = text.lines().filter(|line| line.starts_with("HTTP/"));
    let mut statuses = lines.filter_map(|line| line.split(' ').nth(1));
    let last = statuses.find(|status| !status.starts_with('1')).or(text.split(' ').nth(1));
    last.unwrap_or("?").to_string()
}

/// Passes on what `from` sends to `to` until it ends, and says how much that was.
fn pump(from: &mut TcpStream, to: &mut TcpStream) -> u64 {
    let mut buf = [0; 16 * 1024];
    let mut total = 0;
    loop {
        match from.read(&mut buf) {
            Ok(n @ 1..) if to.write_all(&buf[..n]).is_ok() => total += n as u64,
            _ => break,
        }
    }
    let _ = to.shutdown(Shutdown::Write);
    total
}

/// Both ways until both end: how much went from `client` to `upstream`, and back.
fn pump_both(client: &mut TcpStream, upstream: &mut TcpStream) -> (u64, u64) {
    let there = match (client.try_clone(), upstream.try_clone()) {
        (Ok(mut from), Ok(mut to)) => std::thread::spawn(move || pump(&mut from, &mut to)),
        _ => return (0, 0),
    };
    let back = pump(upstream, client);
    (there.join().unwrap_or(0), back)
}

/// The address that the game takes for the server that the relay listens for at `at`.
fn stand_in(at: Ipv4Addr) -> Ipv4Addr {
    Ipv4Addr::new(192, 0, 2, at.octets()[3])
}

/// Where each name leads by what other plugins say, the one loaded last first: those that lead to
/// a server.
fn servers(sources: &[(String, String)]) -> Vec<(String, String)> {
    let mut seen = Vec::new();
    let mut out = Vec::new();
    let others = sources.iter().filter(|(plugin, _)| plugin != NAME);
    for line in others.flat_map(|(_, text)| text.lines()) {
        let Ok((name, decision)) = parse_line(line) else { continue };
        if seen.contains(&name) {
            continue;
        }
        seen.push(name.clone());
        if let DnsDecision::Redirect(server) = decision {
            out.push((name, server));
        }
    }
    out
}

#[derive(Clone)]
struct Shared {
    ctx: Ctx,
    srs: Srs,
    engine: Arc<Engine>,
    ports: Arc<Mutex<Vec<u16>>>,
}

impl Shared {
    /// Puts the relay in place of every server that names lead to. A server that it cannot
    /// listen for stays where it is.
    fn stand_in(&self) -> Result<()> {
        let mut sources = Vec::new();
        self.srs.state("names")?.sources(|source| {
            let text = String::from_utf8_lossy(source.data).into_owned();
            sources.push((source.plugin_name.to_string(), text));
        });
        let ports = self.ports.lock().unwrap().clone();
        let mut ours = Vec::new();
        let mut failed = Vec::new();
        for (name, server) in servers(&sources) {
            if failed.contains(&server) {
                continue;
            }
            let listening: std::io::Result<Vec<SocketAddr>> =
                ports.iter().map(|port| self.engine.listen(&server, *port)).collect();
            match listening.as_deref() {
                Ok([SocketAddr::V4(at), ..]) => ours.push((name, *at.ip())),
                Ok([_, ..]) => {}
                Ok([]) => {}
                Err(why) => {
                    self.ctx.log(format!("ERROR: cannot listen for {server}: {why}"));
                    failed.push(server);
                }
            }
        }
        // What the game takes for each server, and where connections to that go. A game that
        // asks for it as a name, as it does through WinHTTP, is told the same.
        let mut places: Vec<(Ipv4Addr, Ipv4Addr)> =
            ours.iter().map(|(_, at)| (stand_in(*at), *at)).collect();
        places.sort();
        places.dedup();
        let mut names: Vec<(String, String)> =
            ours.iter().map(|(name, at)| (name.clone(), stand_in(*at).to_string())).collect();
        names.extend(places.iter().map(|(from, to)| (from.to_string(), to.to_string())));
        let told: Vec<(&str, &str)> =
            names.iter().map(|(n, at)| (n.as_str(), at.as_str())).collect();
        self.srs.set_addresses(&places)?;
        self.srs.set_names(&told)
    }
}

pub struct Relay {
    shared: Shared,
    _names: Subscription,
}

impl Plugin for Relay {
    const NAME: &'static str = NAME;
    type Config = Settings;
    type Uses = Srs;

    fn start(ctx: Ctx, settings: Settings, srs: Srs) -> Result<Self> {
        let engine = Engine::new(move |message| ctx.log(message));
        let ports = Arc::new(Mutex::new(settings.ports()?));
        let shared = Shared { ctx, srs, engine: Arc::clone(&engine), ports };
        shared.stand_in()?;
        // What others say of names later counts as well.
        let again = shared.clone();
        let names = srs.state("names")?.subscribe(false, move |update| {
            if update.plugin_name != NAME {
                if let Err(Error(why)) = again.stand_in() {
                    again.ctx.log(format!("ERROR: {why}"));
                }
            }
        })?;
        let accepting = Arc::clone(&engine);
        ctx.spawn("relay-accept", move |stop| accepting.accept(|| stop.is_set()))?;
        ctx.on_stop(move || engine.shutdown());
        Ok(Self { shared, _names: names })
    }

    /// The game has learned where the relay is as it started; the next one learns of new ports.
    fn update(&mut self, _ctx: Ctx, settings: Settings) -> Result<Update> {
        *self.shared.ports.lock().unwrap() = settings.ports()?;
        self.shared.stand_in()?;
        Ok(Update::Applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A server that answers one connection with what `answer` makes of what it got.
    fn server(
        answer: impl Fn(&[u8]) -> Vec<u8> + Send + 'static,
    ) -> (u16, std::thread::JoinHandle<Vec<u8>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let served = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut got = vec![0; 4096];
            let n = stream.read(&mut got).unwrap();
            got.truncate(n);
            stream.write_all(&answer(&got)).unwrap();
            got
        });
        (port, served)
    }

    /// What comes back for `sent` at `at`.
    fn ask(at: SocketAddr, sent: &[u8]) -> Vec<u8> {
        let mut stream = TcpStream::connect(at).unwrap();
        stream.write_all(sent).unwrap();
        let mut back = Vec::new();
        stream.read_to_end(&mut back).unwrap();
        back
    }

    #[test]
    fn what_the_game_sends_reaches_the_server_and_the_answer_comes_back() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let logged = Arc::clone(&log);
        let engine = Engine::new(move |message| logged.lock().unwrap().push(message));
        let accepting = Arc::clone(&engine);
        let accept = std::thread::spawn(move || accepting.accept(|| false));

        // Anything that is not HTTP, as it is.
        let (port, served) = server(|got| got.iter().rev().copied().collect());
        let at = engine.listen("localhost", port).unwrap();
        assert_eq!(at, SocketAddr::from(([127, 83, 82, 1], port)));
        assert_eq!(ask(at, b"\x01\x02\x03"), b"\x03\x02\x01");
        assert_eq!(served.join().unwrap(), b"\x01\x02\x03");

        // HTTP, for the name of the server.
        let answer = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 404 Not Found\r\n\r\nno";
        let (port, served) = server(|_| answer.to_vec());
        let at = engine.listen("localhost", port).unwrap();
        let back = ask(at, b"POST /a HTTP/1.1\r\nhost: 127.83.82.1\r\nX: y\r\n\r\nbody");
        assert_eq!(back, answer);
        let got = String::from_utf8(served.join().unwrap()).unwrap();
        let host = format!("Host: localhost:{port}\r\n");
        assert_eq!(got, format!("POST /a HTTP/1.1\r\nX: y\r\n{host}Connection: close\r\n\r\nbody"));

        // The server of the game, which the startup server names, is at the relay as well.
        let (title, title_served) = server(|_| b"HTTP/1.1 200 OK\r\n\r\ntitle".to_vec());
        let fields = format!("stat=1&uri=http://127.0.0.1:{title}/g/&host=x\n");
        let (port, _served) = server(move |_| allnet::tests::packed(&fields));
        let at = engine.listen("localhost", port).unwrap();
        let back = ask(at, b"POST /sys/servlet/PowerOn HTTP/1.1\r\nPragma: DFI\r\n\r\nx");
        let uri = format!("uri=http://127.83.82.2:{title}/g/");
        assert_eq!(allnet::tests::unpacked(&back), format!("stat=1&{uri}&host=x\n"));
        let back = ask(SocketAddr::from(([127, 83, 82, 2], title)), b"GET /g/x HTTP/1.1\r\n\r\n");
        assert!(back.ends_with(b"title"));
        let got = String::from_utf8(title_served.join().unwrap()).unwrap();
        assert!(got.contains(&format!("Host: 127.0.0.1:{title}\r\n")), "{got}");

        engine.shutdown();
        accept.join().unwrap();
        let log = log.lock().unwrap().join("\n");
        assert!(log.contains("3 bytes there, 3 back"), "{log}");
        assert!(log.contains("POST /a HTTP/1.1: 404"), "{log}");
        assert!(
            log.contains(&format!("the server of the game is http://127.0.0.1:{title}/g/")),
            "{log}"
        );
    }

    #[test]
    fn the_relay_stands_in_for_what_others_say_and_the_last_one_counts() {
        let source = |plugin: &str, text: &str| (plugin.to_string(), text.to_string());
        let sources = [
            source("more", "a.example other.server\nnowhere.example\nleft.example *"),
            source(NAME, "a.example 127.83.82.1"),
            source("dns", "a.example my.server\nb.example my.server\n*.c.example my.server"),
        ];
        let name = |name: &str, server: &str| (name.to_string(), server.to_string());
        assert_eq!(
            servers(&sources),
            [
                name("a.example", "other.server"),
                name("b.example", "my.server"),
                name("*.c.example", "my.server"),
            ]
        );
    }
}
