//! `StringBuilder` and `StringBuffer`.

use std::cell::{Cell, RefCell};

use super::string::{
    chars, code_point_at, code_point_before, code_points, get_chars, index_of, last_index_of,
    offset_by_code_points, unit_index, unit_range, units,
};
use super::{Builder, stream};
use crate::error::{Result, illegal_argument, string_index, throw_bare};
use crate::meter;
use crate::ops::wrong_class;
use crate::text::Out;
use crate::types::{self, ClassId, ty};
use crate::value::{Object, Text, Value};

/// Kept in UTF-16 units, as all positions are given in them.
struct StringBuilder {
    class: ClassId,
    units: RefCell<Vec<u16>>,
    charged: Cell<usize>,
}

impl StringBuilder {
    fn value(class: ClassId, units: Vec<u16>) -> Value {
        let builder = StringBuilder { class, units: RefCell::new(units), charged: Cell::new(0) };
        builder.recharge();
        Value::obj(builder)
    }

    fn recharge(&self) {
        let now = self.units.borrow().capacity() * 2;
        let before = self.charged.replace(now);
        if now > before { meter::alloc(now - before) } else { meter::free(before - now) }
    }

    fn text(&self) -> String {
        let units = self.units.borrow();
        meter::work(units.len() / 16);
        String::from_utf16_lossy(&units)
    }

    /// Puts units in the place of others.
    fn splice(&self, from: usize, to: usize, more: impl Iterator<Item = u16>) -> Result<()> {
        let mut units = self.units.borrow_mut();
        let room = units.capacity() - units.len();
        if more.size_hint().0 > room {
            meter::reserve(units.capacity().max(more.size_hint().0) * 4)?;
        }
        if to < units.len() {
            meter::work((units.len() - to) / 32);
        }
        if from == units.len() {
            units.extend(more);
        } else {
            units.splice(from..to, more);
        }
        drop(units);
        self.recharge();
        Ok(())
    }

    fn len(&self) -> usize {
        self.units.borrow().len()
    }
}

impl Drop for StringBuilder {
    fn drop(&mut self) {
        meter::free(self.charged.get());
    }
}

impl Object for StringBuilder {
    fn class(&self) -> ClassId {
        self.class
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        out.push(&self.text())
    }

    fn compare(&self, other: &Value) -> Option<std::cmp::Ordering> {
        other.as_obj::<StringBuilder>().map(|other| self.units.borrow().cmp(&other.units.borrow()))
    }
}

fn own(on: &Value) -> Result<&StringBuilder> {
    on.as_obj::<StringBuilder>().ok_or_else(|| wrong_class(on, ty::class(types::STRING_BUILDER)))
}

/// `start` and `end` as `delete` and `replace` take them: an end beyond the
/// text means the end of the text.
fn span(a: &[Value], len: usize) -> Result<(usize, usize)> {
    unit_range(a[1].to_i32(), a[2].to_i32().min(len as i32), len)
}

pub(super) fn install(b: &mut Builder) {
    install_class(b, types::STRING_BUILDER, true);
    install_class(b, types::STRING_BUFFER, false);
}

/// The two classes differ in name only, and in what their methods return.
fn install_class(b: &mut Builder, class: ClassId, builder: bool) {
    macro_rules! own_type {
        ($rest:literal) => {
            if builder { concat!("StringBuilder ", $rest) } else { concat!("StringBuffer ", $rest) }
        };
    }
    let members = b.class(class);
    let members = if builder {
        members
            .create("()", |_, _| Ok(StringBuilder::value(types::STRING_BUILDER, Vec::new())))
            .create("(CharSequence)", |_, a| {
                Ok(StringBuilder::value(types::STRING_BUILDER, units(&*chars(&a[0])?)))
            })
    } else {
        members
            .create("()", |_, _| Ok(StringBuilder::value(types::STRING_BUFFER, Vec::new())))
            .create("(CharSequence)", |_, a| {
                Ok(StringBuilder::value(types::STRING_BUFFER, units(&*chars(&a[0])?)))
            })
    };
    members
        .method(own_type!("append(def)"), |_, a| {
            let builder = own(&a[0])?;
            let at = builder.len();
            match &a[1] {
                Value::Str(text) if text.is_ascii() => {
                    builder.splice(at, at, text.as_str().bytes().map(u16::from))?;
                }
                Value::Char(unit) => builder.splice(at, at, std::iter::once(*unit))?,
                other => builder.splice(at, at, units(&Text::new(other.to_text()?)).into_iter())?,
            }
            Ok(a[0].clone())
        })
        .method(own_type!("append(CharSequence, int, int)"), |_, a| {
            let (builder, more) = (own(&a[0])?, units(&Text::new(a[1].to_text()?)));
            let (from, to, len) = (a[2].to_i32(), a[3].to_i32(), more.len());
            if from < 0 || from > to || to as usize > len {
                return Err(crate::error::index_out_of_bounds(format!(
                    "Range [{from}, {to}) out of bounds for length {len}"
                )));
            }
            let at = builder.len();
            builder.splice(at, at, more[from as usize..to as usize].iter().copied())?;
            Ok(a[0].clone())
        })
        .method(own_type!("appendCodePoint(int)"), |_, a| {
            let (builder, point) = (own(&a[0])?, a[1].to_i32());
            let at = builder.len();
            builder.splice(at, at, point_units(point)?.into_iter())?;
            Ok(a[0].clone())
        })
        .method("int capacity()", |_, a| Ok(Value::Int(own(&a[0])?.units.borrow().capacity().max(16) as i32)))
        .method("int codePointAt(int)", |_, a| {
            let units = own(&a[0])?.units.borrow();
            let at = unit_index(&a[1], units.len())?;
            Ok(Value::Int(code_point_at(&units, at)))
        })
        .method("int codePointBefore(int)", |_, a| {
            let units = own(&a[0])?.units.borrow();
            let at = unit_index(&Value::Int(a[1].to_i32().wrapping_sub(1)), units.len())?;
            Ok(Value::Int(code_point_before(&units, at + 1)))
        })
        .method("int codePointCount(int, int)", |_, a| {
            let units = own(&a[0])?.units.borrow();
            let (from, to) = unit_range(a[1].to_i32(), a[2].to_i32(), units.len())
                .map_err(|_| throw_bare(types::INDEX_OUT_OF_BOUNDS))?;
            Ok(Value::Int(code_points(&units[from..to]) as i32))
        })
        .method(own_type!("delete(int, int)"), |_, a| {
            let builder = own(&a[0])?;
            let (from, to) = span(a, builder.len())?;
            builder.splice(from, to, std::iter::empty())?;
            Ok(a[0].clone())
        })
        .method(own_type!("deleteCharAt(int)"), |_, a| {
            let builder = own(&a[0])?;
            let at = unit_index(&a[1], builder.len())?;
            builder.splice(at, at + 1, std::iter::empty())?;
            Ok(a[0].clone())
        })
        .method("void getChars(int, int, char[], int)", |_, a| get_chars(&own(&a[0])?.units.borrow(), a))
        .method("int indexOf(String)", |_, a| Ok(Value::Int(index_of(&*chars(&a[0])?, a[1].as_str()?, 0))))
        .method("int indexOf(String, int)", |_, a| {
            Ok(Value::Int(index_of(&*chars(&a[0])?, a[1].as_str()?, a[2].to_i32())))
        })
        .method("int lastIndexOf(String)", |_, a| {
            Ok(Value::Int(last_index_of(&*chars(&a[0])?, a[1].as_str()?, i32::MAX)))
        })
        .method("int lastIndexOf(String, int)", |_, a| {
            Ok(Value::Int(last_index_of(&*chars(&a[0])?, a[1].as_str()?, a[2].to_i32())))
        })
        .method(own_type!("insert(int, def)"), |_, a| {
            let builder = own(&a[0])?;
            let len = builder.len();
            let (at, _) = unit_range(a[1].to_i32(), len as i32, len)?;
            let more = units(&Text::new(a[2].to_text()?));
            builder.splice(at, at, more.into_iter())?;
            Ok(a[0].clone())
        })
        .method("int offsetByCodePoints(int, int)", |_, a| {
            offset_by_code_points(&own(&a[0])?.units.borrow(), a[1].to_i32(), a[2].to_i32()).map(Value::Int)
        })
        .method(own_type!("replace(int, int, String)"), |_, a| {
            let builder = own(&a[0])?;
            let (from, to) = span(a, builder.len())?;
            builder.splice(from, to, units(a[3].text()?).into_iter())?;
            Ok(a[0].clone())
        })
        .method(own_type!("reverse()"), |_, a| {
            let builder = own(&a[0])?;
            // Pairs of surrogates keep their order.
            let turned: String = builder.text().chars().rev().collect();
            let len = builder.len();
            builder.splice(0, len, turned.encode_utf16())?;
            Ok(a[0].clone())
        })
        .method("void setCharAt(int, char)", |_, a| {
            let mut units = own(&a[0])?.units.borrow_mut();
            let at = unit_index(&a[1], units.len())?;
            units[at] = a[2].to_i32() as u16;
            Ok(Value::Null)
        })
        .method("void setLength(int)", |_, a| {
            let builder = own(&a[0])?;
            let (len, before) = (a[1].to_i32(), builder.len());
            let Ok(len) = usize::try_from(len) else {
                return Err(string_index(format!("String index out of range: {len}")));
            };
            if len > before {
                meter::reserve((len - before) * 2)?;
                meter::work((len - before) / 32);
                builder.splice(before, before, std::iter::repeat_n(0, len - before))?;
            } else {
                builder.splice(len, before, std::iter::empty())?;
            }
            Ok(Value::Null)
        })
        .method("String substring(int)", |_, a| {
            let units = own(&a[0])?.units.borrow();
            part(&units, a[1].to_i32(), units.len() as i32)
        })
        .method("String substring(int, int)", |_, a| {
            part(&own(&a[0])?.units.borrow(), a[1].to_i32(), a[2].to_i32())
        })
        // The two that every `CharSequence` has, without turning all of it
        // into a string.
        .method("char charAt(int)", |_, a| {
            let units = own(&a[0])?.units.borrow();
            let at = unit_index(&a[1], units.len())?;
            Ok(Value::Char(units[at]))
        })
        .method("int length()", |_, a| Ok(Value::Int(own(&a[0])?.len() as i32)))
        .method("IntStream chars()", |_, a| {
            let units = own(&a[0])?.units.borrow();
            Ok(stream::numbers(types::INT_STREAM, units.iter().map(|c| Value::Int(*c as i32)).collect()))
        });
}

fn part(units: &[u16], from: i32, to: i32) -> Result {
    let (from, to) = unit_range(from, to, units.len())?;
    Ok(super::string::from_units(&units[from..to]))
}

/// The units of a code point.
pub(crate) fn point_units(point: i32) -> Result<Vec<u16>> {
    match point {
        0..=0xFFFF => Ok(vec![point as u16]),
        0x10000..=0x10FFFF => {
            let rest = point - 0x10000;
            Ok(vec![(0xD800 + (rest >> 10)) as u16, (0xDC00 + (rest & 0x3FF)) as u16])
        }
        _ => Err(illegal_argument(format!("Not a valid Unicode code point: 0x{point:X}"))),
    }
}
