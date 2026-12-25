//! Under which conditions a document is to be written: only if it is still
//! what the caller knows it as, or if it has a lower version than the new one.

use ruskdb_common::{Error, Problem};
use ruskdb_ingest::Condition;

use super::documents::MAX_ID_BYTES;

/// What is to be done with a document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operation {
    Index,
    Create,
    Delete,
    Update {
        /// If there is no document, one is made of the changes.
        changes_as_upsert: bool,
        /// If there is no document, another one is written.
        upsert: bool,
        retries: bool,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum VersionType {
    #[default]
    Internal,
    External,
    ExternalOrEqual,
}

/// The sequence number of what has none. Hits of an index that does not tell
/// them have it, and whoever sends it back sets no condition.
const NO_NUMBER: i64 = -2;

/// The options about versions of a write, or of reading a document.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Versioning {
    if_seq_no: Option<u64>,
    if_primary_term: u64,
    version: Option<i64>,
    version_type: VersionType,
}

/// The value of a parameter that has to be a number.
pub(super) fn number(name: &str, value: &str) -> Result<i64, Error> {
    value.parse().map_err(|_| {
        let reason = format!("Failed to parse long parameter [{name}] with value [{value}]");
        let cause = Problem::bad("number_format_exception", format!("For input string: \"{value}\""));
        Problem::bad("illegal_argument_exception", reason).because(cause).into()
    })
}

impl Versioning {
    /// The new document is to have this version. It is one from elsewhere if
    /// `external` says whether the same version may be there already.
    pub(crate) fn of(version: i64, external: Option<bool>) -> Self {
        let version_type = match external {
            None => VersionType::Internal,
            Some(false) => VersionType::External,
            Some(true) => VersionType::ExternalOrEqual,
        };
        Self { version: Some(version), version_type, ..Self::default() }
    }

    /// `option` looks up one of the parameters of the URL, or of a bulk
    /// action.
    pub(super) fn read(option: impl Fn(&str) -> Option<String>) -> Result<Self, Error> {
        let of = |name: &str| option(name).or_else(|| option(&format!("_{name}")));
        let long = |name: &str| of(name).map(|value| number(name, &value)).transpose();
        let not_negative = |what: &str, value: Option<i64>, end: &str| match value {
            Some(value) => u64::try_from(value)
                .map(Some)
                .map_err(|_| Error::invalid(format!("{what} must be non negative. got [{value}]{end}"))),
            None => Ok(None),
        };
        let version_type = match of("version_type").as_deref() {
            None | Some("internal") => VersionType::Internal,
            Some("external" | "external_gt") => VersionType::External,
            Some("external_gte") => VersionType::ExternalOrEqual,
            Some(other) => return Err(Error::invalid(format!("No version type match [{other}]"))),
        };
        let if_seq_no = long("if_seq_no")?.filter(|number| *number != NO_NUMBER);
        Ok(Self {
            if_seq_no: not_negative("sequence numbers", if_seq_no, ".")?,
            if_primary_term: not_negative("primary term", long("if_primary_term")?, "")?.unwrap_or(0),
            version: long("version")?,
            version_type,
        })
    }

    /// The version a document that is read has to have.
    pub(super) fn wanted(&self) -> Option<i64> {
        self.version
    }

    /// Whether they say anything about the version itself, which no update may.
    pub(super) fn is_versioned(&self) -> bool {
        self.version.is_some() || self.version_type != VersionType::Internal
    }

    /// The condition these options come to. What is wrong with them is added
    /// to `problems`.
    pub(crate) fn condition(
        &self,
        operation: Operation,
        has_id: bool,
        problems: &mut Vec<String>,
    ) -> Option<Condition> {
        let Self { if_seq_no, if_primary_term, version, version_type } = *self;
        let external = version_type != VersionType::Internal;
        let before = problems.len();
        let mut wrong = |why: &str| problems.push(why.to_string());
        if operation == Operation::Create {
            if external {
                wrong("create operations only support internal versioning. use index instead");
            } else if version.is_some() {
                wrong("create operations do not support explicit versions. use index instead");
            } else if if_seq_no.is_some() {
                wrong("create operations do not support compare and set. use index instead");
            }
            if problems.len() > before {
                return None;
            }
        } else if !has_id && operation == Operation::Index && (external || version.is_some()) {
            wrong("an id must be provided if version type or value are set");
        }
        let mut wrong = |why: String| problems.push(why);
        let is_update = matches!(operation, Operation::Update { .. });
        // What the version is without being given.
        let given = version.unwrap_or(-3);
        if is_update && self.is_versioned() || !external && version.is_some() {
            wrong(
                "internal versioning can not be used for optimistic concurrency control. Please use \
                 `if_seq_no` and `if_primary_term` instead"
                    .into(),
            );
            if is_update {
                return None;
            }
        } else if external && given < 0 {
            let name = if version_type == VersionType::External { "EXTERNAL" } else { "EXTERNAL_GTE" };
            wrong(format!("illegal version value [{given}] for version type [{name}]"));
        } else if external && if_seq_no.is_some() {
            wrong("compare and write operations can not use versioning".into());
        }
        match if_seq_no {
            Some(_) if if_primary_term == 0 => wrong("ifSeqNo is set, but primary term is [0]".into()),
            None if if_primary_term != 0 => {
                wrong(format!("ifSeqNo is unassigned, but primary term is [{if_primary_term}]"));
            }
            _ => {}
        }
        if let (Operation::Update { changes_as_upsert, upsert, retries }, Some(_)) = (operation, if_seq_no) {
            if retries {
                wrong("compare and write operations can not be retried".into());
            }
            if changes_as_upsert {
                wrong("compare and write operations can not be used with upsert".into());
            }
            if upsert {
                wrong("upsert requests don't support `if_seq_no` and `if_primary_term`".into());
            }
        }
        if problems.len() > before {
            return None;
        }
        match (if_seq_no, u64::try_from(given)) {
            (Some(seq_no), _) => Some(Condition::SeqNo { seq_no, primary_term: if_primary_term }),
            (None, Ok(version)) if external => {
                Some(Condition::External { version, or_equal: version_type == VersionType::ExternalOrEqual })
            }
            _ => None,
        }
    }
}

pub(crate) const EMPTY_ID: &str = "if _id is specified it must not be empty";

/// Adds to `problems` if there cannot be a document with this `_id`.
pub(crate) fn check_id(
    id: Option<&str>,
    operation: Operation,
    problems: &mut Vec<String>,
) -> Result<(), Error> {
    let writes = matches!(operation, Operation::Index | Operation::Create);
    match id {
        Some("") if writes => return Err(Error::invalid(EMPTY_ID)),
        None if writes => {}
        None | Some("") => problems.push("id is missing".into()),
        Some(id) if id.len() > MAX_ID_BYTES => problems.push(format!(
            "id [{id}] is too long, must be no longer than {MAX_ID_BYTES} bytes but was: {}",
            id.len()
        )),
        Some(_) => {}
    }
    Ok(())
}

/// Adds to `problems` if a pipeline is asked for that cannot be meant.
pub(crate) fn check_pipeline(name: Option<&str>, problems: &mut Vec<String>) {
    if name == Some("") {
        problems.push("pipeline cannot be an empty string".into());
    }
}

/// The answer to a request that leaves out what it must not, or has what it
/// must not.
pub(crate) fn validation_failed(problems: &[String]) -> Error {
    let numbered = problems.iter().enumerate().map(|(i, problem)| format!("{}: {problem};", i + 1));
    let reason = format!("Validation Failed: {}", numbered.collect::<String>());
    Problem::bad("action_request_validation_exception", reason).into()
}
