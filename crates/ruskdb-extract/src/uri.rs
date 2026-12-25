//! Takes addresses apart, as `java.net.URI` does, and what it refuses as
//! `java.net.URL` does.

use crate::percent;

/// The parts of an address that it has. The path may be empty.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Uri {
    pub scheme: Option<String>,
    pub user_info: Option<String>,
    pub domain: Option<String>,
    pub port: Option<i32>,
    pub path: Option<String>,
    pub query: Option<String>,
    pub fragment: Option<String>,
}

impl Uri {
    pub fn parse(text: &str) -> Option<Uri> {
        strict(text).or_else(|| lenient(text))
    }

    /// What follows the last dot in the name of a file.
    pub fn extension(&self) -> Option<&str> {
        let last = self.path.as_ref()?.rsplit('/').next()?;
        last.rsplit_once('.').map(|(_, extension)| extension)
    }

    /// The name and password of a user. Without a colon there are neither.
    pub fn user(&self) -> Option<(&str, &str)> {
        self.user_info.as_ref()?.split_once(':')
    }
}

fn is_scheme(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_alphabetic())
        && text.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
}

/// Whether a part has nothing but letters, digits, escapes and these signs.
/// Characters beyond ASCII are fine, unless they are blanks or controls.
fn is_made_of(text: &str, signs: &str) -> bool {
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        let fits = match c {
            '%' => (0..2).all(|_| chars.next().is_some_and(|c| c.is_ascii_hexdigit())),
            c if c.is_ascii() => c.is_ascii_alphanumeric() || "_-!.~'()*".contains(c) || signs.contains(c),
            c => !c.is_whitespace() && !c.is_control(),
        };
        if !fits {
            return false;
        }
    }
    true
}

const IN_PATH: &str = ":@&=+$,/;";
const ANYWHERE: &str = ";/?:@&=+$,[]";

fn strict(text: &str) -> Option<Uri> {
    let decoded = |text: &str| percent::decode_valid(text);
    let mut uri = Uri::default();
    let (rest, fragment) = text.split_once('#').map_or((text, None), |(a, b)| (a, Some(b)));
    if fragment.is_some_and(|fragment| !is_made_of(fragment, ANYWHERE)) {
        return None;
    }
    uri.fragment = fragment.map(decoded);
    let mut rest = rest;
    let colon = rest.find([':', '/', '?']).filter(|at| rest[*at..].starts_with(':'));
    if let Some(at) = colon {
        if !is_scheme(&rest[..at]) {
            return None;
        }
        uri.scheme = Some(rest[..at].to_string());
        rest = &rest[at + 1..];
        if !rest.starts_with('/') {
            // `mailto:` and its like have no parts.
            return (!rest.is_empty() && is_made_of(rest, ANYWHERE)).then_some(uri);
        }
    }
    let (rest, query) = rest.split_once('?').map_or((rest, None), |(a, b)| (a, Some(b)));
    if query.is_some_and(|query| !is_made_of(query, ANYWHERE)) {
        return None;
    }
    uri.query = query.map(decoded);
    let mut path = rest;
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find('/').unwrap_or(after.len());
        path = &after[end..];
        let authority = &after[..end];
        if authority.is_empty() && path.is_empty() {
            return None;
        }
        // Any other name for a server is fine, but has no parts either.
        if !authority.is_empty() && !uri.read_server(authority) && !is_made_of(authority, "$,;:@&=+") {
            return None;
        }
    }
    if !is_made_of(path, IN_PATH) {
        return None;
    }
    uri.path = Some(decoded(path));
    Some(uri)
}

impl Uri {
    /// Reads `user@host:port`.
    fn read_server(&mut self, authority: &str) -> bool {
        let (user, server) = authority.rsplit_once('@').map_or((None, authority), |(a, b)| (Some(a), b));
        if user.is_some_and(|user| !is_made_of(user, ";:&=+$,")) {
            return false;
        }
        let colon = server.rfind(':').filter(|at| !server[*at..].contains(']'));
        let (host, port) = colon.map_or((server, ""), |at| (&server[..at], &server[at + 1..]));
        let port =
            if port.is_empty() { None } else { Some(port.parse::<i32>().ok().filter(|port| *port >= 0)) };
        if port == Some(None) || !is_host(host) {
            return false;
        }
        self.user_info = user.map(percent::decode_valid);
        self.domain = Some(host.to_string());
        self.port = port.flatten();
        true
    }
}

fn is_host(host: &str) -> bool {
    if let Some(ip) = host.strip_prefix('[').and_then(|host| host.strip_suffix(']')) {
        let ip = ip.split_once('%').map_or(ip, |(ip, _)| ip);
        return ip.parse::<std::net::Ipv6Addr>().is_ok();
    }
    if host.parse::<std::net::Ipv4Addr>().is_ok() {
        return true;
    }
    let host = host.strip_suffix('.').unwrap_or(host);
    let is_label = |label: &str| {
        !label.is_empty()
            && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    };
    host.split('.').all(is_label)
        && host.rsplit('.').next().is_some_and(|last| last.starts_with(|c: char| c.is_ascii_alphabetic()))
}

/// Addresses with signs that should have been escaped. Nothing is decoded.
fn lenient(text: &str) -> Option<Uri> {
    let text = text.trim();
    let (scheme, rest) = text.split_once(':')?;
    if !["http", "https", "ftp", "file"].contains(&scheme.to_ascii_lowercase().as_str()) {
        return None;
    }
    let mut uri = Uri { scheme: Some(scheme.to_string()), ..Uri::default() };
    let (rest, fragment) = rest.split_once('#').map_or((rest, None), |(a, b)| (a, Some(b)));
    uri.fragment = fragment.map(String::from);
    let (rest, query) = rest.split_once('?').map_or((rest, None), |(a, b)| (a, Some(b)));
    uri.query = query.map(String::from);
    let mut path = rest;
    if let Some(after) = rest.strip_prefix("//") {
        let end = after.find('/').unwrap_or(after.len());
        path = &after[end..];
        let (user, server) =
            after[..end].rsplit_once('@').map_or((None, &after[..end]), |(a, b)| (Some(a), b));
        uri.user_info = user.map(String::from);
        let colon = server.rfind(':').filter(|at| !server[*at..].contains(']'));
        let (host, port) = colon.map_or((server, ""), |at| (&server[..at], &server[at + 1..]));
        if host.contains(|c: char| c.is_whitespace() || c.is_control() || "\"<>\\^`{|}%/?#".contains(c)) {
            return None;
        }
        uri.port = if port.is_empty() { None } else { Some(port.parse().ok()?) };
        uri.domain = Some(host.to_string());
    }
    uri.path = Some(path.to_string());
    Some(uri)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_of_addresses() {
        let uri = Uri::parse("https://ann:s:t@shop.example:8443/a%20b/c.tar.gz?q=%31#end").unwrap();
        assert_eq!(uri.scheme.as_deref(), Some("https"));
        assert_eq!(uri.user(), Some(("ann", "s:t")));
        assert_eq!((uri.domain.as_deref(), uri.port), (Some("shop.example"), Some(8443)));
        assert_eq!((uri.path.as_deref(), uri.extension()), (Some("/a b/c.tar.gz"), Some("gz")));
        assert_eq!((uri.query.as_deref(), uri.fragment.as_deref()), (Some("q=1"), Some("end")));
    }

    #[test]
    fn unusual_addresses() {
        let show = |text: &str| Uri::parse(text).map(|uri| (uri.domain, uri.path));
        let some = |text: &str| Some(text.to_string());
        assert_eq!(show("mailto:a@b.example"), Some((None, None)));
        assert_eq!(show("/only/path"), Some((None, some("/only/path"))));
        assert_eq!(show("http://a_b/x"), Some((None, some("/x"))));
        assert_eq!(show("http://[::1]:80/"), Some((some("[::1]"), some("/"))));
        assert_eq!(show("http://h/a|%zz"), Some((some("h"), some("/a|%zz"))));
        assert_eq!(show("http://a b/"), None);
        assert_eq!(show("ht tp://a"), None);
    }
}
