//! Parameters that many endpoints share.

use std::collections::HashMap;

use ruskdb_common::{Error, Problem, Result};
use ruskdb_metastore::Expand;

use crate::warnings::warn;

pub(super) type Params = HashMap<String, String>;

/// Refuses parameters that an endpoint does not have, besides those that say
/// what the answer looks like.
pub(super) fn only_known(path: &str, params: &Params, known: &[&str]) -> Result<()> {
    let shared = ["pretty", "human", "error_trace", "filter_path", "format"];
    let is_known = |name: &str| known.contains(&name) || shared.contains(&name);
    let mut others: Vec<String> =
        params.keys().filter(|name| !is_known(name)).map(|name| format!("[{name}]")).collect();
    others.sort();
    if others.is_empty() {
        return Ok(());
    }
    let word = if others.len() == 1 { "parameter" } else { "parameters" };
    Err(Error::invalid(format!("request [{path}] contains unrecognized {word}: {}", others.join(", "))))
}

/// Whether a parameter that is on or off is on. Naming it is enough.
pub(super) fn flag(params: &Params, name: &str) -> bool {
    params.get(name).is_some_and(|value| value != "false")
}

/// The same for one that must not be misunderstood.
pub(super) fn strict_flag(params: &Params, name: &str) -> Result<Option<bool>> {
    match params.get(name).map(String::as_str) {
        None => Ok(None),
        Some("true" | "") => Ok(Some(true)),
        Some("false") => Ok(Some(false)),
        Some(other) => {
            let reason = format!("Failed to parse value [{other}] as only [true] or [false] are allowed.");
            let cause = Problem::bad("illegal_argument_exception", reason);
            let reason = format!("Could not convert [{name}] to boolean");
            Err(Problem::bad("illegal_argument_exception", reason).because(cause).into())
        }
    }
}

/// Those of the known names that `name` was probably meant to be.
fn alike<'a>(name: &str, known: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    // Comparing takes as long as both names together.
    if name.len() > 100 {
        return Vec::new();
    }
    let likeness = |known: &'a str| (strsim::normalized_levenshtein(name, known), known);
    let mut like: Vec<(f64, &str)> = known.map(likeness).filter(|(like, _)| *like > 0.5).collect();
    like.sort_by(|a, b| b.0.total_cmp(&a.0));
    like.into_iter().map(|(_, known)| known).collect()
}

/// What to say about the unknown field of a body, after its name.
pub(super) fn hint(name: &str, known: &[&str]) -> String {
    match alike(name, known.iter().copied())[..] {
        [] => String::new(),
        [one] => format!(" did you mean [{one}]?"),
        ref several => format!(" did you mean any of [{}]?", several.join(", ")),
    }
}

/// Refuses names that a request has and that mean nothing, together with
/// those that were probably meant.
pub(super) fn unrecognized<'a>(
    path: &str,
    what: &str,
    names: &[&str],
    known: impl Iterator<Item = &'a str> + Clone,
) -> Error {
    let describe = |name: &&str| {
        let like = if names.len() <= 100 { alike(name, known.clone()) } else { Vec::new() };
        match like[..] {
            [] => format!("[{name}]"),
            [one] => format!("[{name}] -> did you mean [{one}]?"),
            _ => format!("[{name}] -> did you mean any of [{}]?", like.join(", ")),
        }
    };
    let described = names.iter().map(describe).collect::<Vec<_>>().join(", ");
    let plural = if names.len() > 1 { "s" } else { "" };
    Error::invalid(format!("request [{path}] contains unrecognized {what}{plural}: {described}"))
}

/// What patterns match and what may be missing, where the request says so,
/// and otherwise as in `usual`.
pub(super) fn expand(params: &Params, usual: Expand) -> Result<Expand> {
    let mut expand = usual;
    if params.contains_key("ignore_throttled") {
        warn(
            "[ignore_throttled] parameter is deprecated because frozen indices have been deprecated. Consider cold \
             or frozen tiers in place of frozen indices."
                .into(),
        );
    }
    if let Some(states) = params.get("expand_wildcards") {
        (expand.open, expand.closed, expand.hidden) = (false, false, false);
        for state in states.split(',') {
            match state.trim().to_ascii_lowercase().as_str() {
                "open" => expand.open = true,
                "closed" => expand.closed = true,
                "hidden" => expand.hidden = true,
                "all" => (expand.open, expand.closed, expand.hidden) = (true, true, true),
                "none" => (expand.open, expand.closed, expand.hidden) = (false, false, false),
                _ => return Err(Error::invalid(format!("No valid expand wildcard value [{state}]"))),
            }
        }
    }
    if let Some(ignore) = strict_flag(params, "ignore_unavailable")? {
        expand.ignore_unavailable = ignore;
    }
    if let Some(allow) = strict_flag(params, "allow_no_indices")? {
        expand.allow_no_indices = allow;
    }
    Ok(expand)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_probably_meant() {
        let refuse =
            |names: &[&str]| unrecognized("/x", "metric", names, ["docs", "store", "score"].into_iter());
        assert!(refuse(&["doc"]).to_string().ends_with("unrecognized metric: [doc] -> did you mean [docs]?"));
        let two = refuse(&["scor", "xyz"]).to_string();
        assert!(two.ends_with("metrics: [scor] -> did you mean any of [score, store]?, [xyz]"), "{two}");
        assert!(refuse(&[&"doc".repeat(100)]).to_string().ends_with("doc]"));
    }
}
