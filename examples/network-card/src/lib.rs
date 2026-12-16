//! Scans a card sent over HTTP, e.g. by a phone. Shows how to put cards on the reader, and how
//! to offer something to other plugins.
//!
//! ```text
//! curl -d 01234567890123456789 http://127.0.0.1:8765/card
//! ```

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

use srs_plugin::builtin::{Card, Nfc};
use srs_plugin::{config, export, Ctx, MergeMode, Plugin, Result, State, Stop};

config! {
    #[name(en = "Cards over the network", zh = "网络刷卡", ja = "ネットワーク経由のカード")]
    #[doc(
        en = "Scans cards that are sent over the network, e.g. by a phone.",
        zh = "刷从网络发来的卡，例如用手机。",
        ja = "スマホなどからネットワーク経由で送られたカードを読み取ります。",
    )]
    struct Settings {
        #[name(en = "Address", zh = "地址", ja = "アドレス")]
        #[doc(
            en = "0.0.0.0:8765 lets others on your network scan cards, too. There is no password.",
            zh = "填 0.0.0.0:8765 时，同一网络里的其他设备也能刷卡。没有密码保护。",
            ja = "0.0.0.0:8765 にすると同じネットワークの他の機器からもカードを読ませられます。パスワードはありません。",
        )]
        listen: String = "127.0.0.1:8765",
        #[name(en = "Time on the reader", zh = "放卡时长", ja = "リーダーに置く時間")]
        #[doc(en = "In milliseconds.", zh = "单位为毫秒。", ja = "ミリ秒単位。")]
        hold_ms: u64 = 1000,
    }
}

struct NetworkCard;
export!(NetworkCard);

/// Reads a 20-digit access code.
fn parse_card(text: &str) -> Option<Card> {
    let digits: Vec<u8> =
        text.trim().chars().map(|c| c.to_digit(10).map(|d| d as u8)).collect::<Option<_>>()?;
    let bytes: Vec<u8> =
        digits.chunks(2).map(|pair| pair[0] << 4 | pair.get(1).unwrap_or(&0)).collect();
    match digits.len() {
        20 => Some(Card::aime(bytes.try_into().ok()?)),
        _ => None,
    }
}

/// Body of a `POST /card`. `None` for any other request.
fn read_request(stream: impl Read) -> std::io::Result<Option<String>> {
    // Nothing we are interested in is longer than this.
    let mut reader = BufReader::new(stream.take(4096));
    let mut line = String::new();
    reader.read_line(&mut line)?;
    if !line.starts_with("POST /card ") {
        return Ok(None);
    }
    let mut length = 0;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = String::new();
    reader.take(length).read_to_string(&mut body)?;
    Ok(Some(body))
}

struct Server {
    nfc: Nfc,
    scanned: State,
    hold: Duration,
    stop: Stop,
}

impl Server {
    fn handle(&self, mut stream: TcpStream) -> std::io::Result<()> {
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(2)))?;
        let card = read_request(&stream)?.and_then(|body| parse_card(&body));
        let status = if card.is_some() { "204 No Content" } else { "400 Bad Request" };
        write!(stream, "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
        drop(stream);

        if let Some(card) = card {
            self.scanned.set(&card.to_bytes());
            // The game only notices the card if it stays for a moment. Blocking here is fine:
            // this is our own thread.
            self.nfc.set_card(Some(card));
            self.stop.sleep(self.hold);
            self.nfc.set_card(None);
        }
        Ok(())
    }
}

impl Plugin for NetworkCard {
    const NAME: &'static str = "network_card";
    /// Others can listen to its state `scanned`.
    const PROVIDES: &'static [&'static str] = &["network_card"];
    type Config = Settings;
    type Uses = Nfc;

    fn start(ctx: Ctx, config: Settings, nfc: Nfc) -> Result<Self> {
        let scanned = ctx.provide("network_card")?.state("scanned", MergeMode::Latest)?;
        let hold = Duration::from_millis(config.hold_ms);
        let listener = TcpListener::bind(&config.listen)?;
        // Waiting for a connection could not be interrupted when the plugin has to stop.
        listener.set_nonblocking(true)?;
        ctx.log(format!("listening on {}", config.listen));
        ctx.spawn("http", move |stop| {
            let server = Server { nfc, scanned, hold, stop: stop.clone() };
            while stop.sleep(Duration::from_millis(20)) {
                while let Ok((stream, _)) = listener.accept() {
                    let _ = server.handle(stream);
                }
            }
        })?;
        Ok(Self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_cards_from_requests() {
        let read = |text: &str| read_request(text.as_bytes()).unwrap();
        let body =
            read("POST /card HTTP/1.1\r\ncontent-length: 20\r\n\r\n01234567890123456789junk");
        assert_eq!(
            parse_card(&body.unwrap()),
            Some(Card::aime([0x01, 0x23, 0x45, 0x67, 0x89, 0x01, 0x23, 0x45, 0x67, 0x89]))
        );
        assert_eq!(read("GET /card HTTP/1.1\r\n\r\n"), None);
        for bad in ["", "123", "0123456789012345678x", "012345678901234567890"] {
            assert_eq!(parse_card(bad), None);
        }
    }
}
