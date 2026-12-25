//! `field('name')` over doc values.

use std::rc::Rc;

use super::vectors::Elements;
use super::{Builder, Native, big, misc};
use crate::docs::{DocField, NewField};
use crate::elastic::{Bytes, IpAddress, Vector, show_ip};
use crate::error::{Result, null_pointer};
use crate::ops::wrong_class;
use crate::types::{self, ty};
use crate::value::Value;

pub(super) fn install(b: &mut Builder) {
    b.class(types::DOC_FUNCTIONS).fixed("Field field(String)", |vm, a| match a[0].as_str() {
        Ok(name) => Ok(Value::obj(NewField(vm.docs.given(name)?))),
        Err(_) => Err(null_pointer("Cannot invoke \"Object.toString()\" because \"key\" is null")),
    });
    b.class(types::FIELD)
        .method("String getName()", |vm, a| match super::write::name_of(vm, &a[0]) {
            Some(name) => Ok(Value::str(name)),
            None => Ok(Value::str(field(&a[0])?.name.to_string())),
        })
        .method("boolean isEmpty()", |vm, a| Ok(Value::Bool(size(vm, &a[0])? == 0)))
        .method("int size()", |vm, a| Ok(Value::Int(size(vm, &a[0])? as i32)));
    let first: Native = |_, a| get(&a[0], 0, &a[1]);
    let nth: Native = |_, a| get(&a[0], a[1].to_i32(), &a[2]);
    macro_rules! fields {
        ($($class:ident $first:literal $nth:literal;)*) => {
            $(b.class(types::$class).method($first, first).method($nth, nth);)*
        };
    }
    fields! {
        LONG_FIELD "long get(long)" "long get(int, long)";
        INTEGER_FIELD "int get(int)" "int get(int, int)";
        SHORT_FIELD "short get(int)" "short get(int, int)";
        BYTE_FIELD "byte get(int)" "byte get(int, int)";
        UNSIGNED_LONG_FIELD "long get(long)" "long get(int, long)";
        UNSIGNED_LONG_FIELD "long getValue(long)" "long getValue(int, long)";
        DOUBLE_FIELD "double get(double)" "double get(int, double)";
        SCALED_FLOAT_FIELD "double get(double)" "double get(int, double)";
        FLOAT_FIELD "float get(float)" "float get(int, float)";
        HALF_FLOAT_FIELD "float get(double)" "float get(int, double)";
        BOOLEAN_FIELD "boolean get(boolean)" "boolean get(int, boolean)";
        DATE_FIELD "ZonedDateTime get(ZonedDateTime)" "ZonedDateTime get(int, ZonedDateTime)";
        DATE_NANOS_FIELD "ZonedDateTime get(ZonedDateTime)" "ZonedDateTime get(int, ZonedDateTime)";
        KEYWORD_FIELD "String get(String)" "String get(int, String)";
        IP_FIELD "IPAddress get(IPAddress)" "IPAddress get(int, IPAddress)";
        BINARY_FIELD "ByteBuffer get(ByteBuffer)" "ByteBuffer get(int, ByteBuffer)";
        GEO_POINT_FIELD "GeoPoint get(GeoPoint)" "GeoPoint get(int, GeoPoint)";
        EMPTY_FIELD "def get(def)" "def get(int, def)";
        IP_FIELD "String asString(String)" "String asString(int, String)";
        KEYWORD_FIELD "String asString(String)" "String asString(int, String)";
        HALF_FLOAT_FIELD "double asDouble(double)" "double asDouble(int, double)";
        UNSIGNED_LONG_FIELD "BigInteger asBigInteger(BigInteger)" "BigInteger asBigInteger(int, BigInteger)";
    }
    // Where a value is asked for as another class than the field's own.
    b.class(types::IP_FIELD)
        .method("String asString(String)", |_, a| Ok(converted(get(&a[0], 0, &a[1])?, text_of_ip)))
        .method("String asString(int, String)", |_, a| {
            Ok(converted(get(&a[0], a[1].to_i32(), &a[2])?, text_of_ip))
        })
        .method("List asStrings()", |_, a| all(&a[0], text_of_ip));
    b.class(types::KEYWORD_FIELD).method("List asStrings()", |_, a| all(&a[0], Value::clone));
    b.class(types::HALF_FLOAT_FIELD)
        .method("double asDouble(double)", |_, a| Ok(double(&get(&a[0], 0, &a[1])?)))
        .method("double asDouble(int, double)", |_, a| Ok(double(&get(&a[0], a[1].to_i32(), &a[2])?)))
        .method("List asDoubles()", |_, a| all(&a[0], double));
    b.class(types::UNSIGNED_LONG_FIELD)
        .method("BigInteger asBigInteger(BigInteger)", |_, a| Ok(converted(get(&a[0], 0, &a[1])?, unsigned)))
        .method("BigInteger asBigInteger(int, BigInteger)", |_, a| {
            Ok(converted(get(&a[0], a[1].to_i32(), &a[2])?, unsigned))
        })
        .method("List asBigIntegers()", |_, a| all(&a[0], unsigned))
        .method("List getValues()", |_, a| all(&a[0], Value::clone));
    b.class(types::BINARY_FIELD)
        .method("ByteBuffer get(ByteBuffer)", |_, a| Ok(converted(get(&a[0], 0, &a[1])?, buffer)))
        .method("ByteBuffer get(int, ByteBuffer)", |_, a| {
            Ok(converted(get(&a[0], a[1].to_i32(), &a[2])?, buffer))
        });
    b.class(types::DENSE_VECTOR_FIELD)
        .method("DenseVector get()", |_, a| {
            let none =
                || Value::obj(Vector { numbers: Box::default(), elements: Elements::Floats, length: None });
            Ok(field(&a[0])?.get(0).unwrap_or_else(none))
        })
        .method("DenseVector get(DenseVector)", first);
}

/// Whether it is a field with a vector, which has no parts.
pub(super) fn is_vector(on: &Value) -> bool {
    on.as_obj::<NewField>().is_some_and(|NewField(field)| field.is_vector())
}

fn field(on: &Value) -> Result<&Rc<DocField>> {
    match on.as_obj::<NewField>() {
        Some(NewField(field)) => Ok(field),
        None => Err(wrong_class(on, ty::class(types::FIELD))),
    }
}

fn size(vm: &mut crate::vm::Vm, on: &Value) -> Result<usize> {
    match super::write::size_of(vm, on)? {
        Some(size) => Ok(size),
        None => Ok(field(on)?.len()),
    }
}

fn get(on: &Value, at: i32, default: &Value) -> Result {
    let found = usize::try_from(at).ok().and_then(|at| field(on).ok()?.get_new(at));
    Ok(found.unwrap_or_else(|| default.clone()))
}

fn all(on: &Value, as_other: fn(&Value) -> Value) -> Result {
    Ok(Value::list(field(on)?.all_new().iter().map(as_other).collect()))
}

/// The default of another class than the field's is left as it is.
fn converted(value: Value, as_other: fn(&Value) -> Value) -> Value {
    as_other(&value)
}

fn text_of_ip(value: &Value) -> Value {
    value.as_obj::<IpAddress>().map_or_else(|| value.clone(), |ip| Value::str(show_ip(ip.0)))
}

fn double(value: &Value) -> Value {
    Value::Double(value.to_f64())
}

fn unsigned(value: &Value) -> Value {
    match value {
        Value::Long(v) => Value::obj(big::Whole((*v as u64).into())),
        other => other.clone(),
    }
}

fn buffer(value: &Value) -> Value {
    value.as_obj::<Bytes>().map_or_else(|| value.clone(), |bytes| misc::buffer(&bytes.0))
}
