//! Built-in `relay` plugin, off unless asked for: everything the game sends to its servers goes
//! through srs. For every name that leads to a server, whichever plugin says so (the state `names`
//! of `srs`; it changes what comes of it, see `Srs::on_tables`), it listens at
//! an address of this PC, one of 127.83.82.x, and passes on what arrives there to the server:
//! which name a connection is for shows in the address that it arrives at. The game learns the
//! address as it starts, and keeps it. Where the name leads may change while the game runs: what
//! arrives from then on goes to the new server.
//!
//! amdaemon does not take an address of this PC for a server. So names lead to an address that
//! nobody has instead, one of 192.0.2.x (which is for examples), and connections to that one go
//! to where the relay listens (`addresses` of `srs`).
//!
//! It knows no name and no server by itself. What it does know of SEGA is in [`allnet`].

mod allnet;

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::os::windows::io::AsRawSocket;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use srs_plugin::plugin::register;
use srs_plugin::srs::Tables;
use srs_plugin::{config, Ctx, Error, Plugin, Registrar, Result, Srs, Subscription, Update};
use windows_sys::Win32::Networking::WinSock::{WSAPoll, POLLRDNORM, WSAPOLLFD};
use winhook::dns::{parse_line, DnsDecision};

pub const ALL: [fn(&mut Registrar<'_>); 1] = [register::<Relay>];

const NAME: &str = "relay";
/// How long a server may take to accept a connection, and to say anything.
const PATIENCE: Duration = Duration::from_secs(30);
/// How long stopping waits for connections to end.
const STOP: Duration = Duration::from_secs(2);
const HEAD_MAX: usize = 64 * 1024;
/// What a game asks the startup server as it starts.
const POWER_ON: &str = "/sys/servlet/PowerOn";

config! {
    #[name(en = "Relay", zh = "转发", ja = "中継")]
    #[doc(
        en = "Passes everything the game sends to its servers through srs, which logs it. With it, another server in [dns] counts at once, while the game runs: change it between two plays, not during one. What the game got from the server as it started, such as events, stays until it starts again.
              Turning it on or off takes effect when the game starts again.",
        zh = "让游戏发往服务器的所有流量都经过 srs，并记录下来。开启后，在 [dns] 里换服务器会在游戏运行中立即生效：请在两局之间换，不要在一局当中换。游戏启动时从服务器拿到的内容（例如活动）要到重新启动游戏才会更新。
              开启或关闭它本身要重新启动游戏后生效。",
        ja = "ゲームがサーバーへ送るものをすべて srs 経由にして記録します。有効にすると、[dns] のサーバーを変えたときにゲームの実行中でもすぐ反映されます。プレイの途中ではなく、プレイとプレイの間に変えてください。イベントなど、起動時にサーバーから受け取った内容はゲームを再起動するまでそのままです。
              これ自体のオン・オフはゲームの再起動後に反映されます。",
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

/// Where what arrives at a place goes.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Server {
    host: String,
    /// The port that it arrived at, if `None`.
    port: Option<u16>,
    /// What the paths of the server start with, in place of the `/` that the game asks with.
    path: String,
}

impl Server {
    fn named(host: &str) -> Self {
        Self { host: host.to_string(), port: None, path: "/".into() }
    }
}

/// A place where the relay listens: place `n` is the address 127.83.82.`n + 1`. It is for what
/// the game reaches at one server, and stays that, whatever server it is at later.
struct Place {
    /// For the server of the game that the startup server at this place names, if any is.
    game_of: Option<usize>,
    server: Server,
    /// The port that the relay chose here, if it did.
    own: Option<u16>,
}

/// What a game asked a startup server as it started, to ask the next one the same.
struct Asked {
    /// The place that it asked at, and the port.
    at: usize,
    port: u16,
    request: Vec<u8>,
}

#[derive(Default)]
struct Table {
    places: Vec<Place>,
    /// The place of each name that leads to a server. Names that led to one server as they were
    /// first seen share a place: amdaemon takes some of them for one thing, such as the routers.
    names: HashMap<String, usize>,
    listeners: Vec<(SocketAddr, TcpListener)>,
    asked: Vec<Asked>,
}

fn address(place: usize) -> Ipv4Addr {
    Ipv4Addr::new(127, 83, 82, place as u8 + 1)
}

impl Table {
    fn add(&mut self, server: Server, game_of: Option<usize>) -> std::io::Result<usize> {
        if self.places.len() >= 254 {
            return Err(std::io::Error::other("too many servers"));
        }
        self.places.push(Place { game_of, server, own: None });
        Ok(self.places.len() - 1)
    }

    /// The place of `name`, which leads to `host`.
    fn of_name(&mut self, name: &str, host: &str) -> std::io::Result<usize> {
        if let Some(place) = self.names.get(name) {
            return Ok(*place);
        }
        let shared =
            |place: &Place| place.game_of.is_none() && place.server.host.eq_ignore_ascii_case(host);
        let place = match self.places.iter().position(shared) {
            Some(place) => place,
            None => self.add(Server::named(host), None)?,
        };
        self.names.insert(name.to_string(), place);
        Ok(place)
    }

    fn at(&self, address: IpAddr) -> Option<usize> {
        let IpAddr::V4(address) = address else { return None };
        let [127, 83, 82, n] = address.octets() else { return None };
        usize::from(n).checked_sub(1).filter(|at| *at < self.places.len())
    }

    fn listen(&mut self, place: usize, port: u16) -> std::io::Result<SocketAddr> {
        let at = SocketAddr::from((address(place), port));
        if port != 0 && self.listeners.iter().any(|(bound, _)| *bound == at) {
            return Ok(at);
        }
        let listener = TcpListener::bind(at)?;
        listener.set_nonblocking(true)?;
        let at = listener.local_addr()?;
        self.listeners.push((at, listener));
        Ok(at)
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

    /// Whether a game has been told of the relay.
    fn in_use(&self) -> bool {
        !self.table.lock().unwrap().names.is_empty()
    }

    /// Where the relay listens for each of `names`, which lead to a server each, at `ports`.
    /// A name that leads to another server than before takes its place there, with the names
    /// that share it; what was asked there as the game started is asked again.
    fn lead(
        self: &Arc<Self>,
        names: &[(String, String)],
        ports: &[u16],
    ) -> Vec<(String, Ipv4Addr)> {
        let mut out = Vec::new();
        let mut decided: HashMap<usize, &str> = HashMap::new();
        let mut again = Vec::new();
        let mut table = self.table.lock().unwrap();
        for (name, host) in names {
            let listening = table.of_name(name, host).and_then(|place| {
                ports.iter().try_for_each(|port| table.listen(place, *port).map(drop))?;
                Ok(place)
            });
            let place = match listening {
                Ok(place) => place,
                Err(why) => {
                    self.log(format!("ERROR: cannot listen for {name} ({host}): {why}"));
                    continue;
                }
            };
            out.push((name.clone(), address(place)));
            match decided.get(&place) {
                Some(first) if !first.eq_ignore_ascii_case(host) => self.log(format!(
                    "ERROR: {name} leads to {host} now, but goes to {first} with the names that \
                     it shared a server with, until the game starts again"
                )),
                Some(_) => {}
                None => {
                    decided.insert(place, host);
                    if !table.places[place].server.host.eq_ignore_ascii_case(host) {
                        let was =
                            std::mem::replace(&mut table.places[place].server, Server::named(host));
                        self.log(format!("what went to {} goes to {host} from now on", was.host));
                        if table.asked.iter().any(|asked| asked.at == place) {
                            again.push(place);
                        }
                    }
                }
            }
        }
        drop(table);
        for place in again {
            let engine = Arc::clone(self);
            self.thread(move || engine.ask_again(place));
        }
        out
    }

    /// Runs `f` on a thread that stopping waits for.
    fn thread(self: &Arc<Self>, f: impl FnOnce() + Send + 'static) {
        let engine = Arc::clone(self);
        self.open.lock().unwrap().threads += 1;
        std::thread::spawn(move || {
            f();
            engine.open.lock().unwrap().threads -= 1;
            engine.closed.notify_all();
        });
    }

    /// Takes on connections until `stopped`.
    fn accept(self: &Arc<Self>, stopped: impl Fn() -> bool) {
        while !stopped() && !self.stopping.load(Ordering::Acquire) {
            let mut waited: Vec<WSAPOLLFD> = {
                let table = self.table.lock().unwrap();
                let fd = |(_, listener): &(SocketAddr, TcpListener)| WSAPOLLFD {
                    fd: listener.as_raw_socket() as usize,
                    events: POLLRDNORM,
                    revents: 0,
                };
                table.listeners.iter().map(fd).collect()
            };
            // Not for long: there may be more to listen at by then.
            let ready = match waited.is_empty() {
                true => 0,
                false => unsafe { WSAPoll(waited.as_mut_ptr(), waited.len() as u32, 20) },
            };
            if ready <= 0 {
                if ready < 0 || waited.is_empty() {
                    std::thread::sleep(Duration::from_millis(20));
                }
                continue;
            }
            let mut taken = Vec::new();
            for (at, listener) in &self.table.lock().unwrap().listeners {
                while let Ok((stream, _)) = listener.accept() {
                    taken.push((stream, *at));
                }
            }
            for (stream, at) in taken {
                let engine = Arc::clone(self);
                self.thread(move || engine.serve(stream, at));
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
        let (place, server) = {
            let table = self.table.lock().unwrap();
            let Some(place) = table.at(at.ip()) else { return };
            (place, table.places[place].server.clone())
        };
        let port = server.port.unwrap_or(at.port());
        let to = format!("{}:{port}", server.host);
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
            true => self.http(&mut client, &mut upstream, first, place, &server, port),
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
        place: usize,
        server: &Server,
        port: u16,
    ) -> std::io::Result<String> {
        let wrong = |what: &str| std::io::Error::new(ErrorKind::InvalidData, what.to_string());
        let mut more = |request: &mut Vec<u8>| {
            let mut buf = [0; 4096];
            let n = client.read(&mut buf)?;
            if n == 0 || request.len() > HEAD_MAX {
                return Err(wrong("not a whole HTTP request"));
            }
            request.extend_from_slice(&buf[..n]);
            Ok(())
        };
        while allnet::split(&request).is_none() {
            more(&mut request)?;
        }
        let (head, _) = allnet::split(&request).ok_or_else(|| wrong("not HTTP"))?;
        let starts = head.len() + 4;
        let path = head.split(' ').nth(1).unwrap_or_default().to_string();
        // Only at a server that a name leads to: the server of the game is not asked this.
        let power_on = path.starts_with(POWER_ON) && server.port.is_none();
        if power_on {
            // All of it, to ask another server the same later.
            let length = allnet::header(head, "Content-Length").and_then(|l| l.parse().ok());
            let length: usize = length.ok_or_else(|| wrong("PowerOn without a length"))?;
            while request.len() < starts + length.min(HEAD_MAX) {
                more(&mut request)?;
            }
        }
        let head = String::from_utf8_lossy(&request[..starts - 4]);
        let mut sent = for_server(&head, server, port).into_bytes();
        let line = String::from_utf8_lossy(&sent).lines().next().unwrap_or_default().to_string();
        sent.extend_from_slice(&request[starts..]);
        upstream.write_all(&sent)?;

        // The rest of what the game sends, while the server answers.
        let (mut from, mut to) = (client.try_clone()?, upstream.try_clone()?);
        let rest = std::thread::spawn(move || pump(&mut from, &mut to));
        upstream.set_read_timeout(Some(PATIENCE))?;
        let (status, back) = if power_on {
            let mut answer = Vec::new();
            upstream.read_to_end(&mut answer)?;
            if let Some(new) = allnet::rewrite(&answer, &mut |uri| self.game_server(place, uri)) {
                let mut table = self.table.lock().unwrap();
                table.asked.retain(|asked| asked.at != place);
                table.asked.push(Asked { at: place, port, request: request.clone() });
                answer = new;
            }
            client.write_all(&answer)?;
            (status_of(&answer), answer.len() as u64)
        } else {
            // Up to the status that counts: a server may say to go on first.
            let mut start = Vec::new();
            let mut buf = [0; 4096];
            while status_of(&start).starts_with(['1', '?']) && start.len() < HEAD_MAX {
                let n = upstream.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                client.write_all(&buf[..n])?;
                start.extend_from_slice(&buf[..n]);
            }
            (status_of(&start), start.len() as u64 + pump(upstream, client))
        };
        let _ = client.shutdown(Shutdown::Both);
        let _ = upstream.shutdown(Shutdown::Both);
        let there = sent.len() as u64 + rest.join().unwrap_or(0);
        Ok(format!("{line}: {status}, {there} bytes there, {back} back"))
    }

    /// Makes `uri`, which the startup server at `place` names, the server of the game, and says
    /// where the game finds it: at a place of the relay that stays, whatever server it is.
    fn game_server(&self, place: usize, uri: &str) -> Option<String> {
        let Some((host, port, path)) = allnet::server(uri) else {
            self.log(format!(
                "the server of the game is {uri}, which the relay cannot stand in for"
            ));
            return None;
        };
        let server = Server { host, port: Some(port), path };
        let mut table = self.table.lock().unwrap();
        let had = table.places.iter().position(|game| game.game_of == Some(place));
        let game = match had {
            Some(game) => Ok(game),
            None => table.add(server.clone(), Some(place)),
        };
        let listening = game.and_then(|game| {
            table.places[game].server = server;
            match table.places[game].own {
                Some(port) => Ok(SocketAddr::from((address(game), port))),
                None => {
                    table.listen(game, 0).inspect(|at| table.places[game].own = Some(at.port()))
                }
            }
        });
        drop(table);
        match listening {
            Ok(at) => {
                self.log(format!("the server of the game is {uri}, for the game at {at}"));
                Some(format!("http://{at}/"))
            }
            Err(why) => {
                self.log(format!("ERROR: cannot listen for {uri}: {why}"));
                None
            }
        }
    }

    /// Asks the server that `place` is at now what the game asked there as it started, since the
    /// game does not ask again: the server of the game is the one that this server names.
    fn ask_again(self: &Arc<Self>, place: usize) {
        let (server, port, request) = {
            let table = self.table.lock().unwrap();
            let Some(asked) = table.asked.iter().find(|asked| asked.at == place) else { return };
            (table.places[place].server.clone(), asked.port, asked.request.clone())
        };
        let to = format!("{}:{port}", server.host);
        let answer = || -> std::io::Result<Vec<u8>> {
            let (head, body) = allnet::split(&request).unwrap_or_default();
            let mut upstream = connect(&to)?;
            let _kept = self.keep(&upstream);
            upstream.set_read_timeout(Some(PATIENCE))?;
            let mut sent = for_server(head, &server, port).into_bytes();
            sent.extend_from_slice(body);
            upstream.write_all(&sent)?;
            let mut answer = Vec::new();
            upstream.read_to_end(&mut answer)?;
            Ok(answer)
        };
        match answer().map(|answer| allnet::uri(&answer)) {
            Ok(Some(uri)) if self.game_server(place, &uri).is_some() => {}
            Ok(Some(_)) => {}
            Ok(None) => self.log(format!(
                "ERROR: {to} does not take this game, which stays at the server that it had"
            )),
            Err(why) => self.log(format!(
                "ERROR: cannot ask {to}: {why}. The game stays at the server that it had"
            )),
        }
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

/// `head` of a request as `server` gets it at `port`: for its name, since the game asked an
/// address of this PC, at its path, and for this one question, so that every question shows.
fn for_server(head: &str, server: &Server, port: u16) -> String {
    const OURS: [&str; 4] = ["Host", "Connection", "Proxy-Connection", "Keep-Alive"];
    let mut out = String::new();
    for (n, line) in head.lines().enumerate() {
        let name = line.split(':').next().unwrap_or("").trim();
        if n == 0 {
            let mut parts = line.splitn(3, ' ');
            let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            let path = match path.strip_prefix('/') {
                Some(rest) => format!("{}{rest}", server.path),
                None => path.to_string(),
            };
            out.push_str(&format!("{method} {path} {}\r\n", parts.next().unwrap_or("")));
        } else if !OURS.iter().any(|ours| name.eq_ignore_ascii_case(ours)) {
            out.push_str(line);
            out.push_str("\r\n");
        }
    }
    let host = match port {
        80 => server.host.clone(),
        port => format!("{}:{port}", server.host),
    };
    out.push_str(&format!("Host: {host}\r\nConnection: close\r\n\r\n"));
    out
}

/// The status of an answer, such as `200`: the one after those that only say to go on, `?`
/// if there is none yet.
fn status_of(answer: &[u8]) -> String {
    let text = String::from_utf8_lossy(answer);
    let lines = text.split("\r\n").filter(|line| line.starts_with("HTTP/"));
    let statuses = lines.filter_map(|line| line.split(' ').nth(1));
    statuses.last().unwrap_or("?").to_string()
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

/// The names in `lines`, which are those of `names` of `srs`, that lead to a server.
fn servers<'a>(lines: impl IntoIterator<Item = &'a str>) -> Vec<(String, String)> {
    let server = |line| match parse_line(line) {
        Ok((name, DnsDecision::Redirect(server))) => Some((name, server)),
        _ => None,
    };
    lines.into_iter().filter_map(server).collect()
}

/// Puts the relay in place of the servers that names lead to: `ours` is where it listens for each
/// name. The rest stays as it is.
fn stand_in_all(tables: &mut Tables, ours: &[(String, Ipv4Addr)]) {
    let place = |line: &str| {
        let (name, _) = parse_line(line).ok()?;
        ours.iter().find(|(ours, _)| *ours == name)
    };
    let mut names: Vec<String> = tables.lines("names").to_vec();
    for line in &mut names {
        if let Some((name, at)) = place(line) {
            *line = format!("{name} {}", stand_in(*at));
        }
    }
    // What the game takes for each server, and where connections to that go. A game that asks
    // for it as a name, as it does through WinHTTP, is told the same.
    let mut places: Vec<Ipv4Addr> = ours.iter().map(|(_, at)| *at).collect();
    places.sort();
    places.dedup();
    for at in places {
        names.push(format!("{} {at}", stand_in(at)));
        tables.push("addresses", format!("{} {at}", stand_in(at)));
    }
    tables.set("names", names);
}

pub struct Relay {
    ports: Arc<Mutex<Vec<u16>>>,
    _names: Subscription,
}

impl Plugin for Relay {
    const NAME: &'static str = NAME;
    type Config = Settings;
    type Uses = Srs;

    fn start(ctx: Ctx, settings: Settings, srs: Srs) -> Result<Self> {
        let engine = Engine::new(move |message| ctx.log(message));
        let ports = Arc::new(Mutex::new(settings.ports()?));
        let (telling, at) = (Arc::clone(&engine), Arc::clone(&ports));
        srs.on_tables(move |tables| {
            let servers = servers(tables.lines("names").iter().map(String::as_str));
            let ours = telling.lead(&servers, &at.lock().unwrap().clone());
            stand_in_all(tables, &ours);
        })?;
        // A game that has been told goes to the new servers from then on. Before that there is
        // nothing to lead elsewhere: what shares a place shows only once all plugins have spoken.
        let (leading, at) = (Arc::clone(&engine), Arc::clone(&ports));
        let names = srs.state("names")?.subscribe(false, move |update| {
            if update.changed && leading.in_use() {
                let names = String::from_utf8_lossy(update.value.unwrap_or(&[]));
                leading.lead(&servers(names.lines()), &at.lock().unwrap().clone());
            }
        })?;
        let accepting = Arc::clone(&engine);
        ctx.spawn("relay-accept", move |stop| accepting.accept(|| stop.is_set()))?;
        ctx.on_stop(move || engine.shutdown());
        Ok(Self { ports, _names: names })
    }

    /// The game has learned where the relay is as it started; the next one learns of new ports.
    fn update(&mut self, _ctx: Ctx, settings: Settings) -> Result<Update> {
        *self.ports.lock().unwrap() = settings.ports()?;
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

    /// An engine that takes on connections, and what it logs.
    fn engine() -> (Arc<Engine>, Arc<Mutex<Vec<String>>>, std::thread::JoinHandle<()>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let logged = Arc::clone(&log);
        let engine = Engine::new(move |message| logged.lock().unwrap().push(message));
        let accepting = Arc::clone(&engine);
        let accept = std::thread::spawn(move || accepting.accept(|| false));
        (engine, log, accept)
    }

    /// Where the relay listens for `name`, which leads to `host`, at `port`.
    fn lead(engine: &Arc<Engine>, name: &str, host: &str, port: u16) -> Ipv4Addr {
        let names = [(name.to_string(), host.to_string())];
        match engine.lead(&names, &[port])[..] {
            [(_, at)] => at,
            _ => panic!("not listening for {name}"),
        }
    }

    fn wait_for(log: &Mutex<Vec<String>>, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !log.lock().unwrap().iter().any(|line| line.contains(what)) {
            assert!(Instant::now() < deadline, "no '{what}' in {:?}", log.lock().unwrap());
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn what_the_game_sends_reaches_the_server_and_the_answer_comes_back() {
        let (engine, log, accept) = engine();

        // Anything that is not HTTP, as it is.
        let (port, served) = server(|got| got.iter().rev().copied().collect());
        let at = SocketAddr::from((lead(&engine, "a.example", "127.0.0.1", port), port));
        assert_eq!(at, SocketAddr::from(([127, 83, 82, 1], port)));
        assert_eq!(ask(at, b"\x01\x02\x03"), b"\x03\x02\x01");
        assert_eq!(served.join().unwrap(), b"\x01\x02\x03");

        // HTTP, for the name of the server.
        let answer = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 404 Not Found\r\n\r\nno";
        let (port, served) = server(|_| answer.to_vec());
        let at = SocketAddr::from((lead(&engine, "a.example", "127.0.0.1", port), port));
        let back = ask(at, b"POST /a HTTP/1.1\r\nhost: 127.83.82.1\r\nX: y\r\n\r\nbody");
        assert_eq!(back, answer);
        let got = String::from_utf8(served.join().unwrap()).unwrap();
        let host = format!("Host: 127.0.0.1:{port}\r\n");
        assert_eq!(got, format!("POST /a HTTP/1.1\r\nX: y\r\n{host}Connection: close\r\n\r\nbody"));

        wait_for(&log, "3 bytes there, 3 back");
        wait_for(&log, "POST /a HTTP/1.1: 404");
        engine.shutdown();
        accept.join().unwrap();
    }

    /// The address in `uri=http://<address>/` of what a startup server answered.
    fn game_server(answer: &[u8]) -> SocketAddr {
        let fields = allnet::tests::unpacked(answer);
        let uri = fields.split('&').find_map(|field| field.strip_prefix("uri=http://")).unwrap();
        uri.trim_end_matches('/').parse().unwrap()
    }

    #[test]
    fn the_server_of_the_game_is_at_the_relay_and_is_another_one_with_another_startup_server() {
        let (engine, log, accept) = engine();
        let power_on =
            b"POST /sys/servlet/PowerOn HTTP/1.0\r\nPragma: DFI\r\nContent-Length: 3\r\n\r\nabc";
        // A startup server that names the server of the game, and that server.
        let world = |name: &'static str| {
            let (game, game_served) =
                server(move |_| format!("HTTP/1.1 200 OK\r\n\r\n{name}").into_bytes());
            let fields = format!("stat=1&uri=http://127.0.0.1:{game}/{name}/&host=x\n");
            let (startup, startup_served) = server(move |_| allnet::tests::packed(&fields));
            (startup, startup_served, game_served)
        };

        let (startup, startup_served, game_served) = world("one");
        let at = lead(&engine, "startup.example", "127.0.0.1", startup);
        let at = SocketAddr::from((at, startup));
        // A name that leads to the same server is at the same place, as amdaemon needs it.
        assert_eq!(lead(&engine, "other.example", "127.0.0.1", startup), at.ip());
        let game = game_server(&ask(at, power_on));
        assert_eq!(game.ip(), IpAddr::from([127, 83, 82, 2]));
        assert!(String::from_utf8(startup_served.join().unwrap())
            .unwrap()
            .ends_with("\r\n\r\nabc"));
        assert!(ask(game, b"GET /x HTTP/1.1\r\n\r\n").ends_with(b"one"));
        let got = String::from_utf8(game_served.join().unwrap()).unwrap();
        assert!(got.starts_with("GET /one/x HTTP/1.1\r\n"), "{got}");

        // The name leads to another startup server: the game is not told, and asks nothing.
        // The relay listens at the port of the first one; the second one is at another, which
        // only a test has, so it is put where the first one was.
        let (other, other_served, other_game_served) = world("two");
        {
            let mut table = engine.table.lock().unwrap();
            table.asked[0].port = other;
        }
        assert_eq!(lead(&engine, "startup.example", "localhost", startup), at.ip());
        assert!(String::from_utf8(other_served.join().unwrap()).unwrap().ends_with("\r\n\r\nabc"));
        wait_for(&log, "/two/");
        assert!(ask(game, b"GET /y HTTP/1.1\r\n\r\n").ends_with(b"two"));
        let got = String::from_utf8(other_game_served.join().unwrap()).unwrap();
        assert!(got.starts_with("GET /two/y HTTP/1.1\r\n"), "{got}");

        engine.shutdown();
        accept.join().unwrap();
    }

    #[test]
    fn the_relay_stands_in_for_servers_and_leaves_the_rest() {
        let mut tables = Tables::default();
        for line in ["A.example my.server", "nowhere.example", "left.example *", "*.b.example x"] {
            tables.push("names", line);
        }
        tables.push("addresses", "10.0.0.1 10.0.0.2");
        tables.push("paths", "E: D:\\amfs\\");
        let found = servers(tables.lines("names").iter().map(String::as_str));
        let name = |name: &str, server: &str| (name.to_string(), server.to_string());
        assert_eq!(found, [name("a.example", "my.server"), name("*.b.example", "x")]);

        // It could not listen for the other one, so that goes past it.
        stand_in_all(&mut tables, &[("a.example".into(), address(0))]);
        assert_eq!(
            tables.lines("names"),
            [
                "a.example 192.0.2.1",
                "nowhere.example",
                "left.example *",
                "*.b.example x",
                "192.0.2.1 127.83.82.1",
            ]
        );
        assert_eq!(tables.lines("addresses"), ["10.0.0.1 10.0.0.2", "192.0.2.1 127.83.82.1"]);
        assert_eq!(tables.lines("paths"), ["E: D:\\amfs\\"]);
        assert_eq!(Tables::decode(&tables.encode()), tables);
    }
}
