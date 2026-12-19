//! What SEGA's startup server (ALL.Net) answers a game that starts: among others `uri`, where the
//! server of the game itself is. The game asks no name about it later, so the relay puts itself
//! there, or the game would go to that server past it.

use std::net::SocketAddr;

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

/// The headers and the body of an HTTP message.
pub fn split(message: &[u8]) -> Option<(&str, &[u8])> {
    let end = message.windows(4).position(|w| w == b"\r\n\r\n")?;
    Some((std::str::from_utf8(&message[..end]).ok()?, &message[end + 4..]))
}

/// The value of the header `name` in `head`.
pub fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    let named = |line: &'a str| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then_some(value.trim())
    };
    head.lines().skip(1).find_map(named)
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

/// `uri` with the server that `relay` gives for the one it names, if it gives one: `relay` is
/// asked with the host and the port.
fn through(uri: &str, relay: &mut dyn FnMut(&str, u16) -> Option<SocketAddr>) -> Option<String> {
    // Only what the relay can read: it cannot stand in for a server that proves who it is.
    let rest = uri.strip_prefix("http://")?;
    let (server, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let (host, port) = match server.rsplit_once(':') {
        Some((host, port)) => (host, port.parse().ok()?),
        None => (server, 80),
    };
    Some(format!("http://{}{path}", relay(host, port)?))
}

/// The whole `response` to PowerOn with the server of the game at the relay, and the `uri` that it
/// had. `None` if there is nothing to change, or nothing that is understood.
pub fn rewrite(
    response: &[u8],
    relay: &mut dyn FnMut(&str, u16) -> Option<SocketAddr>,
) -> Option<(Vec<u8>, String)> {
    let (head, body) = split(response)?;
    let chunked = header(head, "Transfer-Encoding").is_some_and(|v| v.contains("chunked"));
    let body = if chunked { unchunk(body)? } else { body.to_vec() };
    // Squeezed, and written in letters and digits.
    let packed = header(head, "Pragma").is_some_and(|v| v.eq_ignore_ascii_case("DFI"));
    let text = match packed {
        true => {
            miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(&base64_decode(&body)?, 1 << 20)
                .ok()?
        }
        false => body.clone(),
    };
    let text = String::from_utf8(text).ok()?;

    let mut had = None;
    let fields: Vec<String> = text
        .split('&')
        .map(|field| {
            let Some(uri) = field.strip_prefix("uri=") else { return field.to_string() };
            let end = uri.trim_end().len();
            match through(&uri[..end], relay) {
                Some(to) => {
                    had = Some(uri[..end].to_string());
                    format!("uri={to}{}", &uri[end..])
                }
                None => field.to_string(),
            }
        })
        .collect();
    let had = had?;
    let text = fields.join("&");

    let mut new_body = match packed {
        true => base64_encode(&miniz_oxide::deflate::compress_to_vec_zlib(text.as_bytes(), 6))
            .into_bytes(),
        false => text.into_bytes(),
    };
    if packed {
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
    Some((out, had))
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
    fn the_server_of_the_game_is_at_the_relay_and_the_rest_is_as_it_was() {
        let fields = "stat=1&uri=http://title.example:8080/g/mai2/&host=title.example&place_id=1\n";
        let mut asked = Vec::new();
        let mut relay = |host: &str, port: u16| {
            asked.push((host.to_string(), port));
            Some("127.83.82.2:8080".parse().unwrap())
        };
        let (new, had) = rewrite(&packed(fields), &mut relay).unwrap();
        assert_eq!(had, "http://title.example:8080/g/mai2/");
        assert_eq!(asked, [("title.example".to_string(), 8080)]);
        assert_eq!(
            unpacked(&new),
            "stat=1&uri=http://127.83.82.2:8080/g/mai2/&host=title.example&place_id=1\n"
        );
        assert!(new.ends_with(b"\r\n"));
        assert_eq!(header(split(&new).unwrap().0, "Pragma"), Some("DFI"));

        // Not squeezed, in chunks, the last field, and without a port.
        let plain = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                      7\r\nstat=1&\r\n14\r\nuri=http://t.example\r\n0\r\n\r\n";
        let mut relay = |host: &str, port: u16| {
            assert_eq!((host, port), ("t.example", 80));
            Some("127.83.82.3:80".parse().unwrap())
        };
        let (new, _) = rewrite(plain, &mut relay).unwrap();
        let (head, body) = split(&new).unwrap();
        assert_eq!(body, b"stat=1&uri=http://127.83.82.3:80");
        assert_eq!(header(head, "Transfer-Encoding"), None);
        assert_eq!(header(head, "Content-Length"), Some("32"));

        // A server that proves who it is, no server at all, and a relay that has no place.
        let mut any = |_: &str, _: u16| Some("127.83.82.2:80".parse().unwrap());
        assert!(rewrite(&packed("stat=1&uri=https://t.example/\n"), &mut any).is_none());
        assert!(rewrite(&packed("stat=-1\n"), &mut any).is_none());
        assert!(rewrite(&packed(fields), &mut |_, _| None).is_none());
    }
}
