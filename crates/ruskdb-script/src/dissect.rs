//! `dissect('%{a} %{b}')`: splits text at the delimiters between its keys.

use std::collections::BTreeMap;

/// How a key takes part in the result.
#[derive(Debug, Clone, PartialEq)]
enum Kind {
    Plain,
    /// `%{+a}` or `%{+a/2}`: joined with the others of its name, in order.
    Append(usize),
    /// `%{?a}` and `%{}`: matched and forgotten.
    Skip,
    /// `%{*a}`: the name for the value that `%{&a}` finds.
    Name,
    Value,
}

#[derive(Debug)]
struct Key {
    name: String,
    kind: Kind,
    /// `->`: the delimiter may be repeated.
    padded: bool,
    /// What stands between this key and the next.
    delimiter: String,
}

#[derive(Debug)]
pub(crate) struct Dissect {
    /// What has to stand before the first key.
    start: String,
    keys: Vec<Key>,
    separator: String,
}

impl Dissect {
    pub fn new(pattern: &str, separator: &str) -> Result<Dissect, String> {
        let error = |why: &str| Err(format!("Unable to parse pattern: {pattern} Reason: {why}"));
        let (mut start, mut keys, mut rest) = (None, Vec::<Key>::new(), pattern);
        while let Some((before, after)) = rest.split_once("%{") {
            let Some((name, next)) = after.split_once('}') else { break };
            match keys.last_mut() {
                Some(key) => key.delimiter = before.to_string(),
                None => start = Some(before.to_string()),
            }
            keys.push(read_key(name));
            rest = next;
        }
        let Some(start) = start else { return error("Unable to find any keys or delimiters.") };
        if let Some(key) = keys.last_mut() {
            key.delimiter = rest.to_string();
        }
        for key in &keys {
            let partner = match key.kind {
                Kind::Name => Kind::Value,
                Kind::Value => Kind::Name,
                _ => continue,
            };
            if !keys.iter().any(|other| other.kind == partner && other.name == key.name) {
                return error(&format!(
                    "Found invalid key/reference associations: '{}' Please ensure each '*<key>' is matched with a \
                     matching '&<key>",
                    key.name
                ));
            }
        }
        Ok(Dissect { start, keys, separator: separator.to_string() })
    }

    /// The keys with their values, or none if the text is made otherwise.
    pub fn extract(&self, text: &str) -> Option<Vec<(String, String)>> {
        let mut rest = text.strip_prefix(self.start.as_str())?;
        let mut found: Vec<(&Key, &str)> = Vec::new();
        for (at, key) in self.keys.iter().enumerate() {
            let last = at + 1 == self.keys.len();
            if key.delimiter.is_empty() {
                // Without a delimiter only the last key can end anywhere.
                if !last {
                    return None;
                }
                found.push((key, rest));
                break;
            }
            let (value, after) = rest.split_once(key.delimiter.as_str())?;
            found.push((key, value));
            rest = after;
            while key.padded && rest.starts_with(key.delimiter.as_str()) {
                rest = &rest[key.delimiter.len()..];
            }
        }
        Some(self.result(&found))
    }

    fn result(&self, found: &[(&Key, &str)]) -> Vec<(String, String)> {
        let mut result: Vec<(String, String)> = Vec::new();
        let mut parts: BTreeMap<&str, Vec<(usize, &str)>> = BTreeMap::new();
        for (key, value) in found {
            match key.kind {
                Kind::Plain => put(&mut result, &key.name, value.to_string()),
                Kind::Append(order) => {
                    let parts = parts.entry(&key.name).or_default();
                    parts.push((order, value));
                    parts.sort_by_key(|(order, _)| *order);
                    let joined: Vec<&str> = parts.iter().map(|(_, value)| *value).collect();
                    put(&mut result, &key.name, joined.join(&self.separator));
                }
                Kind::Name => {
                    let named =
                        found.iter().find(|(other, _)| other.kind == Kind::Value && other.name == key.name);
                    put(&mut result, value, named.map_or("", |(_, value)| value).to_string());
                }
                Kind::Skip | Kind::Value => {}
            }
        }
        result
    }
}

fn put(into: &mut Vec<(String, String)>, name: &str, value: String) {
    match into.iter_mut().find(|(known, _)| known == name) {
        Some((_, old)) => *old = value,
        None => into.push((name.to_string(), value)),
    }
}

fn read_key(text: &str) -> Key {
    let (text, padded) = text.strip_suffix("->").map_or((text, false), |text| (text, true));
    let mut kind = Kind::Plain;
    let mut name = text;
    if let Some(rest) = text.strip_prefix('+') {
        let (before, order) = rest.rsplit_once('/').unwrap_or((rest, ""));
        (name, kind) = match order.parse() {
            Ok(order) => (before, Kind::Append(order)),
            Err(_) => (rest, Kind::Append(0)),
        };
    } else if let Some(rest) = text.strip_prefix('*') {
        (name, kind) = (rest, Kind::Name);
    } else if let Some(rest) = text.strip_prefix('&') {
        (name, kind) = (rest, Kind::Value);
    } else if let Some(rest) = text.strip_prefix('?') {
        (name, kind) = (rest, Kind::Skip);
    } else if text.is_empty() {
        kind = Kind::Skip;
    }
    Key { name: name.to_string(), kind, padded, delimiter: String::new() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(pattern: &str, separator: &str, text: &str) -> String {
        let found = Dissect::new(pattern, separator).unwrap().extract(text);
        found.map_or("-".into(), |found| {
            found.iter().map(|(name, value)| format!("{name}={value}")).collect::<Vec<_>>().join(";")
        })
    }

    #[test]
    fn keys_take_what_is_between_delimiters() {
        assert_eq!(show("[%{a}] %{b}", "", "[x] y z"), "a=x;b=y z");
        assert_eq!(show("%{a->} %{b}", "", "x    y"), "a=x;b=y");
        assert_eq!(show("%{a} %{b}", "", "xy"), "-");
        assert_eq!(show("%{a},%{b},%{c}", "", "1,,3"), "a=1;b=;c=3");
        assert_eq!(show("%{?a} %{} %{b}", "", "1 2 3"), "b=3");
    }

    #[test]
    fn keys_can_be_joined_and_named() {
        assert_eq!(show("%{+a/2} %{+a/1}", "-", "x y"), "a=y-x");
        assert_eq!(show("%{*k}=%{&k}", "", "x=y"), "x=y");
        assert!(Dissect::new("%{*k}", "").is_err());
        assert!(Dissect::new("none", "").is_err());
    }
}
