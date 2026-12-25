//! `grok('%{IP:client} %{WORD:verb}')`: named regular expressions, put
//! together from a dictionary.
//!
//! The dictionary has the usual names. Its expressions were written for the
//! `regex` crate, which has no lookaround, so they may find a little more or
//! less around their edges than those of other implementations.

use regex::{Regex, RegexBuilder};

/// Names and what they stand for.
const DICTIONARY: &[(&str, &str)] = &[
    // Words and numbers.
    ("WORD", r"\b\w+\b"),
    ("NOTSPACE", r"\S+"),
    ("SPACE", r"\s*"),
    ("DATA", r".*?"),
    ("GREEDYDATA", r".*"),
    ("INT", r"[+-]?[0-9]+"),
    ("POSINT", r"\b[1-9][0-9]*\b"),
    ("NONNEGINT", r"\b[0-9]+\b"),
    ("BASE10NUM", r"[+-]?(?:[0-9]+(?:\.[0-9]+)?|\.[0-9]+)"),
    ("NUMBER", r"%{BASE10NUM}"),
    ("BASE16NUM", r"[+-]?(?:0[xX])?[0-9A-Fa-f]+"),
    ("BASE16FLOAT", r"\b[+-]?(?:0[xX])?(?:[0-9A-Fa-f]+(?:\.[0-9A-Fa-f]*)?|\.[0-9A-Fa-f]+)\b"),
    ("QUOTEDSTRING", r#"(?:"(?:\\.|[^\\"])*"|'(?:\\.|[^\\'])*'|`(?:\\.|[^\\`])*`)"#),
    ("QS", r"%{QUOTEDSTRING}"),
    ("UUID", r"[0-9A-Fa-f]{8}(?:-[0-9A-Fa-f]{4}){3}-[0-9A-Fa-f]{12}"),
    ("URN", r"urn:[0-9A-Za-z][0-9A-Za-z-]{0,31}:[!$%'()*+,./0-9:;=@A-Z_a-z-]+"),
    // People and machines.
    ("USERNAME", r"[A-Za-z0-9._-]+"),
    ("USER", r"%{USERNAME}"),
    ("EMAILLOCALPART", r"[A-Za-z0-9!#$%&'*+/=?^_`{|}~-]+(?:\.[A-Za-z0-9!#$%&'*+/=?^_`{|}~-]+)*"),
    ("EMAILADDRESS", r"%{EMAILLOCALPART}@%{HOSTNAME}"),
    ("HTTPDUSER", r"%{EMAILADDRESS}|%{USER}"),
    ("MAC", r"%{CISCOMAC}|%{WINDOWSMAC}|%{COMMONMAC}"),
    ("CISCOMAC", r"(?:[0-9A-Fa-f]{4}\.){2}[0-9A-Fa-f]{4}"),
    ("WINDOWSMAC", r"(?:[0-9A-Fa-f]{2}-){5}[0-9A-Fa-f]{2}"),
    ("COMMONMAC", r"(?:[0-9A-Fa-f]{2}:){5}[0-9A-Fa-f]{2}"),
    ("IPV4", r"\b(?:%{OCTET}\.){3}%{OCTET}\b"),
    ("OCTET", r"(?:25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9]?[0-9])"),
    (
        "IPV6",
        concat!(
            r"(?:(?:%{HEXTET}:){7}%{HEXTET}|(?:%{HEXTET}:){6}%{IPV4}",
            r"|(?:%{HEXTET}(?::%{HEXTET}){0,6})?::(?:%{HEXTET}:){0,5}(?:%{IPV4}|%{HEXTET})?)(?:%[0-9A-Za-z]+)?"
        ),
    ),
    ("HEXTET", r"[0-9A-Fa-f]{1,4}"),
    ("IP", r"%{IPV6}|%{IPV4}"),
    ("HOSTNAME", r"\b[0-9A-Za-z][0-9A-Za-z-]{0,62}(?:\.[0-9A-Za-z][0-9A-Za-z-]{0,62})*\.?"),
    ("HOST", r"%{HOSTNAME}"),
    ("IPORHOST", r"%{IP}|%{HOSTNAME}"),
    ("HOSTPORT", r"%{IPORHOST}:%{POSINT}"),
    // Paths and addresses of pages.
    ("PATH", r"%{UNIXPATH}|%{WINPATH}"),
    ("UNIXPATH", r"(?:/[\w%!$@:.,+~-]*)+"),
    ("WINPATH", r"(?:[A-Za-z]+:|\\)(?:\\[^\\?*]*)+"),
    ("TTY", r"/dev/(?:pts|tty(?:[pq])?)(?:\w+)?/?[0-9]*"),
    ("URIPROTO", r"[A-Za-z](?:[A-Za-z0-9+.-]+)+"),
    ("URIHOST", r"%{IPORHOST}(?::%{POSINT})?"),
    ("URIPATH", r"(?:/[A-Za-z0-9$.+!*'(){},~:;=@#%&_-]*)+"),
    ("URIPARAM", r"\?[A-Za-z0-9$.+!*'|(){},~@#%&/=:;_?\-\[\]<>]*"),
    ("URIPATHPARAM", r"%{URIPATH}(?:%{URIPARAM})?"),
    ("URI", r"%{URIPROTO}://(?:%{USER}(?::[^@]*)?@)?(?:%{URIHOST})?(?:%{URIPATHPARAM})?"),
    // Dates and times.
    (
        "MONTH",
        concat!(
            r"\b(?:[Jj]an(?:uary)?|[Ff]eb(?:ruary)?|[Mm]ar(?:ch)?|[Aa]pr(?:il)?|[Mm]ay|[Jj]une?|[Jj]uly?",
            r"|[Aa]ug(?:ust)?|[Ss]ep(?:tember)?|[Oo]ct(?:ober)?|[Nn]ov(?:ember)?|[Dd]ec(?:ember)?)\b"
        ),
    ),
    ("MONTHNUM", r"0?[1-9]|1[0-2]"),
    ("MONTHNUM2", r"0[1-9]|1[0-2]"),
    ("MONTHDAY", r"0[1-9]|[12][0-9]|3[01]|[1-9]"),
    ("DAY", r"(?:Mon|Tue|Wed|Thu|Fri|Sat|Sun)(?:s|nes|rs|ur)?(?:day)?"),
    ("YEAR", r"(?:[0-9]{2}){1,2}"),
    ("HOUR", r"2[0-3]|[01]?[0-9]"),
    ("MINUTE", r"[0-5][0-9]"),
    ("SECOND", r"(?:[0-5]?[0-9]|60)(?:[:.,][0-9]+)?"),
    ("TIME", r"%{HOUR}:%{MINUTE}(?::%{SECOND})"),
    ("DATE_US", r"%{MONTHNUM}[/-]%{MONTHDAY}[/-]%{YEAR}"),
    ("DATE_EU", r"%{MONTHDAY}[./-]%{MONTHNUM}[./-]%{YEAR}"),
    ("DATE", r"%{DATE_US}|%{DATE_EU}"),
    ("DATESTAMP", r"%{DATE}[- ]%{TIME}"),
    ("ISO8601_TIMEZONE", r"Z|[+-]%{HOUR}(?::?%{MINUTE})"),
    ("ISO8601_SECOND", r"%{SECOND}"),
    ("ISO8601_HOUR", r"2[0-3]|[01][0-9]"),
    (
        "TIMESTAMP_ISO8601",
        r"%{YEAR}-%{MONTHNUM}-%{MONTHDAY}[T ]%{HOUR}:?%{MINUTE}(?::?%{SECOND})?(?:%{ISO8601_TIMEZONE})?",
    ),
    ("TZ", r"[APMCE][SD]T|UTC"),
    ("DATESTAMP_RFC822", r"%{DAY} %{MONTH} %{MONTHDAY} %{YEAR} %{TIME} %{TZ}"),
    ("DATESTAMP_RFC2822", r"%{DAY}, %{MONTHDAY} %{MONTH} %{YEAR} %{TIME} %{ISO8601_TIMEZONE}"),
    ("DATESTAMP_OTHER", r"%{DAY} %{MONTH} %{MONTHDAY} %{TIME} %{TZ} %{YEAR}"),
    ("DATESTAMP_EVENTLOG", r"%{YEAR}%{MONTHNUM2}%{MONTHDAY}%{ISO8601_HOUR}%{MINUTE}%{SECOND}"),
    ("HTTPDATE", r"%{MONTHDAY}/%{MONTH}/%{YEAR}:%{TIME} %{INT}"),
    // Logs.
    (
        "LOGLEVEL",
        r"(?i:alert|trace|debug|notice|info(?:rmation)?|warn(?:ing)?|err(?:or)?|crit(?:ical)?|fatal|severe|emerg(?:ency)?)",
    ),
    ("SYSLOGTIMESTAMP", r"%{MONTH} +%{MONTHDAY} %{TIME}"),
    ("PROG", r"[!-Z\\^-~]+"),
    ("SYSLOGPROG", r"%{PROG:program}(?:\[%{POSINT:pid}\])?"),
    ("SYSLOGHOST", r"%{IPORHOST}"),
    ("SYSLOGFACILITY", r"<%{NONNEGINT:facility}.%{NONNEGINT:priority}>"),
    (
        "SYSLOGBASE",
        r"%{SYSLOGTIMESTAMP:timestamp} (?:%{SYSLOGFACILITY} )?%{SYSLOGHOST:logsource} %{SYSLOGPROG}:",
    ),
    (
        "COMMONAPACHELOG",
        concat!(
            r"%{IPORHOST:clientip} %{HTTPDUSER:ident} %{HTTPDUSER:auth} \[%{HTTPDATE:timestamp}\] ",
            r#""(?:%{WORD:verb} %{NOTSPACE:request}(?: HTTP/%{NUMBER:httpversion})?|%{DATA:rawrequest})" "#,
            r"%{NUMBER:response} (?:%{NUMBER:bytes}|-)"
        ),
    ),
    ("COMBINEDAPACHELOG", r"%{COMMONAPACHELOG} %{QS:referrer} %{QS:agent}"),
];

/// What a captured text becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Text,
    Int,
    Long,
    Float,
    Double,
    Boolean,
}

#[derive(Debug)]
struct Capture {
    /// The group of the expression that has it.
    group: usize,
    name: String,
    kind: Kind,
}

#[derive(Debug)]
pub(crate) struct Grok {
    regex: Regex,
    captures: Vec<Capture>,
}

/// Patterns may be put together from this many characters at most.
const LONGEST: usize = 64 << 10;

impl Grok {
    pub fn new(pattern: &str) -> Result<Grok, String> {
        let mut names = Vec::new();
        let expression = expand(pattern, &mut names, 0)?;
        let regex = RegexBuilder::new(&expression).size_limit(4 << 20).nest_limit(100).build();
        let regex = regex.map_err(|error| error.to_string())?;
        let mut captures = Vec::new();
        for (group, name) in regex.capture_names().enumerate() {
            let Some(name) = name else { continue };
            // Names of our own are numbers into the list; others are the user's.
            let ours = name.strip_prefix("grok_").and_then(|at| names.get(at.parse::<usize>().ok()?));
            let (name, kind) = ours.cloned().unwrap_or_else(|| (name.to_string(), Kind::Text));
            captures.push(Capture { group, name, kind });
        }
        Ok(Grok { regex, captures })
    }

    /// Names with what was captured under them, in the order of the pattern.
    pub fn extract<'t>(&self, text: &'t str) -> Option<Vec<(&str, Vec<&'t str>, Kind)>> {
        let found = self.regex.captures(text)?;
        let mut result: Vec<(&str, Vec<&str>, Kind)> = Vec::new();
        for capture in &self.captures {
            let Some(text) = found.get(capture.group) else { continue };
            match result.iter_mut().find(|(name, ..)| *name == capture.name) {
                Some((_, texts, _)) => texts.push(text.as_str()),
                None => result.push((&capture.name, vec![text.as_str()], capture.kind)),
            }
        }
        Some(result)
    }
}

/// Replaces `%{NAME}` and `%{NAME:key:type}` by what they stand for.
fn expand(pattern: &str, names: &mut Vec<(String, Kind)>, depth: u32) -> Result<String, String> {
    if depth > 10 {
        return Err("patterns refer to each other too deeply".to_string());
    }
    let (mut out, mut rest) = (String::new(), pattern);
    while let Some((before, after)) = rest.split_once("%{") {
        out.push_str(before);
        let Some((reference, next)) = after.split_once('}') else {
            return Err(format!("missing }} after %{{ in [{pattern}]"));
        };
        rest = next;
        let mut parts = reference.splitn(3, ':');
        let name = parts.next().unwrap_or_default();
        let Some((_, meaning)) = DICTIONARY.iter().find(|(known, _)| *known == name) else {
            return Err(format!("Unable to find pattern [{name}] in Grok's pattern dictionary"));
        };
        match parts.next() {
            Some(key) => {
                let kind = match parts.next() {
                    Some("int") => Kind::Int,
                    Some("long") => Kind::Long,
                    Some("float") => Kind::Float,
                    Some("double") => Kind::Double,
                    Some("boolean") => Kind::Boolean,
                    _ => Kind::Text,
                };
                names.push((key.to_string(), kind));
                let at = names.len() - 1;
                out.push_str(&format!("(?P<grok_{at}>{})", expand(meaning, names, depth + 1)?));
            }
            None => out.push_str(&format!("(?:{})", expand(meaning, names, depth + 1)?)),
        }
        if out.len() > LONGEST {
            return Err("the pattern is too long".to_string());
        }
    }
    Ok(out + rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(pattern: &str, text: &str) -> String {
        let grok = Grok::new(pattern).unwrap();
        let Some(found) = grok.extract(text) else { return "-".to_string() };
        found
            .iter()
            .map(|(name, texts, _)| format!("{name}={}", texts.join("+")))
            .collect::<Vec<_>>()
            .join(";")
    }

    #[test]
    fn all_names_can_be_used() {
        for (name, _) in DICTIONARY {
            assert!(Grok::new(&format!("%{{{name}:x}}")).is_ok(), "{name}");
        }
        assert!(Grok::new("%{NOPE}").is_err());
        assert!(Grok::new("(").is_err());
    }

    #[test]
    fn captures_by_name() {
        assert_eq!(show("%{IP:ip} %{WORD:w}", "from 10.0.0.1 hey"), "ip=10.0.0.1;w=hey");
        assert_eq!(show("%{WORD:a} %{WORD:a}", "x y"), "a=x+y");
        assert_eq!(show("(?<a>[a-z]+) (?<b>\\d+)", "abc 55"), "a=abc;b=55");
        assert_eq!(show("^%{WORD:a}$", "x y"), "-");
        for ip in ["::1", "fe80::1:2", "1:2:3:4:5:6:7:8", "::ffff:1.2.3.4", "255.0.0.9"] {
            assert_eq!(show("^%{IP:ip}$", ip), format!("ip={ip}"));
        }
    }

    #[test]
    fn a_line_of_a_web_server() {
        let line =
            r#"192.0.2.7 - ann [05/Feb/2024:08:09:10 +0100] "PUT /b?c=1 HTTP/1.1" 201 77 "-" "tool 1""#;
        assert_eq!(
            show("%{COMBINEDAPACHELOG}", line),
            "clientip=192.0.2.7;ident=-;auth=ann;timestamp=05/Feb/2024:08:09:10 +0100;verb=PUT;request=/b?c=1;\
             httpversion=1.1;response=201;bytes=77;referrer=\"-\";agent=\"tool 1\""
        );
    }
}
