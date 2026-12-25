//! The rules for `ctx`: which of its keys a script may change, and to what.

use crate::context::Context;
use crate::error::{Result, Thrown, illegal_argument, unsupported};
use crate::map::{Map, MapKind};
use crate::types::{self, ClassId};
use crate::value::Value;
use crate::vm::Vm;

/// What a script may do with one key of `ctx`.
#[derive(Clone, Copy, PartialEq)]
enum Rule {
    /// Any value.
    Free,
    /// Set by the server only.
    Fixed,
    /// No such key, and none can be added.
    Unknown,
    /// Any value but null.
    Present,
    /// A string, or null.
    Text,
    /// A whole number, or null.
    Whole,
    /// A whole number that has to be there.
    Version,
    VersionType,
    Object,
    /// The document itself, which has to stay one.
    Source,
    /// `op` of an update, where unknown operations count as `none`.
    LenientOperation,
    Operation,
}

fn rule(context: Context, key: &str) -> Rule {
    if context == Context::Ingest {
        return match key {
            "_index" | "_id" | "_routing" => Rule::Text,
            "_type" => Rule::Fixed,
            "_version" => Rule::Version,
            "_version_type" => Rule::VersionType,
            "_if_seq_no" | "_if_primary_term" => Rule::Whole,
            "_dynamic_templates" => Rule::Object,
            _ => Rule::Free,
        };
    }
    match (key, context) {
        ("_source", _) => Rule::Source,
        ("op", Context::Update) => Rule::LenientOperation,
        ("op", _) => Rule::Operation,
        ("_index", Context::Reindex) => Rule::Present,
        ("_id", Context::Reindex) => Rule::Free,
        ("_routing", Context::Reindex) => Rule::Text,
        ("_version", Context::Reindex) => Rule::Whole,
        ("_index" | "_id" | "_routing" | "_version" | "_type" | "_now", _) => Rule::Fixed,
        _ => Rule::Unknown,
    }
}

/// The document an update is to make, unless there is one, has no version and
/// no routing yet.
const NOT_YET: [&str; 3] = ["_version", "_routing", "_type"];

fn rule_now(vm: &Vm, key: &str) -> Rule {
    let is_there = || matches!(&vm.globals.subject, Value::Map(ctx) if ctx.get_str(key).is_some());
    let context = vm.program.context;
    match rule(context, key) {
        Rule::Fixed if context != Context::Ingest && NOT_YET.contains(&key) && !is_there() => Rule::Unknown,
        rule => rule,
    }
}

const VERSION_TYPES: [&str; 3] = ["internal", "external", "external_gte"];
const OPERATIONS: [&str; 3] = ["delete", "index", "noop"];

/// Makes the first level of `ctx` follow the rules, where there are any.
pub(crate) fn prepare(context: Context, ctx: Value) -> Value {
    let Value::Map(map) = &ctx else { return ctx };
    match context {
        Context::Update | Context::UpdateByQuery | Context::Reindex | Context::Ingest => {
            let guarded = Map::new(MapKind::Context);
            for (key, value) in map.entries() {
                guarded.put(key, value);
            }
            Value::Map(guarded)
        }
        _ => ctx,
    }
}

fn shown(value: &Value) -> String {
    value.to_text().unwrap_or_default()
}

fn expect(key: &str, value: &Value, class: ClassId) -> Result<()> {
    if value.is_null() || value.class().is_some_and(|own| own.is_a(class)) {
        return Ok(());
    }
    Err(illegal_argument(format!(
        "{key} [{}] is wrong type, expected assignable to [{}], not [{}]",
        shown(value),
        class.name(),
        value.class_name()
    )))
}

fn expect_whole(key: &str, value: &Value) -> Result<()> {
    expect(key, value, types::NUMBER)?;
    match value {
        Value::Null | Value::Int(_) | Value::Long(_) | Value::Short(_) | Value::Byte(_) => Ok(()),
        _ => Err(illegal_argument(format!(
            "{key} may only be set to an int or a long but was [{}] with type [{}]",
            shown(value),
            value.class_name()
        ))),
    }
}

pub(crate) fn may_put(vm: &mut Vm, key: &Value, value: &Value) -> Result<()> {
    let name = shown(key);
    match rule_now(vm, &name) {
        Rule::Free => Ok(()),
        Rule::Fixed => Err(illegal_argument(format!("{name} cannot be updated"))),
        Rule::Unknown => {
            Err(illegal_argument(format!("Cannot put key [{name}] with value [{}] into ctx", shown(value))))
        }
        Rule::Text | Rule::LenientOperation => expect(&name, value, types::STRING),
        Rule::Whole => expect_whole(&name, value),
        Rule::Version | Rule::Present if value.is_null() => {
            Err(illegal_argument(format!("{name} cannot be null")))
        }
        Rule::Present => Ok(()),
        Rule::Version => expect_whole(&name, value),
        Rule::Object => expect(&name, value, types::MAP),
        Rule::VersionType => {
            expect(&name, value, types::STRING)?;
            match value.as_str() {
                Ok(kind) if !VERSION_TYPES.contains(&kind) => Err(illegal_argument(format!(
                    "{name} must be a null or one of [{}] but was [{kind}] with type [java.lang.String]",
                    VERSION_TYPES.join(", ")
                ))),
                _ => Ok(()),
            }
        }
        Rule::Source => match value {
            Value::Map(map) if !map.set => Ok(()),
            Value::Null => Err(illegal_argument("Expected [_source] to be a Map, not [null]")),
            _ => Err(illegal_argument(format!(
                "Expected [_source] to be a Map, not [{}] with type [{}]",
                shown(value),
                value.class_name()
            ))),
        },
        Rule::Operation => {
            expect(&name, value, types::STRING)?;
            match value.as_str() {
                Ok(op) if OPERATIONS.contains(&op) => Ok(()),
                _ => Err(illegal_argument(format!(
                    "[op] must be one of {}, not [{}]",
                    OPERATIONS.join(", "),
                    shown(value)
                ))),
            }
        }
    }
}

pub(crate) fn may_remove(vm: &mut Vm, key: &Value) -> Result<()> {
    let name = shown(key);
    match rule_now(vm, &name) {
        Rule::Fixed | Rule::Version | Rule::Present => {
            Err(illegal_argument(format!("{name} cannot be removed")))
        }
        Rule::Source | Rule::Unknown => Err(unsupported(format!("Cannot remove key {name} from ctx"))),
        _ => Ok(()),
    }
}

/// Names the first key that is in the way of removing them all.
pub(crate) fn may_not_clear(context: Context, ctx: &Map) -> Thrown {
    let first = match context {
        Context::Reindex => "op",
        Context::Ingest => "_version",
        _ if ctx.get_str("_routing").is_some() => "_routing",
        _ => "_id",
    };
    illegal_argument(format!("{first} cannot be removed"))
}

/// The answer to every change of the document in the condition of a processor.
#[cold]
pub(crate) fn frozen() -> Thrown {
    unsupported("Mutating ingest documents in conditionals is not supported")
}

/// `metadata().op = ...` is stricter than `ctx.op = ...`. In an update the
/// document may be `new`.
pub(crate) fn check_operation(context: Context, new: bool, op: &Value) -> Result<()> {
    let name = op.as_str().ok();
    if context != Context::Update {
        return if name.is_none() { Err(illegal_argument("op cannot be null")) } else { Ok(()) };
    }
    let allowed: &[&str] = if new { &["create", "noop"] } else { &OPERATIONS };
    match name {
        Some(name) if allowed.contains(&name) => Ok(()),
        Some("none") => Err(illegal_argument("'none' is not allowed, use 'noop' instead")),
        _ => {
            Err(illegal_argument(format!("op must be one of [{}], not [{}]", allowed.join(", "), shown(op))))
        }
    }
}
