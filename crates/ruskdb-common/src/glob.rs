//! Names with wildcards.

/// True when `name` matches `pattern`, where `*` stands for any characters.
pub fn glob(pattern: &str, name: &str) -> bool {
    let mut parts = pattern.split('*');
    let Some(mut rest) = name.strip_prefix(parts.next().unwrap_or("")) else { return false };
    let mut parts = parts.peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            return rest.ends_with(part);
        }
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.is_empty()
}

/// True when `pattern` matches `path` or something that it is in: a part of
/// it that ends before a dot. The dot may be one between objects or one in
/// the name of a field.
pub(crate) fn glob_around(pattern: &str, path: &str) -> bool {
    let Some((start, end)) = pattern.rsplit_once('*') else {
        return path.strip_prefix(pattern).is_some_and(|rest| rest.is_empty() || rest.starts_with('.'));
    };
    let mut parts = start.split('*');
    let Some(mut rest) = path.strip_prefix(parts.next().unwrap_or("")) else { return false };
    for part in parts {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.ends_with(end) || rest.match_indices('.').any(|(at, _)| rest[..at].ends_with(end))
}

#[cfg(test)]
mod tests {
    use super::{glob, glob_around};

    /// Every text of `most` letters at most.
    fn texts(letters: &str, most: usize) -> Vec<String> {
        let mut texts = vec![String::new()];
        let mut from = 0;
        for _ in 0..most {
            let to = texts.len();
            for at in from..to {
                texts.extend(
                    letters.chars().map(|letter| format!("{}{letter}", texts[at])).collect::<Vec<_>>(),
                );
            }
            from = to;
        }
        texts
    }

    #[test]
    fn what_is_around_a_path_is_matched_too() {
        let paths = texts("ab.", 6);
        for pattern in texts("ab.*", 4) {
            for path in &paths {
                let around = path.match_indices('.').any(|(at, _)| glob(&pattern, &path[..at]));
                let expected = around || glob(&pattern, path);
                assert_eq!(glob_around(&pattern, path), expected, "{pattern} {path}");
            }
        }
    }

    #[test]
    fn stars_stand_for_anything() {
        for (pattern, name) in [
            ("a", "a"),
            ("*", ""),
            ("*", "abc"),
            ("a*", "a"),
            ("*c", "abc"),
            ("a*b*c", "a-b-b-c"),
            ("**", "x"),
        ] {
            assert!(glob(pattern, name), "{pattern} {name}");
        }
        for (pattern, name) in [("a", "ab"), ("", "a"), ("a*b", "a"), ("ab*b", "ab"), ("*a*", "bcd")] {
            assert!(!glob(pattern, name), "{pattern} {name}");
        }
    }
}
