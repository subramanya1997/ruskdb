//! What goes wrong: exceptions thrown while a script runs, and the errors
//! callers see, which carry what Elasticsearch's `script_exception` does.

use ruskdb_common::{Cause, Problem};
use serde_json::json;

use crate::types::ClassId;

/// Stands for the place of instructions that Java's line table says nothing
/// about, such as those before the first one it lists.
pub(crate) const NOWHERE: u32 = u32::MAX;

/// An exception on its way up. Boxed, so that results stay two words wide.
pub(crate) type Thrown = Box<Exception>;
pub(crate) type Result<T = crate::value::Value> = std::result::Result<T, Thrown>;

#[derive(Debug, Clone)]
pub(crate) struct Exception {
    pub class: ClassId,
    pub message: Option<String>,
    /// Where in the source, once known. The innermost place wins.
    pub pos: Option<u32>,
    /// The exception this one was made from.
    pub cause: Option<Thrown>,
    pub explained: Option<Explained>,
    /// What went wrong in the script of a field that this one reads.
    pub inner: Option<Box<ScriptError>>,
}

/// The value `Debug.explain` was called with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Explained {
    /// None if scripts know no class of that name.
    pub painless_class: Option<String>,
    /// None for null.
    pub java_class: Option<String>,
    pub text: String,
}

impl Exception {
    pub fn at(mut self: Box<Self>, pos: u32) -> Thrown {
        self.pos.get_or_insert(pos);
        self
    }

    /// Wraps another exception, as `caused by`.
    pub fn because(mut self: Box<Self>, cause: &Exception) -> Thrown {
        self.cause = Some(Box::new(cause.clone()));
        self
    }
}

/// An exception of a class with a message.
#[cold]
pub(crate) fn throw(class: ClassId, message: impl Into<String>) -> Thrown {
    Box::new(Exception {
        class,
        message: Some(message.into()),
        pos: None,
        cause: None,
        explained: None,
        inner: None,
    })
}

/// An exception without a message.
#[cold]
pub(crate) fn throw_bare(class: ClassId) -> Thrown {
    Box::new(Exception { class, message: None, pos: None, cause: None, explained: None, inner: None })
}

/// What a host says when it cannot give a script what it asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    Because(String),
    /// The values come from another script, and that failed.
    Script(Box<ScriptError>),
}

impl From<String> for Refusal {
    fn from(why: String) -> Self {
        Refusal::Because(why)
    }
}

impl From<Box<ScriptError>> for Refusal {
    fn from(error: Box<ScriptError>) -> Self {
        Refusal::Script(error)
    }
}

/// For whoever asked for the values.
impl From<Refusal> for Problem {
    fn from(refusal: Refusal) -> Problem {
        match refusal {
            Refusal::Because(why) => Problem::bad("illegal_argument_exception", why),
            Refusal::Script(error) => Problem::from(error),
        }
    }
}

impl From<Refusal> for Thrown {
    #[cold]
    fn from(refusal: Refusal) -> Thrown {
        match refusal {
            Refusal::Because(why) => illegal_argument(why),
            Refusal::Script(error) => {
                let mut thrown = throw(crate::types::SCRIPT_EXCEPTION, error.reason.clone());
                thrown.inner = Some(error);
                thrown
            }
        }
    }
}

macro_rules! throws {
    ($($name:ident $class:ident;)*) => {
        $(#[cold] pub(crate) fn $name(message: impl Into<String>) -> Thrown { throw(crate::types::$class, message) })*
    };
}

throws! {
    illegal_argument ILLEGAL_ARGUMENT;
    illegal_state ILLEGAL_STATE;
    class_cast CLASS_CAST;
    null_pointer NULL_POINTER;
    arithmetic ARITHMETIC;
    index_out_of_bounds INDEX_OUT_OF_BOUNDS;
    string_index STRING_INDEX;
    array_index ARRAY_INDEX;
    number_format NUMBER_FORMAT;
    date_time DATE_TIME;
    date_time_parse DATE_TIME_PARSE;
    unsupported UNSUPPORTED;
    painless_error PAINLESS_ERROR;
}

/// A failure to compile: exception class, message and place.
#[derive(Debug, Clone)]
pub(crate) struct CompileError {
    pub class: ClassId,
    pub message: Option<String>,
    pub pos: Option<u32>,
    /// Name of the exception behind this one, where Elasticsearch gives it.
    pub inner: Option<&'static str>,
    pub inner_message: Option<String>,
}

impl CompileError {
    pub fn because(mut self: Box<Self>, inner: &'static str, message: String) -> Box<Self> {
        self.inner = Some(inner);
        self.inner_message = Some(message);
        self
    }
}

pub(crate) type Compiled<T> = std::result::Result<T, Box<CompileError>>;

#[cold]
pub(crate) fn compile_error<T>(class: ClassId, pos: u32, message: impl Into<String>) -> Compiled<T> {
    Err(Box::new(CompileError {
        class,
        message: Some(message.into()),
        pos: Some(pos),
        inner: None,
        inner_message: None,
    }))
}

/// The place an error is reported at, in characters of the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    pub offset: usize,
    pub start: usize,
    pub end: usize,
}

/// An exception as the errors of the server have it.
impl From<&Exception> for Cause {
    fn from(thrown: &Exception) -> Cause {
        Cause {
            kind: exception_name(thrown.class.name()),
            reason: thrown.message.clone(),
            cause: thrown.cause.as_deref().map(|cause| Box::new(cause.into())),
        }
    }
}

/// Why a script did not compile or did not finish.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptError {
    /// `script_exception`, but for a few things that Elasticsearch reports
    /// without saying where in the script they are.
    pub kind: &'static str,
    /// `compile error` or `runtime error`, or a full sentence where
    /// Elasticsearch reports something other than a `script_exception`.
    pub reason: String,
    pub script_stack: Vec<String>,
    pub script: String,
    pub lang: &'static str,
    pub position: Option<Position>,
    pub cause: Cause,
    pub explained: Option<Explained>,
    /// The error of another script, if that is the cause.
    pub inner: Option<Box<ScriptError>>,
}

impl ScriptError {
    /// Whether the script never ran.
    pub fn is_compile_error(&self) -> bool {
        self.reason != "runtime error"
    }

    /// The script did fine, but its result cannot be put down as JSON.
    pub(crate) fn of_result(mut self: Box<Self>) -> Box<Self> {
        self.kind = match self.cause.kind.as_str() {
            "illegal_argument_exception" => "illegal_argument_exception",
            "unsupported_operation_exception" => "unsupported_operation_exception",
            "class_cast_exception" => "class_cast_exception",
            "null_pointer_exception" => "null_pointer_exception",
            _ => return self,
        };
        self.reason = self.cause.reason.clone().unwrap_or_default();
        self.position = None;
        self
    }

    /// Whether the cause has nothing to add.
    fn is_all_there_is(&self) -> bool {
        self.cause.kind == self.kind && self.cause.reason.as_deref().unwrap_or_default() == self.reason
    }

    /// The HTTP status Elasticsearch gives it: only some of Java's
    /// exceptions are taken to be the fault of who sent the request.
    fn status(&self) -> u16 {
        match self.kind {
            "unsupported_operation_exception" | "class_cast_exception" | "null_pointer_exception" => 500,
            _ => 400,
        }
    }
}

/// As the server reports it.
impl From<Box<ScriptError>> for Problem {
    fn from(error: Box<ScriptError>) -> Problem {
        let (status, is_all) = (error.status(), error.is_all_there_is());
        let mut problem = Problem::new(status, error.kind, error.reason);
        if error.kind == "script_exception" {
            problem = problem
                .with("script_stack", error.script_stack)
                .with("script", error.script)
                .with("lang", error.lang);
        }
        if let Some(at) = error.position {
            problem =
                problem.with("position", json!({ "offset": at.offset, "start": at.start, "end": at.end }));
        }
        if let Some(explained) = error.explained {
            problem = problem.with("to_string", explained.text);
            for (name, class) in
                [("painless_class", explained.painless_class), ("java_class", explained.java_class)]
            {
                if let Some(class) = class {
                    problem = problem.with(name, class);
                }
            }
        }
        match error.inner {
            Some(inner) => problem.because(inner.into()),
            None => {
                problem.thrown = if is_all { None } else { Some(Box::new(error.cause)) };
                problem
            }
        }
    }
}

impl From<Box<ScriptError>> for ruskdb_common::Error {
    fn from(error: Box<ScriptError>) -> Self {
        Problem::from(error).into()
    }
}

impl std::fmt::Display for ScriptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.reason, self.cause.kind)?;
        if let Some(reason) = &self.cause.reason {
            write!(f, ": {reason}")?;
        }
        if let Some(at) = self.position {
            write!(f, " (at character {})", at.offset)?;
        }
        Ok(())
    }
}

impl std::error::Error for ScriptError {}

/// `java.lang.IllegalArgumentException` as `illegal_argument_exception`.
pub(crate) fn exception_name(class: &str) -> String {
    let simple = class.rsplit(['.', '$']).next().unwrap_or(class);
    let simple = simple.strip_prefix("Elasticsearch").unwrap_or(simple);
    let mut out = String::with_capacity(simple.len() + 4);
    for (i, c) in simple.chars().enumerate() {
        if c.is_ascii_uppercase() && i > 0 {
            out.push('_');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

/// Points at a character of the line above it.
pub(crate) fn pointer(at: usize) -> String {
    format!("{}^---- HERE", " ".repeat(at))
}

/// Turns places in a source into the excerpts Elasticsearch shows.
pub(crate) struct Excerpts<'a> {
    pub source: &'a str,
    /// Where statements begin, in order.
    pub statements: &'a [u32],
}

impl Excerpts<'_> {
    /// Up to 25 characters on either side.
    pub fn around(&self, byte: u32) -> (Position, Vec<String>) {
        let units: Vec<u16> = self.source.encode_utf16().collect();
        let offset = self.unit_offset(byte);
        let (start, end) = (offset.saturating_sub(25), (offset + 25).min(units.len()));
        let mut text = String::from_utf16_lossy(&units[start..end]);
        let mut pointer = offset - start;
        if start > 0 {
            text.insert_str(0, "... ");
            pointer += 4;
        }
        if end < units.len() {
            text.push_str(" ...");
        }
        (Position { offset, start, end }, vec![text, self::pointer(pointer)])
    }

    /// The statement a place is in.
    pub fn statement(&self, byte: u32) -> (Position, Vec<String>) {
        let units: Vec<u16> = self.source.encode_utf16().collect();
        let offset = self.unit_offset(byte);
        let after = self.statements.partition_point(|&s| s <= byte);
        let start = if after == 0 { 0 } else { self.unit_offset(self.statements[after - 1]) };
        let end = self.statements.get(after).map_or(units.len(), |&next| self.unit_offset(next));
        let text = String::from_utf16_lossy(&units[start..end]);
        (Position { offset, start, end }, vec![text, pointer(offset - start)])
    }

    /// Places are kept as bytes and reported in UTF-16 units, as Java counts.
    fn unit_offset(&self, byte: u32) -> usize {
        let before = self.source.char_indices().take_while(|(at, _)| *at < byte as usize);
        before.map(|(_, c)| c.len_utf16()).sum()
    }
}
