//! What the results of the scripts of aggregations stand for: the values
//! that others get from a field.

use crate::api::big;
use crate::api::collections::{View, elements};
use crate::docs::{DocValues, Values};
use crate::error::{Result, illegal_argument, null_pointer};
use crate::ops::wrong_class;
use crate::sent::{Unfit, pack};
use crate::time::Temporal;
use crate::types::{self, ty};
use crate::value::Value;
use crate::vm::Vm;

/// The numbers a result stands for, cut down to whole ones if `whole`. Those
/// of dates are milliseconds.
pub(crate) fn numbers(vm: &mut Vm, result: &Value, whole: bool, out: &mut Values) -> Result<()> {
    each(vm, result, |value| {
        let date = millis(value)?;
        match (date, value) {
            (Some(millis), _) if whole => out.push_long(millis),
            (Some(millis), _) => out.push_double(millis as f64),
            (_, Value::Bool(flag)) if whole => out.push_bool(*flag),
            (_, Value::Bool(flag)) => out.push_double(f64::from(u8::from(*flag))),
            _ => match number(value) {
                Some(_) if whole && value.is_number() => out.push_long(value.to_i64()),
                Some(_) if whole => out.push_long(big::low_bits(value)),
                Some(number) => out.push_double(number),
                None => {
                    let shown = value.to_text()?;
                    return Err(illegal_argument(format!(
                        "Unsupported script value [{shown}], expected a number, date, or boolean"
                    )));
                }
            },
        }
        Ok(())
    })
}

/// The same as text. Nothing within a list is an empty string.
pub(crate) fn texts(vm: &mut Vm, result: &Value, out: &mut Values) -> Result<()> {
    each(vm, result, |value| {
        match value {
            Value::Null => out.push_str(""),
            Value::Str(text) => out.push_str(text.as_str()),
            value => {
                let has_parts = matches!(value, Value::List(_) | Value::Map(_));
                if has_parts && matches!(pack(value), Err(Unfit::Endless)) {
                    let reason = "Iterable object is self-referencing itself (ScriptBytesValues value)";
                    return Err(illegal_argument(reason));
                }
                out.push_str(&value.to_text()?);
            }
        }
        Ok(())
    })
}

/// What a script made of a number, which has to be one again.
pub(crate) fn changed(result: &Value) -> Result<f64> {
    number(result).ok_or_else(|| match result {
        Value::Null => null_pointer(
            "Cannot invoke \"java.lang.Number.doubleValue()\" because the return value of \
             \"org.elasticsearch.script.AggregationScript.execute()\" is null",
        ),
        _ => wrong_class(result, ty::class(types::NUMBER)),
    })
}

/// Calls `with` for all that is in a collection or an array, or for what is
/// neither, if it is anything.
fn each(vm: &mut Vm, result: &Value, mut with: impl FnMut(&Value) -> Result<()>) -> Result<()> {
    let has_several = match result {
        Value::Null => return Ok(()),
        Value::List(_) => true,
        Value::Map(map) => map.set,
        Value::Obj(_) => result.as_obj::<DocValues>().is_some() || result.as_obj::<View>().is_some(),
        _ => false,
    };
    match has_several {
        true => elements(vm, result)?.iter().try_for_each(with),
        false => with(result),
    }
}

fn number(value: &Value) -> Option<f64> {
    if value.is_number() { Some(value.to_f64()) } else { big::to_f64(value) }
}

fn millis(value: &Value) -> Result<Option<i64>> {
    match value.as_obj::<Temporal>() {
        Some(date @ Temporal::Zoned(..)) => date.instant()?.map(|at| at.millis()).transpose(),
        _ => Ok(None),
    }
}
