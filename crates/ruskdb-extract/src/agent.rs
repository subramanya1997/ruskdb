//! What the `User-Agent` of a request tells: the program, the system it runs
//! on and the device.
//!
//! The expressions are those of the project ua-parser, which finds the first
//! that fits. Compiling them takes a moment and some megabytes, so that each
//! of the three groups waits until something asks for it.

use std::borrow::Cow;
use std::sync::LazyLock;

use ua_parser::{device, os, user_agent};

const EXPRESSIONS: &str = include_str!("../data/user-agents.yaml");

/// Bytes that are looked at. No browser sends as much, and every expression
/// takes time for every byte.
const MOST: usize = 8 << 10;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    pub name: String,
    pub version: Option<String>,
}

type Read = Vec<Vec<(&'static str, Cow<'static, str>)>>;

/// The entries of one group. The file is YAML, but of the plainest kind: a
/// list of flat objects whose values are quoted.
fn group(name: &str) -> Read {
    let mut entries: Read = Vec::new();
    let of_group = |line: &&str| line.starts_with(' ') || line.trim().is_empty() || line.starts_with('#');
    let start = |line: &&str| line.strip_suffix(':') != Some(name);
    for line in EXPRESSIONS.lines().skip_while(start).skip(1).take_while(of_group) {
        let line = line.trim_start();
        let line = match line.strip_prefix("- ") {
            Some(rest) => {
                entries.push(Vec::new());
                rest.trim_start()
            }
            None => line,
        };
        let Some((key, value)) = line.split_once(':').filter(|_| !line.starts_with('#')) else { continue };
        let value = value.trim();
        let quoted = |mark: char| value.strip_prefix(mark)?.rsplit_once(mark).map(|(value, _)| value);
        let value: Cow<str> = match quoted('\'') {
            Some(value) if value.contains("''") => value.replace("''", "'").into(),
            Some(value) => value.into(),
            None => quoted('"').unwrap_or(value).into(),
        };
        if let Some(entry) = entries.last_mut() {
            entry.push((key, value));
        }
    }
    entries
}

fn take(entry: &mut Vec<(&str, Cow<'static, str>)>, key: &str) -> Option<Cow<'static, str>> {
    let at = entry.iter().position(|(name, _)| *name == key)?;
    Some(entry.swap_remove(at).1)
}

// That all of them compile is for the test below to say.

static PROGRAMS: LazyLock<Option<user_agent::Extractor>> = LazyLock::new(|| {
    let parsers = group("user_agent_parsers").into_iter().map(|mut entry| user_agent::Parser {
        regex: take(&mut entry, "regex").unwrap_or_default(),
        family_replacement: take(&mut entry, "family_replacement"),
        v1_replacement: take(&mut entry, "v1_replacement"),
        v2_replacement: take(&mut entry, "v2_replacement"),
        v3_replacement: take(&mut entry, "v3_replacement"),
        v4_replacement: take(&mut entry, "v4_replacement"),
    });
    user_agent::Builder::new().push_all(parsers).ok()?.build().ok()
});

static SYSTEMS: LazyLock<Option<os::Extractor>> = LazyLock::new(|| {
    let parsers = group("os_parsers").into_iter().map(|mut entry| os::Parser {
        regex: take(&mut entry, "regex").unwrap_or_default(),
        os_replacement: take(&mut entry, "os_replacement"),
        os_v1_replacement: take(&mut entry, "os_v1_replacement"),
        os_v2_replacement: take(&mut entry, "os_v2_replacement"),
        os_v3_replacement: take(&mut entry, "os_v3_replacement"),
        os_v4_replacement: take(&mut entry, "os_v4_replacement"),
    });
    os::Builder::new().push_all(parsers).ok()?.build().ok()
});

static DEVICES: LazyLock<Option<device::Extractor>> = LazyLock::new(|| {
    let parsers = group("device_parsers").into_iter().map(|mut entry| device::Parser {
        regex: take(&mut entry, "regex").unwrap_or_default(),
        regex_flag: take(&mut entry, "regex_flag").map(|_| device::Flag::IgnoreCase),
        device_replacement: take(&mut entry, "device_replacement"),
        ..device::Parser::default()
    });
    device::Builder::new().push_all(parsers).ok()?.build().ok()
});

fn start_of(text: &str) -> &str {
    &text[..text.floor_char_boundary(MOST)]
}

/// The numbers up to the first that is missing, with dots between them.
fn version(parts: [Option<&str>; 4]) -> Option<String> {
    let there: Vec<&str> = parts.into_iter().map_while(|part| part).collect();
    (!there.is_empty()).then(|| there.join("."))
}

/// The program that sent the request.
pub fn program(text: &str) -> Option<Program> {
    let found = PROGRAMS.as_ref()?.extract(start_of(text))?;
    let version = version([found.major, found.minor, found.patch, found.patch_minor]);
    Some(Program { name: found.family.into_owned(), version })
}

/// The system it runs on.
pub fn system(text: &str) -> Option<Program> {
    let found = SYSTEMS.as_ref()?.extract(start_of(text))?;
    let parts = [&found.major, &found.minor, &found.patch, &found.patch_minor];
    let version = version(parts.map(|part| part.as_deref()));
    Some(Program { name: found.os.into_owned(), version })
}

/// The device, by its name.
pub fn device(text: &str) -> Option<String> {
    let found = DEVICES.as_ref()?.extract(start_of(text))?;
    Some(found.device.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browsers_are_known() {
        for (name, least) in [("user_agent_parsers", 300), ("os_parsers", 150), ("device_parsers", 600)] {
            let entries = group(name);
            assert!(entries.len() > least, "{name}: {}", entries.len());
            assert!(entries.iter().all(|entry| entry[0].0 == "regex" && !entry[0].1.is_empty()));
        }
        assert!(PROGRAMS.is_some() && SYSTEMS.is_some() && DEVICES.is_some());
        let of = |name: &str, version: &str| {
            Some(Program {
                name: name.into(),
                version: Some(version.to_string()).filter(|version| !version.is_empty()),
            })
        };
        let phone = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like \
                     Gecko) Version/17.0 Mobile/15E148 Safari/604.1";
        assert_eq!(program(phone), of("Mobile Safari", "17.0"));
        assert_eq!(system(phone), of("iOS", "17.0"));
        assert_eq!(device(phone).as_deref(), Some("iPhone"));
        assert_eq!(program("curl/8.5.0"), of("curl", "8.5.0"));
        assert_eq!((program("x"), system("x"), device("x")), (None, None, None));
        // Taking a long time over nonsense is not an option.
        let long = "Mozilla/5.0 (Linux; Android ".repeat(100_000);
        let started = std::time::Instant::now();
        assert_eq!((program(&long), system(&long)), (None, of("Android", "")));
        assert_eq!(device(&long).as_deref(), Some("Generic Smartphone"));
        assert!(started.elapsed().as_secs() < 5);
    }
}
