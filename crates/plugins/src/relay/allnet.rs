//! What SEGA's startup server (ALL.Net) answers a game that starts: among others `uri`, where the
//! server of the game itself is. The game asks no name about it later, so the relay puts itself
//! there, or the game would go to that server past it.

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

/// The server that `uri` names, if the relay can stand in for it: its host, its port, and the path
/// that what the game asks for starts with.
pub fn server(uri: &str) -> Option<(String, u16, String)> {
    // Only what the relay can read: it cannot stand in for a server that proves who it is.
    let rest = uri.strip_prefix("http://")?;
    let (server, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let (host, port) = match server.rsplit_once(':') {
        Some((host, port)) => (host, port.parse().ok()?),
        None => (server, 80),
    };
    let path = if path.is_empty() { "/" } else { path };
    Some((host.to_string(), port, path.to_string()))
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

/// Where the server of the game is by the `response` to PowerOn.
pub fn uri(response: &[u8]) -> Option<String> {
    Answer::of(response)?.uri().map(String::from)
}

/// The whole `response` to PowerOn with `instead` as the server of the game, which is asked with
/// the one that it names. `None` if there is nothing to change, or nothing that is understood.
pub fn rewrite(
    response: &[u8],
    instead: &mut dyn FnMut(&str) -> Option<String>,
) -> Option<Vec<u8>> {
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
        assert_eq!(uri(&packed(fields)).as_deref(), Some("http://title.example:8080/g/mai2/"));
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

        // No server at all, and nothing to put in its place.
        assert!(rewrite(&packed("stat=-1\n"), &mut |_| Some("x".into())).is_none());
        assert!(rewrite(&packed(fields), &mut |_| None).is_none());
    }

    #[test]
    fn a_server_is_a_host_a_port_and_where_its_paths_start() {
        let is = |host: &str, port, path: &str| Some((host.to_string(), port, path.to_string()));
        assert_eq!(server("http://t.example:8080/g/mai2/"), is("t.example", 8080, "/g/mai2/"));
        assert_eq!(server("http://t.example"), is("t.example", 80, "/"));
        // One that proves who it is.
        assert_eq!(server("https://t.example/"), None);
    }
}
