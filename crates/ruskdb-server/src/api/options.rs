//! Parameters that many endpoints share.

use std::collections::HashMap;

use ruskdb_common::{Error, Problem, Result};
use ruskdb_metastore::Expand;

pub(super) type Params = HashMap<String, String>;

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

/// For what cannot be undone, or stops an index from being used: it is too
/// easily done to more indexes than was meant.
pub(super) fn refuse_patterns(expression: &str) -> Result<()> {
    match expression.is_empty() || expression == "_all" || expression.contains('*') {
        true => Err(Error::invalid("Wildcard expressions or all indices are not allowed")),
        false => Ok(()),
    }
}

/// What patterns match and what may be missing, where the request says so,
/// and otherwise as in `usual`.
pub(super) fn expand(params: &Params, usual: Expand) -> Result<Expand> {
    let mut expand = usual;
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
