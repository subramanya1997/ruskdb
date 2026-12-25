//! Dissect: splits text at the delimiters between keys, as in `%{a} %{b}`.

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

/// Splits text at the delimiters between the keys of a pattern.
#[derive(Debug)]
pub struct Dissect {
    /// What has to stand before the first key.
    start: String,
    keys: Vec<Key>,
    separator: String,
}

/// Why a pattern was refused, with the type Elasticsearch has for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Malformed {
    pub kind: &'static str,
    pub reason: String,
}

impl Dissect {
    /// Reads a pattern. The separator goes between values that are joined.
    pub fn new(pattern: &str, separator: &str) -> Result<Dissect, Malformed> {
        let error = |why: &str| {
            let reason = format!("Unable to parse pattern: {pattern} Reason: {why}");
            Err(Malformed { kind: "pattern_parse", reason })
        };
        let (mut start, mut keys, mut rest) = (None, Vec::<Key>::new(), pattern);
        while let Some((before, after)) = rest.split_once("%{") {
            let Some((name, next)) = after.split_once('}') else { break };
            match keys.last_mut() {
                Some(key) => key.delimiter = before.to_string(),
                None => start = Some(before.to_string()),
            }
            keys.push(read_key(name)?);
            rest = next;
        }
        let start = start.filter(|_| keys.iter().any(|key| key.kind != Kind::Skip));
        let Some(start) = start else { return error("Unable to find any keys or delimiters.") };
        if let Some(key) = keys.last_mut() {
            key.delimiter = rest.to_string();
        }
        let names = |kind: Kind| keys.iter().filter(move |key| key.kind == kind).map(|key| key.name.as_str());
        let mut alone: Vec<&str> = names(Kind::Name).chain(names(Kind::Value)).collect();
        let paired = |name: &str| {
            let one = |kind: Kind| names(kind).filter(|other| *other == name).count() == 1;
            one(Kind::Name) && one(Kind::Value)
        };
        alone.retain(|name| !paired(name));
        if !alone.is_empty() {
            return error(&format!(
                "Found invalid key/reference associations: '{}' Please ensure each '*<key>' is matched with a \
                 matching '&<key>",
                alone.join(",")
            ));
        }
        // What shares its name with values that are joined is joined to them.
        let joined: Vec<String> = keys
            .iter()
            .filter(|key| matches!(key.kind, Kind::Append(_)))
            .map(|key| key.name.clone())
            .collect();
        for key in &mut keys {
            if key.kind == Kind::Plain && joined.contains(&key.name) {
                key.kind = Kind::Append(0);
            }
        }
        Ok(Dissect { start, keys, separator: separator.to_string() })
    }

    /// The keys with their values, or none if the text is made otherwise.
    pub fn extract(&self, text: &str) -> Option<Vec<(String, String)>> {
        let mut rest = text.strip_prefix(self.start.as_str())?;
        // Later keys may be empty, but a text that ends before the first
        // was made otherwise.
        if rest.is_empty() {
            return None;
        }
        let mut found: Vec<(&Key, &str)> = Vec::new();
        let mut keys = self.keys.iter();
        while let Some(key) = keys.next() {
            if key.delimiter.is_empty() {
                // Without a delimiter only the last key can end anywhere.
                if keys.len() > 0 {
                    return None;
                }
                found.push((key, rest));
                break;
            }
            let delimiter = key.delimiter.as_str();
            let (value, after) = rest.split_once(delimiter)?;
            found.push((key, value));
            rest = after;
            // The same delimiter again belongs to the padding, or else to a
            // key without a value, whatever should stand behind that one.
            let mut padded = key.padded;
            while let Some(after) = rest.strip_prefix(delimiter) {
                if !padded {
                    let Some(empty) = keys.next() else { break };
                    found.push((empty, ""));
                    padded = empty.padded;
                    if keys.len() == 0 {
                        return Some(self.result(&found));
                    }
                }
                rest = after;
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

/// Reads what is between the braces: a name with one of the signs `+`, `*`,
/// `&` or `?` before it, and possibly `->` behind.
fn read_key(text: &str) -> Result<Key, Malformed> {
    let error = |why: &str| {
        let reason = format!("Unable to parse key: {text} Reason: {why}");
        Err(Malformed { kind: "key_parse", reason })
    };
    let (rest, padded) = text.strip_suffix("->").map_or((text, false), |rest| (rest, true));
    let signs = rest.chars().filter(|c| "/&?*+".contains(*c)).count();
    let numbered = rest.strip_prefix('+').and_then(|rest| rest.rsplit_once('/'));
    let numbered = numbered.and_then(|(name, order)| Some((name, order.parse::<usize>().ok()?)));
    let (name, kind) = match (signs, numbered, rest.chars().next()) {
        (0, ..) if rest.is_empty() => ("", Kind::Skip),
        (0, ..) => (rest, Kind::Plain),
        (2, Some((name, order)), _) => (name, Kind::Append(order)),
        (1, _, Some('+')) => (&rest[1..], Kind::Append(0)),
        (1, _, Some('*')) => (&rest[1..], Kind::Name),
        (1, _, Some('&')) => (&rest[1..], Kind::Value),
        (1, _, Some('?')) => (&rest[1..], Kind::Skip),
        (1, ..) => ("", Kind::Plain),
        _ if rest.starts_with('+') && rest.matches('/').count() == 1 && signs == 2 => ("", Kind::Plain),
        _ => return error("multiple modifiers are not allowed."),
    };
    if name.is_empty() && kind != Kind::Skip {
        return error("The key name could not be determined");
    }
    Ok(Key { name: name.to_string(), kind, padded, delimiter: String::new() })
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
        assert_eq!(show("%{a},%{b} %{c}", "", "1,,2 3"), "a=1;b=;c=2 3");
        assert_eq!(show("%{a},%{b->},%{c}", "", "1,,,3"), "a=1;b=;c=3");
        assert_eq!(show("%{a} %{b}", "", "x  y"), "a=x;b=");
        assert_eq!(show("%{a},%{b},", "", "1,,"), "a=1;b=");
        assert_eq!(show("%{?a} %{} %{b}", "", "1 2 3"), "b=3");
        assert_eq!(show("%{a}, %{b};", "", "1, 2"), "-");
        assert_eq!(show("%{a}", "", ""), "-");
        assert_eq!(show("k=%{a}", "", "k="), "-");
        assert_eq!(show(",%{a->}", "", ","), "-");
        assert_eq!(show("%{a} k=%{b}", "", "x k="), "a=x;b=");
    }

    #[test]
    fn keys_can_be_joined_and_named() {
        assert_eq!(show("%{+a/2} %{+a/1}", "-", "x y"), "a=y-x");
        assert_eq!(show("%{*k}=%{&k}", "", "x=y"), "x=y");
        assert_eq!(show("%{a} %{b} %{+a}", "/", "x y z"), "a=x/z;b=y");
        for pattern in ["%{*k}", "none", "%{} %{}", "%{+}", "%{+?a}", "%{+a/x}", "%{*a}%{*a}%{&a}"] {
            assert!(Dissect::new(pattern, "").is_err(), "{pattern}");
        }
    }
}
