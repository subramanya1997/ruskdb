//! Bodies of requests as they were written, for endpoints that say where in
//! them a mistake is.

use ruskdb_common::{Error, Problem, Result};
use serde::de::{Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use serde_json::value::RawValue;

pub(super) const PARSE_EXCEPTION: &str = "x_content_parse_exception";

/// The body of a request.
pub(super) struct Body<'a> {
    pub text: &'a [u8],
    /// What messages call it.
    pub name: &'static str,
}

impl<'a> Body<'a> {
    /// Line and column of a part of the body, both from one.
    pub fn place(&self, part: &RawValue) -> String {
        let at = (part.get().as_ptr() as usize).saturating_sub(self.text.as_ptr() as usize);
        let before = &self.text[..at.min(self.text.len())];
        let line = before.iter().filter(|b| **b == b'\n').count() + 1;
        let start = before.iter().rposition(|b| *b == b'\n').map_or(0, |at| at + 1);
        // Characters, not bytes.
        let column = before[start..].iter().filter(|b| **b & 0xc0 != 0x80).count() + 1;
        format!("{line}:{column}")
    }

    pub fn mistake(&self, part: &RawValue, what: impl std::fmt::Display) -> Error {
        let reason = format!("[{}] [{}] {what}", self.place(part), self.name);
        Problem::bad(PARSE_EXCEPTION, reason).into()
    }

    /// A value of the wrong sort inside a field that takes a list.
    pub fn mistake_in(&self, part: &RawValue, field: &str, kind: &'static str, reason: String) -> Error {
        let what = format!("[{}] [{}] failed to parse field [{field}]", self.place(part), self.name);
        Problem::bad(PARSE_EXCEPTION, what).because(Problem::bad(kind, reason)).into()
    }

    fn malformed(&self, error: serde_json::Error) -> Error {
        let (line, column) = (error.line(), error.column());
        if error.is_eof() {
            let reason = format!("[{line}:{column}] Unexpected end of file");
            return Problem::bad("x_content_e_o_f_exception", reason).into();
        }
        let text = error.to_string();
        let text = text.split(" at line ").next().unwrap_or_default();
        Problem::bad(PARSE_EXCEPTION, format!("[{line}:{column}] {text}")).into()
    }

    /// All of it, which has to be an object.
    pub fn whole(&self) -> Result<&'a RawValue> {
        let whole: &RawValue = serde_json::from_slice(self.text).map_err(|e| self.malformed(e))?;
        match sort_of(whole) {
            "START_OBJECT" => Ok(whole),
            sort => Err(self.mistake(whole, format!("Expected START_OBJECT but was: {sort}"))),
        }
    }

    /// Hands out the members of an object in their order, each with its name,
    /// that as it was written, and its value. Stops at the first mistake.
    pub fn members(
        &self,
        object: &'a RawValue,
        mut each: impl FnMut(&str, &'a RawValue, &'a RawValue) -> Result<()>,
    ) -> Result<()> {
        let mut seen: Vec<String> = Vec::new();
        self.go_through(object, |key, value| {
            let Some(key) = key else { return Ok(()) };
            let name: String = serde_json::from_str(key.get()).map_err(|e| self.malformed(e))?;
            if seen.contains(&name) {
                let reason = format!("[{}] Duplicate field '{name}'", self.place(key));
                return Err(Problem::bad(PARSE_EXCEPTION, reason).into());
            }
            each(&name, key, value)?;
            seen.push(name);
            Ok(())
        })
    }

    /// Hands out the entries of a list, or the one there is without a list.
    pub fn entries(
        &self,
        value: &'a RawValue,
        mut each: impl FnMut(&'a RawValue) -> Result<()>,
    ) -> Result<()> {
        match sort_of(value) {
            "START_ARRAY" => self.go_through(value, |_, entry| each(entry)),
            _ => each(value),
        }
    }

    fn go_through(
        &self,
        value: &'a RawValue,
        each: impl FnMut(Option<&'a RawValue>, &'a RawValue) -> Result<()>,
    ) -> Result<()> {
        let mut mistake = None;
        let reader = Reader { each, mistake: &mut mistake };
        let done = serde_json::Deserializer::from_str(value.get()).deserialize_any(reader);
        match mistake {
            Some(mistake) => Err(mistake),
            None => done.map_err(|e| self.malformed(e)),
        }
    }

    pub fn parsed(&self, value: &RawValue) -> Result<Value> {
        // The whole body has been read once, so only what stands for a
        // character can still be wrong, such as half of a surrogate pair.
        serde_json::from_str(value.get()).map_err(|e| {
            let text = e.to_string();
            self.mistake(value, text.split(" at line ").next().unwrap_or_default())
        })
    }

    pub fn string(&self, value: &RawValue) -> Result<String> {
        Ok(match self.parsed(value)? {
            Value::String(text) => text,
            // As it was written.
            _ => value.get().to_string(),
        })
    }
}

/// What a value is, in the words of Elasticsearch's parser.
pub(super) fn sort_of(value: &RawValue) -> &'static str {
    match value.get().as_bytes().first() {
        Some(b'"') => "VALUE_STRING",
        Some(b'{') => "START_OBJECT",
        Some(b'[') => "START_ARRAY",
        Some(b't' | b'f') => "VALUE_BOOLEAN",
        Some(b'n') => "VALUE_NULL",
        _ => "VALUE_NUMBER",
    }
}

/// Hands out what is in an object or a list as parts of the text they are
/// read from, one after the other: a hostile body has a great many.
struct Reader<'m, F> {
    each: F,
    /// What `each` has stopped at.
    mistake: &'m mut Option<Error>,
}

impl<'de, F> Visitor<'de> for Reader<'_, F>
where
    F: FnMut(Option<&'de RawValue>, &'de RawValue) -> Result<()>,
{
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("an object or a list")
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut map: A) -> Result<(), A::Error> {
        while let Some((key, value)) = map.next_entry()? {
            self.hand_out(Some(key), value)?;
        }
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut list: A) -> Result<(), A::Error> {
        while let Some(value) = list.next_element()? {
            self.hand_out(None, value)?;
        }
        Ok(())
    }
}

impl<'de, F> Reader<'_, F>
where
    F: FnMut(Option<&'de RawValue>, &'de RawValue) -> Result<()>,
{
    fn hand_out<E: serde::de::Error>(
        &mut self,
        key: Option<&'de RawValue>,
        value: &'de RawValue,
    ) -> Result<(), E> {
        (self.each)(key, value).map_err(|mistake| {
            *self.mistake = Some(mistake);
            E::custom("stopped")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mistakes_are_where_they_are() {
        let text = "{\"a\": [1, \"é\",\n  {\"b\": 2, \"b\": 3}]}";
        let body = Body { text: text.as_bytes(), name: "it" };
        let mut seen = Vec::new();
        let read = body.members(body.whole().unwrap(), |name, _, value| {
            assert_eq!(name, "a");
            body.entries(value, |entry| match sort_of(entry) {
                "START_OBJECT" => body.members(entry, |name, _, _| {
                    seen.push(name.to_string());
                    Ok(())
                }),
                _ => {
                    seen.push(body.string(entry)?);
                    Ok(())
                }
            })
        });
        assert!(read.unwrap_err().to_string().contains("[2:12] Duplicate field 'b'"));
        assert_eq!(seen, ["1", "é", "b"]);
        for (text, why) in [
            ("[]", "[1:1] [it] Expected START_OBJECT but was: START_ARRAY"),
            ("{\"a\":", "[1:5] Unexpected end of file"),
            ("{} x", "[1:4] trailing characters"),
        ] {
            let error = Body { text: text.as_bytes(), name: "it" }.whole().unwrap_err().to_string();
            assert!(error.contains(why), "{error}");
        }
    }
}
