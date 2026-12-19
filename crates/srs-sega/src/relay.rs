//! What the plugin `relay` offers, which what the game sends to its servers goes through.

use std::net::SocketAddr;

use srs_plugin::{Flow, MergeMode, Result};

srs_plugin::service! {
    /// What the game sends to its servers, on its way through srs. Only there with `[relay]` on.
    ///
    /// - State `paths` (`MergeMode::Keyed`): the paths that plugins want to see, one per line
    /// - Hook `exchange`: a question of the game over HTTP at such a path and its answer, before
    ///   the game gets it, see [`Exchange`]
    pub struct Relay("relay");
}

impl Relay {
    pub const PATHS: &'static str = "paths";
    pub const PATHS_MODE: MergeMode = MergeMode::Keyed;
    pub const EXCHANGE: &'static str = "exchange";

    /// Calls `f` with every question of the game at a path that starts with one of `paths`, and
    /// its answer, which `f` may change. Only for servers that names lead to. The game is
    /// waiting, so be quick. Call this once.
    pub fn on_exchange(
        &self,
        paths: &[&str],
        f: impl Fn(&mut Exchange) + Send + Sync + 'static,
    ) -> Result<()> {
        let ours: Vec<String> = paths.iter().map(|path| path.to_string()).collect();
        self.0.hook(Self::EXCHANGE)?.attach(move |h| {
            let Some(mut exchange) = Exchange::decode(h.data()) else { return Flow::Continue };
            if ours.iter().any(|path| exchange.path().starts_with(path.as_str())) {
                f(&mut exchange);
                h.set(&exchange.encode());
            }
            Flow::Continue
        })?;
        self.0.state(Self::PATHS)?.set(paths.join("\n").as_bytes());
        Ok(())
    }
}

/// A question of the game and its answer. As bytes: the lengths of the first three as `u32`, then
/// `at` and `lead` as text, the request, and the response up to the end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exchange {
    /// An address where the relay listens, to give to the game in place of another server: that
    /// of [`Self::lead`]. It is the same one for every question to the same server.
    pub at: SocketAddr,
    /// Where what the game sends to `at` goes: `http://<host>[:<port>]/<path>`, with a path that
    /// takes the place of the `/` that the game asks with. With this set, the relay asks the same
    /// again when the name leads to another server, and calls again with the answer of that one,
    /// for this alone: the game has had its answer.
    pub lead: Option<String>,
    /// All of it, as the game sent it.
    pub request: Vec<u8>,
    /// All of it, as the server sent it.
    pub response: Vec<u8>,
}

impl Exchange {
    /// What the game asked for, such as `/sys/servlet/PowerOn`.
    pub fn path(&self) -> &str {
        let line = self.request.split(|b| *b == b'\r').next().unwrap_or_default();
        std::str::from_utf8(line).ok().and_then(|line| line.split(' ').nth(1)).unwrap_or("")
    }

    pub fn encode(&self) -> Vec<u8> {
        let (at, lead) = (self.at.to_string(), self.lead.as_deref().unwrap_or(""));
        let parts = [at.as_bytes(), lead.as_bytes(), &self.request];
        let mut out = Vec::new();
        for part in parts {
            out.extend_from_slice(&(part.len() as u32).to_le_bytes());
        }
        for part in parts {
            out.extend_from_slice(part);
        }
        out.extend_from_slice(&self.response);
        out
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        let (lengths, mut rest) = data.split_at_checked(12)?;
        let mut parts = [&[][..]; 3];
        for (part, len) in parts.iter_mut().zip(lengths.chunks(4)) {
            let len = u32::from_le_bytes(len.try_into().ok()?) as usize;
            (*part, rest) = rest.split_at_checked(len)?;
        }
        let text = |part| std::str::from_utf8(part).ok();
        Some(Self {
            at: text(parts[0])?.parse().ok()?,
            lead: text(parts[1])?.split_whitespace().next().map(str::to_string),
            request: parts[2].to_vec(),
            response: rest.to_vec(),
        })
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exchanges_survive_the_trip_and_know_their_path() {
        let mut exchange = Exchange {
            at: ([127, 83, 82, 2], 9).into(),
            lead: None,
            request: b"POST /a/b HTTP/1.1\r\n\r\nx".to_vec(),
            response: vec![0, 1, 255],
        };
        assert_eq!(exchange.path(), "/a/b");
        assert_eq!(Exchange::decode(&exchange.encode()), Some(exchange.clone()));
        exchange.lead = Some("http://a.example/".into());
        let bytes = exchange.encode();
        assert_eq!(Exchange::decode(&bytes), Some(exchange));
        for len in 0..40 {
            assert!(Exchange::decode(&bytes[..len]).is_none(), "{len}");
        }
    }
}
