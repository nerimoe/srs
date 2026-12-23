//! Built-in `allnet` plugin: what SEGA's startup server (ALL.Net) answers a game that starts, as it
//! goes through the relay: among others `uri`, where the server of the game itself is. The game
//! asks no name about it later, so it is told the relay instead, or it would go to that server
//! past it. Without `[relay]`, this does nothing.

use srs_plugin::{Ctx, Plugin};
use srs_sega::relay::{header, split, Exchange, Relay};

/// What a game asks the startup server as it starts.
pub const POWER_ON: &str = "/sys/servlet/PowerOn";

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = chunk.iter().fold(0u32, |n, &b| n << 8 | u32::from(b)) << (8 * (3 - chunk.len()));
        for i in 0..4 {
            let sextet = (n >> (18 - 6 * i)) & 63;
            out.push(if i <= chunk.len() { BASE64[sextet as usize] as char } else { '=' });
        }
    }
    out
}

fn base64_decode(text: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let (mut n, mut bits) = (0u32, 0);
    for &c in text.iter().filter(|c| !c.is_ascii_whitespace() && **c != b'=') {
        n = n << 6 | BASE64.iter().position(|&b| b == c)? as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((n >> bits) as u8);
        }
    }
    Some(out)
}

/// What a body in chunks is as a whole.
fn unchunk(mut body: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line = body.windows(2).position(|w| w == b"\r\n")?;
        let size = std::str::from_utf8(&body[..line]).ok()?.split(';').next()?.trim();
        let size = usize::from_str_radix(size, 16).ok()?;
        body = &body[line + 2..];
        if size == 0 {
            return Some(out);
        }
        out.extend_from_slice(body.get(..size)?);
        body = body.get(size + 2..)?;
    }
}

/// What a startup server says, as the game reads it.
struct Answer<'a> {
    head: &'a str,
    body: Vec<u8>,
    /// Squeezed, and written in letters and digits.
    packed: bool,
    text: String,
}

impl<'a> Answer<'a> {
    fn of(response: &'a [u8]) -> Option<Self> {
        let (head, body) = split(response)?;
        let chunked = header(head, "Transfer-Encoding").is_some_and(|v| v.contains("chunked"));
        let body = if chunked { unchunk(body)? } else { body.to_vec() };
        let packed = header(head, "Pragma").is_some_and(|v| v.eq_ignore_ascii_case("DFI"));
        let text = match packed {
            true => miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(
                &base64_decode(&body)?,
                1 << 20,
            )
            .ok()?,
            false => body.clone(),
        };
        Some(Self { head, body, packed, text: String::from_utf8(text).ok()? })
    }

    fn uri(&self) -> Option<&str> {
        self.text.split('&').find_map(|field| field.strip_prefix("uri=")).map(str::trim_end)
    }
}

/// The whole `response` to PowerOn with `instead` as the server of the game, which is asked with
/// the one that it names. `None` if there is nothing to change, or nothing that is understood.
fn rewrite(response: &[u8], instead: &mut dyn FnMut(&str) -> Option<String>) -> Option<Vec<u8>> {
    let answer = Answer::of(response)?;
    let new = instead(answer.uri()?)?;
    let fields: Vec<String> = answer
        .text
        .split('&')
        .map(|field| match field.strip_prefix("uri=") {
            // With the line break after it, if it is the last one.
            Some(uri) => format!("uri={new}{}", &uri[uri.trim_end().len()..]),
            None => field.to_string(),
        })
        .collect();
    let text = fields.join("&");

    let (head, body) = (answer.head, &answer.body);
    let mut new_body = match answer.packed {
        true => base64_encode(&miniz_oxide::deflate::compress_to_vec_zlib(text.as_bytes(), 6))
            .into_bytes(),
        false => text.into_bytes(),
    };
    if answer.packed {
        // The line break after it, if there was one.
        let end = body.iter().rposition(|c| !c.is_ascii_whitespace()).map_or(0, |at| at + 1);
        new_body.extend_from_slice(&body[end..]);
    }
    let kept = head.lines().enumerate().filter(|(n, line)| {
        let name = line.split(':').next().unwrap_or("").trim();
        *n == 0
            || !(name.eq_ignore_ascii_case("Content-Length")
                || name.eq_ignore_ascii_case("Transfer-Encoding"))
    });
    let mut out = String::new();
    for (_, line) in kept {
        out.push_str(line);
        out.push_str("\r\n");
    }
    out.push_str(&format!("Content-Length: {}\r\n\r\n", new_body.len()));
    let mut out = out.into_bytes();
    out.extend_from_slice(&new_body);
    Some(out)
}

/// Puts the relay in place of the server of the game that `exchange` names. An error is for the
/// log.
pub fn stand_in(exchange: &mut Exchange) -> Result<(), String> {
    let mut lead = None;
    let at = exchange.at;
    let new = rewrite(&exchange.response, &mut |uri| {
        lead = Some(uri.to_string());
        // Only what the relay can read: it cannot stand in for a server that proves who it is.
        uri.starts_with("http://").then(|| format!("http://{at}/"))
    });
    match (lead, new) {
        (Some(uri), Some(new)) => {
            exchange.response = new;
            exchange.lead = Some(uri);
            Ok(())
        }
        (Some(uri), None) => {
            Err(format!("the server of the game is {uri}, which the relay cannot stand in for"))
        }
        // It does not take the game, which says so itself.
        (None, _) => Ok(()),
    }
}

pub struct Allnet;

impl Plugin for Allnet {
    const NAME: &'static str = "allnet";
    const CATEGORY: srs_plugin::Category = srs_sega::category::NETWORK;
    type Config = ();
    type Uses = ();

    fn start(ctx: Ctx, (): (), (): ()) -> srs_plugin::Result<Self> {
        // Usually there is no relay, and nothing to do.
        ctx.when(|ctx, relay: Relay| {
            relay.on_exchange(&[POWER_ON], move |exchange| {
                if let Err(why) = stand_in(exchange) {
                    ctx.log(why);
                }
            })
        })?;
        Ok(Self)
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// What a startup server says with `fields`, squeezed as games ask for it.
    pub fn packed(fields: &str) -> Vec<u8> {
        let body = base64_encode(&miniz_oxide::deflate::compress_to_vec_zlib(fields.as_bytes(), 6));
        format!(
            "HTTP/1.1 200 OK\r\nPragma: DFI\r\nContent-Length: {}\r\n\r\n{body}\r\n",
            body.len() + 2
        )
        .into_bytes()
    }

    /// The fields of a squeezed answer.
    pub fn unpacked(response: &[u8]) -> String {
        let (head, body) = split(response).unwrap();
        assert_eq!(header(head, "Content-Length"), Some(body.len().to_string().as_str()));
        let data = base64_decode(body).unwrap();
        String::from_utf8(miniz_oxide::inflate::decompress_to_vec_zlib(&data).unwrap()).unwrap()
    }

    #[test]
    fn base64_is_what_it_is_everywhere() {
        for (plain, coded) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foobar", "Zm9vYmFy")] {
            assert_eq!(base64_encode(plain.as_bytes()), coded);
            assert_eq!(base64_decode(coded.as_bytes()).unwrap(), plain.as_bytes());
        }
    }

    #[test]
    fn the_server_of_the_game_is_another_one_and_the_rest_is_as_it_was() {
        let fields = "stat=1&uri=http://title.example:8080/g/mai2/&host=title.example&place_id=1\n";
        let mut instead = |uri: &str| {
            assert_eq!(uri, "http://title.example:8080/g/mai2/");
            Some("http://127.83.82.2:9/".to_string())
        };
        let new = rewrite(&packed(fields), &mut instead).unwrap();
        assert_eq!(
            unpacked(&new),
            "stat=1&uri=http://127.83.82.2:9/&host=title.example&place_id=1\n"
        );
        assert!(new.ends_with(b"\r\n"));
        assert_eq!(header(split(&new).unwrap().0, "Pragma"), Some("DFI"));

        // Not squeezed, in chunks, and the last field.
        let plain = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                      7\r\nstat=1&\r\n14\r\nuri=http://t.example\r\n0\r\n\r\n";
        let new = rewrite(plain, &mut |_| Some("http://127.83.82.3:80/".into())).unwrap();
        let (head, body) = split(&new).unwrap();
        assert_eq!(body, b"stat=1&uri=http://127.83.82.3:80/");
        assert_eq!(header(head, "Transfer-Encoding"), None);
        assert_eq!(header(head, "Content-Length"), Some("33"));

        // As the relay has it.
        let mut exchange = Exchange {
            at: ([127, 83, 82, 2], 9).into(),
            lead: None,
            request: vec![],
            response: packed(fields),
        };
        stand_in(&mut exchange).unwrap();
        assert_eq!(exchange.lead.as_deref(), Some("http://title.example:8080/g/mai2/"));
        assert!(unpacked(&exchange.response).contains("&uri=http://127.83.82.2:9/&"));
        // A server that proves who it is stays where it is, and so does one that takes no game.
        for (fields, fine) in [("stat=1&uri=https://t.example/\n", false), ("stat=-1\n", true)] {
            let response = packed(fields);
            let mut exchange =
                Exchange { lead: None, response: response.clone(), ..exchange.clone() };
            assert_eq!(stand_in(&mut exchange).is_ok(), fine);
            assert_eq!((exchange.lead, exchange.response), (None, response));
        }

        // No server at all, and nothing to put in its place.
        assert!(rewrite(&packed("stat=-1\n"), &mut |_| Some("x".into())).is_none());
        assert!(rewrite(&packed(fields), &mut |_| None).is_none());
    }
}
