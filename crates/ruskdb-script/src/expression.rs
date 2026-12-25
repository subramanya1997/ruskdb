//! Lucene expressions: one formula over numbers, such as
//! `_score * ln(2 + doc['n'].value)`. Everything is a double, and nothing
//! can go wrong once the names in it are known.

use crate::context::Context;
use crate::docs::{DocField, FieldKind};
use crate::elastic::GeoPoint;
use crate::error::{CompileError, Compiled, Explained, NOWHERE, Result, Thrown, illegal_argument, throw};
use crate::ir::{Block, Function, Program, Uses};
use crate::time::Field;
use crate::time::Temporal;
use crate::time::calendar::Instant;
use crate::time::zone::Zone;
use crate::types::{self, ty};
use crate::vm::Vm;

#[derive(Debug)]
pub(crate) enum Formula {
    Number(f64),
    Score,
    Value,
    Named(Box<Named>),
    F1(fn(f64) -> f64, Box<Formula>),
    F2(fn(f64, f64) -> f64, Box<[Formula; 2]>),
    Haversin(Box<[Formula; 4]>),
    And(Box<[Formula; 2]>),
    Or(Box<[Formula; 2]>),
    Choice(Box<[Formula; 3]>),
}

/// A name, with its text for errors.
#[derive(Debug)]
pub(crate) struct Named {
    text: String,
    what: What,
}

#[derive(Debug)]
enum What {
    /// A parameter, by its number in the program.
    Param(u32),
    /// A field, by its number in the program, and what is asked of it.
    Doc(u32, Read),
    /// Stands for nothing, which only shows when it is looked up.
    Unknown(String),
    /// More than one member after another, or two brackets.
    Mistake(&'static str),
}

#[derive(Debug)]
pub(crate) enum Read {
    Member(Member),
    /// `doc['date'].date.year` and `doc['date'].getYear()`
    Date(Part, &'static str),
    /// A member there is not: its name, and whether it was called.
    Unknown {
        name: String,
        called: bool,
        of_date: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Member {
    Value,
    Empty,
    Length,
    Min,
    Max,
    Avg,
    Median,
    Sum,
    Lat,
    Lon,
}

/// A field of a date, or something made of one.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Part {
    Field(Field),
    /// Months from zero, as `getMonth()` has them.
    MonthFromZero,
    Century,
    YearOfCentury,
}

type Two = fn(f64, f64) -> f64;

/// Bit operations work on whole numbers.
fn bits(a: f64, b: f64, run: fn(i64, i64) -> i64) -> f64 {
    run(a as i64, b as i64) as f64
}

fn truth(v: f64) -> bool {
    v != 0.0 && !v.is_nan()
}

fn flag(v: bool) -> f64 {
    f64::from(v)
}

/// Operators with two sides, the loosest first. In a level, longer ones come
/// before those they begin with.
type Level = &'static [(&'static str, Two)];

const LEVELS: [Level; 8] = [
    &[("|", |a, b| bits(a, b, |a, b| a | b))],
    &[("^", |a, b| bits(a, b, |a, b| a ^ b))],
    &[("&", |a, b| bits(a, b, |a, b| a & b))],
    &[("==", |a, b| flag(a == b)), ("!=", |a, b| flag(a != b))],
    &[
        ("<=", |a, b| flag(a <= b)),
        (">=", |a, b| flag(a >= b)),
        ("<", |a, b| flag(a < b)),
        (">", |a, b| flag(a > b)),
    ],
    &[
        ("<<", |a, b| bits(a, b, |a, b| a.wrapping_shl(b as u32))),
        (">>>", |a, b| bits(a, b, |a, b| (a as u64).wrapping_shr(b as u32) as i64)),
        (">>", |a, b| bits(a, b, |a, b| a.wrapping_shr(b as u32))),
    ],
    &[("+", |a, b| a + b), ("-", |a, b| a - b)],
    &[("*", |a, b| a * b), ("/", |a, b| a / b), ("%", |a, b| a % b)],
];

type One = fn(f64) -> f64;

const F1: [(&str, One); 19] = [
    ("abs", f64::abs),
    ("acos", f64::acos),
    ("acosh", f64::acosh),
    ("asin", f64::asin),
    ("asinh", f64::asinh),
    ("atan", f64::atan),
    ("atanh", f64::atanh),
    ("ceil", f64::ceil),
    ("cos", f64::cos),
    ("cosh", f64::cosh),
    ("exp", f64::exp),
    ("floor", f64::floor),
    ("ln", f64::ln),
    ("log10", f64::log10),
    ("sin", f64::sin),
    ("sinh", f64::sinh),
    ("sqrt", f64::sqrt),
    ("tan", f64::tan),
    ("tanh", f64::tanh),
];

/// Java's `Math.max` gives NaN if either is.
fn largest(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() { f64::NAN } else { a.max(b) }
}

fn smallest(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() { f64::NAN } else { a.min(b) }
}

const F2: [(&str, Two); 5] = [
    ("atan2", f64::atan2),
    ("logn", |base, v| v.ln() / base.ln()),
    ("max", largest),
    ("min", smallest),
    ("pow", f64::powf),
];

const DATE_PARTS: [(&str, Part); 18] = [
    ("centuryOfEra", Part::Century),
    ("dayOfMonth", Part::Field(Field::DayOfMonth)),
    ("dayOfWeek", Part::Field(Field::DayOfWeek)),
    ("dayOfYear", Part::Field(Field::DayOfYear)),
    ("era", Part::Field(Field::Era)),
    ("hourOfDay", Part::Field(Field::HourOfDay)),
    ("millisOfDay", Part::Field(Field::MilliOfDay)),
    ("millisOfSecond", Part::Field(Field::MilliOfSecond)),
    ("minuteOfDay", Part::Field(Field::MinuteOfDay)),
    ("minuteOfHour", Part::Field(Field::MinuteOfHour)),
    ("monthOfYear", Part::Field(Field::MonthOfYear)),
    ("secondOfDay", Part::Field(Field::SecondOfDay)),
    ("secondOfMinute", Part::Field(Field::SecondOfMinute)),
    ("weekOfWeekyear", Part::Field(Field::WeekOfWeekBasedYear)),
    ("weekyear", Part::Field(Field::WeekBasedYear)),
    ("year", Part::Field(Field::Year)),
    ("yearOfCentury", Part::YearOfCentury),
    ("yearOfEra", Part::Field(Field::YearOfEra)),
];

const DATE_METHODS: [(&str, Part); 6] = [
    ("getYear", Part::Field(Field::Year)),
    ("getMonth", Part::MonthFromZero),
    ("getDayOfMonth", Part::Field(Field::DayOfMonth)),
    ("getHourOfDay", Part::Field(Field::HourOfDay)),
    ("getMinutes", Part::Field(Field::MinuteOfHour)),
    ("getSeconds", Part::Field(Field::SecondOfMinute)),
];

const VARIABLES: [(&str, Member); 5] = [
    ("value", Member::Value),
    ("empty", Member::Empty),
    ("length", Member::Length),
    ("lat", Member::Lat),
    ("lon", Member::Lon),
];

const METHODS: [(&str, Member); 8] = [
    ("min", Member::Min),
    ("max", Member::Max),
    ("avg", Member::Avg),
    ("median", Member::Median),
    ("sum", Member::Sum),
    ("count", Member::Length),
    ("getLat", Member::Lat),
    ("getLon", Member::Lon),
];

// Running.

impl Formula {
    pub fn run(&self, vm: &mut Vm) -> Result<f64> {
        Ok(match self {
            Formula::Number(v) => *v,
            Formula::Score => vm.globals.score,
            Formula::Value => vm.globals.value.to_f64(),
            Formula::Named(name) => name.value(vm)?,
            Formula::F1(run, of) => run(of.run(vm)?),
            Formula::F2(run, of) => {
                let a = of[0].run(vm)?;
                run(a, of[1].run(vm)?)
            }
            Formula::Haversin(of) => {
                let [a, b, c, d] = [of[0].run(vm)?, of[1].run(vm)?, of[2].run(vm)?, of[3].run(vm)?];
                GeoPoint { lat: c, lon: d }.arc_distance(GeoPoint { lat: a, lon: b }) / 1000.0
            }
            Formula::And(of) => flag(truth(of[0].run(vm)?) && truth(of[1].run(vm)?)),
            Formula::Or(of) => flag(truth(of[0].run(vm)?) || truth(of[1].run(vm)?)),
            Formula::Choice(of) => {
                let taken = if truth(of[0].run(vm)?) { &of[1] } else { &of[2] };
                taken.run(vm)?
            }
        })
    }

    /// Looks up every name, also in branches that are not taken. Lucene does
    /// so before it reads the first document.
    pub fn link(&self, vm: &mut Vm) -> Result<()> {
        match self {
            Formula::Number(_) | Formula::Score | Formula::Value => Ok(()),
            Formula::Named(name) => name.value(vm).map(|_| ()),
            Formula::F1(_, of) => of.link(vm),
            Formula::F2(_, of) | Formula::And(of) | Formula::Or(of) => {
                of.iter().try_for_each(|one| one.link(vm))
            }
            Formula::Choice(of) => of.iter().try_for_each(|one| one.link(vm)),
            Formula::Haversin(of) => of.iter().try_for_each(|one| one.link(vm)),
        }
    }
}

impl Named {
    #[inline]
    fn value(&self, vm: &mut Vm) -> Result<f64> {
        match &self.what {
            What::Param(at) if vm.globals.constants[*at as usize].is_number() => {
                Ok(vm.globals.constants[*at as usize].to_f64())
            }
            What::Doc(field, read) => match vm.docs.linked(*field).and_then(|field| read.of(field)) {
                Ok(value) => Ok(value),
                Err(thrown) => Err(self.explained(thrown)),
            },
            _ => Err(self.explained(self.mistake(vm))),
        }
    }

    #[cold]
    fn mistake(&self, vm: &Vm) -> Thrown {
        let parse = |message: String| throw(types::PARSE_EXCEPTION, message);
        match &self.what {
            What::Param(at) => {
                let name = &vm.program.params[*at as usize];
                match vm.globals.constants[*at as usize].is_null() {
                    true => parse(format!("Unknown variable [{name}]")),
                    false => parse(format!("Parameter [{name}] must be a numeric type")),
                }
            }
            What::Unknown(name) if name == "doc" => {
                parse("Variable 'doc' must be used with a specific field like: doc['myfield']".to_string())
                    .at(3)
            }
            What::Unknown(name) => parse(format!("Unknown variable [{name}]")),
            What::Mistake(why) => illegal_argument(why.replace("{}", &self.text)),
            What::Doc(..) => illegal_argument("unreachable"),
        }
    }

    /// Lucene's errors show the name, not the formula around it.
    #[cold]
    fn explained(&self, mut thrown: Thrown) -> Thrown {
        let text = self.text.clone();
        thrown.explained = Some(Explained { painless_class: None, java_class: None, text });
        thrown.at(0)
    }
}

/// What Lucene can read of a field.
#[derive(Clone, Copy, PartialEq)]
enum Family {
    Numeric,
    Date,
    Geo,
}

fn family(field: &DocField) -> Result<Family> {
    let name = &field.name;
    match field.kind {
        None => {
            Err(throw(types::PARSE_EXCEPTION, format!("Field [{name}] does not exist in mappings")).at(5))
        }
        Some(FieldKind::Date | FieldKind::DateNanos) => Ok(Family::Date),
        Some(FieldKind::GeoPoint) => Ok(Family::Geo),
        Some(
            FieldKind::Keyword
            | FieldKind::Ip
            | FieldKind::Binary
            | FieldKind::DenseVector
            | FieldKind::ByteVector
            | FieldKind::BitVector,
        ) => {
            let message = format!("Field [{name}] must be numeric, date, or geopoint");
            Err(throw(types::PARSE_EXCEPTION, message).at(5))
        }
        Some(_) => Ok(Family::Numeric),
    }
}

impl Read {
    fn of(&self, field: &DocField) -> Result<f64> {
        let family = family(field)?;
        Ok(match self {
            Read::Member(member) => {
                let only_geo = matches!(member, Member::Lat | Member::Lon);
                let fits = *member == Member::Empty || only_geo == (family == Family::Geo);
                match member.of(field) {
                    Some(v) if fits => v,
                    _ => return Err(self.missing(family, field)),
                }
            }
            Read::Date(part, _) if family == Family::Date => {
                match field.with_numbers(|numbers| numbers.first()) {
                    Some(millis) => part.of(millis as i64)?,
                    None => 0.0,
                }
            }
            _ => return Err(self.missing(family, field)),
        })
    }

    #[cold]
    fn missing(&self, family: Family, field: &DocField) -> Thrown {
        let (name, called, of_date) = match self {
            Read::Member(member) => {
                let method = METHODS.iter().find(|(_, m)| m == member);
                let variable = VARIABLES.iter().find(|(_, m)| m == member);
                (variable.or(method).map_or("", |(name, _)| name), variable.is_none(), false)
            }
            Read::Date(_, name) => (*name, name.starts_with("get"), false),
            Read::Unknown { name, called, of_date } => (name.as_str(), *called, *of_date),
        };
        let kind = match (family, of_date) {
            (Family::Numeric, _) => "numeric field",
            (Family::Date, false) => "date field",
            (Family::Date, true) => "date object on field",
            (Family::Geo, _) => "geo field",
        };
        let what = if called { "method" } else { "variable" };
        illegal_argument(format!("Member {what} [{name}] does not exist for {kind} [{}].", field.name))
    }
}

impl Member {
    fn of(self, field: &DocField) -> Option<f64> {
        if let Member::Lat | Member::Lon = self {
            let (lat, lon) = field.point(0).unwrap_or_default();
            return Some(if self == Member::Lat { lat } else { lon });
        }
        if field.kind == Some(FieldKind::GeoPoint) && self == Member::Empty {
            // Elasticsearch has these two the wrong way round, and so do we.
            return Some(flag(field.len() > 0));
        }
        Some(field.with_numbers(|numbers| {
            let len = numbers.len();
            // Values are sorted, so the ends are the smallest and largest.
            let at = |place: usize| numbers.at(place).unwrap_or(0.0);
            let sum = || (0..len).map(at).sum::<f64>();
            match self {
                Member::Value | Member::Min => at(0),
                Member::Max => at(len.saturating_sub(1)),
                Member::Empty => flag(len == 0),
                Member::Length => len as f64,
                Member::Sum => sum(),
                Member::Avg => sum() / len.max(1) as f64,
                Member::Median if len > 0 && len % 2 == 0 => (at(len / 2 - 1) + at(len / 2)) / 2.0,
                Member::Median => at(len / 2),
                Member::Lat | Member::Lon => 0.0,
            }
        }))
    }
}

impl Part {
    fn of(self, millis: i64) -> Result<f64> {
        let at = Temporal::at_zone(Instant::from_millis(millis), Zone::UTC)?;
        Ok(match self {
            Part::Field(field) => at.get(field)?,
            Part::MonthFromZero => at.get(Field::MonthOfYear)? - 1,
            Part::Century => at.get(Field::YearOfEra)? / 100,
            Part::YearOfCentury => at.get(Field::YearOfEra)? % 100,
        } as f64)
    }
}

// Reading the source.

/// The contexts Elasticsearch knows expressions in.
pub(crate) fn runs_in(context: Context) -> bool {
    use Context::*;
    matches!(
        context,
        Score | Filter | Field | NumberSort | TermsSet | Aggs | BucketAggregation | AggregationSelector
    )
}

pub(crate) fn compile(source: &str, context: Context) -> Compiled<Program> {
    let mut reader = Reader {
        source,
        at: 0,
        depth: 0,
        context,
        fields: Vec::new(),
        params: Vec::new(),
        uses: Uses::default(),
    };
    let formula = reader.choice()?;
    reader.skip();
    if reader.at < source.len() {
        return reader.unexpected("<EOF>");
    }
    let body = Block { statements: Box::default(), cost: 0 };
    let main = Function { params: Box::default(), returns: ty::DOUBLE, slots: 0, body, depth: 1 };
    Ok(Program {
        context,
        formula: Some(formula),
        main,
        functions: Vec::new(),
        strings: Vec::new(),
        ready: Vec::new(),
        fields: reader.fields.into_iter().map(|name| (name, NOWHERE)).collect(),
        params: reader.params,
        sites: 0,
        statements: Vec::new(),
        uses: reader.uses,
        puts_source: false,
        puts_lookups: false,
    })
}

/// Formulas inside each other. Far more than anyone writes, and few enough
/// for the stack of any thread.
const DEEP: u32 = 200;

struct Reader<'a> {
    source: &'a str,
    at: usize,
    depth: u32,
    context: Context,
    fields: Vec<Box<str>>,
    params: Vec<Box<str>>,
    uses: Uses,
}

fn number(names: &mut Vec<Box<str>>, name: &str) -> u32 {
    let known = names.iter().position(|known| &**known == name);
    known.unwrap_or_else(|| {
        names.push(name.into());
        names.len() - 1
    }) as u32
}

impl<'a> Reader<'a> {
    fn rest(&self) -> &'a str {
        &self.source[self.at..]
    }

    fn skip(&mut self) {
        self.at = self.source.len() - self.rest().trim_start().len();
    }

    fn accept(&mut self, token: &str) -> bool {
        self.skip();
        let found = self.rest().starts_with(token);
        if found {
            self.at += token.len();
        }
        found
    }

    fn expect(&mut self, token: &str, name: &str) -> Compiled<()> {
        if self.accept(token) { Ok(()) } else { self.unexpected(name) }
    }

    // What goes wrong.

    fn fail<T>(&self, at: usize, message: String, inner: Option<&'static str>) -> Compiled<T> {
        let pos = Some(at as u32);
        let class = types::PARSE_EXCEPTION;
        Err(Box::new(CompileError { class, message: Some(message), pos, inner, inner_message: None }))
    }

    fn place(&self, at: usize) -> String {
        let before = &self.source[..at];
        let line = before.matches('\n').count() + 1;
        let start = before.rfind('\n').map_or(0, |at| at + 1);
        format!("on line ({line}) position ({})", before[start..].encode_utf16().count())
    }

    /// The token that comes next, if there is one.
    fn next_token(&self) -> Option<&'a str> {
        let rest = self.rest();
        let first = rest.chars().next()?;
        let word = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
        let end = if first == '.' {
            let digits = rest[1..].bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 {
                return None;
            }
            digits + 1
        } else if first.is_ascii_digit() {
            rest.find(|c: char| !c.is_ascii_digit() && c != '.').unwrap_or(rest.len())
        } else if word(first) {
            rest.find(|c| !word(c)).unwrap_or(rest.len())
        } else {
            let two = ["<<", ">>", "<=", ">=", "==", "!=", "&&", "||"];
            if !"()+-*/%&|^~!<>?:,=".contains(first) || (first == '=' && !rest.starts_with("==")) {
                return None;
            }
            if two.iter().any(|two| rest.starts_with(two)) { 2 } else { 1 }
        };
        Some(&rest[..end])
    }

    fn no_token<T>(&self) -> Compiled<T> {
        let shown: String = match self.rest().chars().next() {
            // The lexer gives up only after the character behind this one.
            Some('=' | '.') => self.rest().chars().take(2).collect(),
            other => other.into_iter().collect(),
        };
        let message = format!("unexpected character '{shown}' {}", self.place(self.at));
        self.fail(self.at, message, Some("lexer_no_viable_alt_exception"))
    }

    fn unexpected<T>(&mut self, wanted: &str) -> Compiled<T> {
        self.skip();
        let token = if self.rest().is_empty() { Some("<EOF>") } else { self.next_token() };
        let Some(token) = token else { return self.no_token() };
        let message =
            format!("unexpected token '{token}' {} was expecting one of {wanted}", self.place(self.at));
        self.fail(self.at, message, None)
    }

    fn no_value<T>(&mut self) -> Compiled<T> {
        let inner = Some("no_viable_alt_exception");
        if self.rest().is_empty() {
            return self.fail(self.source.len(), "unexpected end of expression".to_string(), inner);
        }
        let Some(token) = self.next_token() else { return self.no_token() };
        let message = format!("invalid sequence of tokens near '{token}' {}", self.place(self.at));
        self.fail(self.at, message, inner)
    }

    // The grammar, from the loosest to the tightest.

    fn choice(&mut self) -> Compiled<Formula> {
        self.depth += 1;
        if self.depth > DEEP {
            return Err(Box::new(CompileError {
                class: types::STACK_OVERFLOW,
                message: None,
                pos: Some(self.at as u32),
                inner: None,
                inner_message: None,
            }));
        }
        let test = self.or()?;
        let formula = if self.accept("?") {
            let yes = self.choice()?;
            self.expect(":", "COLON")?;
            Formula::Choice(Box::new([test, yes, self.choice()?]))
        } else {
            test
        };
        self.depth -= 1;
        Ok(formula)
    }

    fn or(&mut self) -> Compiled<Formula> {
        let mut left = self.and()?;
        while self.accept("||") {
            left = self.joined(left, Self::and, Formula::Or)?;
        }
        Ok(left)
    }

    fn and(&mut self) -> Compiled<Formula> {
        let mut left = self.binary(0)?;
        while self.accept("&&") {
            left = self.joined(left, |reader| reader.binary(0), Formula::And)?;
        }
        Ok(left)
    }

    /// Long chains nest to the left, so each link counts as a level.
    fn joined(
        &mut self,
        left: Formula,
        right: fn(&mut Self) -> Compiled<Formula>,
        make: fn(Box<[Formula; 2]>) -> Formula,
    ) -> Compiled<Formula> {
        Ok(make(Box::new([left, right(self)?])))
    }

    fn binary(&mut self, level: usize) -> Compiled<Formula> {
        let Some(operators) = LEVELS.get(level) else { return self.unary() };
        let mut left = self.binary(level + 1)?;
        while let Some(run) = self.operator(operators) {
            left = Formula::F2(run, Box::new([left, self.binary(level + 1)?]));
        }
        Ok(left)
    }

    fn operator(&mut self, of: &[(&str, Two)]) -> Option<Two> {
        self.skip();
        let rest = self.rest();
        // `&` is not the beginning of `&&`, nor `<` that of `<<`.
        let other = ["&&", "||", "<<", ">>"].iter().find(|two| rest.starts_with(**two));
        let found =
            of.iter().find(|(token, _)| rest.starts_with(token) && (token.len() > 1 || other.is_none()));
        let (token, run) = found?;
        self.at += token.len();
        Some(*run)
    }

    fn unary(&mut self) -> Compiled<Formula> {
        self.skip();
        let run: fn(f64) -> f64 = match self.rest().bytes().next() {
            Some(b'-') => |v| -v,
            Some(b'+') => |v| v,
            Some(b'!') if !self.rest().starts_with("!=") => |v| flag(!truth(v)),
            Some(b'~') => |v| !(v as i64) as f64,
            _ => return self.primary(),
        };
        self.at += 1;
        self.depth += 1;
        if self.depth > DEEP {
            return self.choice();
        }
        let of = self.unary()?;
        self.depth -= 1;
        Ok(match of {
            Formula::Number(v) => Formula::Number(run(v)),
            of => Formula::F1(run, Box::new(of)),
        })
    }

    fn primary(&mut self) -> Compiled<Formula> {
        self.skip();
        let start = self.at;
        if self.accept("(") {
            let inner = self.choice()?;
            self.expect(")", "RP")?;
            return Ok(inner);
        }
        let first = self.rest().chars().next().unwrap_or(' ');
        let second = self.rest().chars().nth(1).unwrap_or(' ');
        if first.is_ascii_digit() || (first == '.' && second.is_ascii_digit()) {
            return Ok(Formula::Number(self.number()));
        }
        let Some(name) = self.word() else { return self.no_value() };
        if name != "doc" && self.accept("(") {
            return self.function(name, start);
        }
        if name == "doc" {
            return self.doc(start);
        }
        // Lucene takes the whole path for a name, but only its start is ever
        // looked up.
        let path = self.path();
        let what = match name {
            "_score" if !path && self.context.variables().iter().any(|v| v.name == "_score") => {
                self.uses.score = true;
                return Ok(Formula::Score);
            }
            "_value" if !path && self.context == Context::Aggs => return Ok(Formula::Value),
            _ if path || matches!(name, "_score" | "_value") => What::Unknown(name.to_string()),
            _ => What::Param(number(&mut self.params, name)),
        };
        Ok(self.named(start, what))
    }

    fn named(&self, start: usize, what: What) -> Formula {
        let text = self.source[start..self.at].trim_end().to_string();
        Formula::Named(Box::new(Named { text, what }))
    }

    /// Goes past `.name`s, and tells whether there were any.
    fn path(&mut self) -> bool {
        let mut any = false;
        while self.rest().starts_with('.') && self.word_at(1).is_some() {
            self.at += 1;
            self.word();
            any = true;
        }
        any
    }

    fn word_at(&self, ahead: usize) -> Option<&'a str> {
        let rest = &self.rest()[ahead..];
        let end =
            rest.find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '$').unwrap_or(rest.len());
        let word = &rest[..end];
        (!word.is_empty() && !word.starts_with(|c: char| c.is_ascii_digit())).then_some(word)
    }

    fn word(&mut self) -> Option<&'a str> {
        let word = self.word_at(0)?;
        self.at += word.len();
        Some(word)
    }

    fn number(&mut self) -> f64 {
        let rest = self.rest();
        let whole = |digits: &str, radix: u32| {
            digits.chars().fold(0.0, |v, c| v * radix as f64 + c.to_digit(radix).unwrap_or(0) as f64)
        };
        if let Some(digits) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
            let end = digits.find(|c: char| !c.is_ascii_hexdigit()).unwrap_or(digits.len());
            if end > 0 {
                self.at += 2 + end;
                return whole(&digits[..end], 16);
            }
        }
        let digits = |from: usize| rest[from..].bytes().take_while(u8::is_ascii_digit).count();
        let mut end = digits(0);
        if end > 1 && rest.starts_with('0') && !rest[end..].starts_with(['.', 'e', 'E']) {
            // Octal, up to the first digit that is not.
            let octal = 1 + rest[1..].bytes().take_while(|b| (b'0'..=b'7').contains(b)).count();
            if octal == end {
                self.at += end;
                return whole(&rest[..end], 8);
            }
            end = 1;
        }
        if rest[end..].starts_with('.') {
            end += 1 + digits(end + 1);
        }
        if rest[end..].starts_with(['e', 'E']) {
            let sign = usize::from(rest[end + 1..].starts_with(['+', '-']));
            let exponent = digits(end + 1 + sign);
            if exponent > 0 {
                end += 1 + sign + exponent;
            }
        }
        self.at += end;
        rest[..end].parse().unwrap_or(f64::NAN)
    }

    fn function(&mut self, name: &str, start: usize) -> Compiled<Formula> {
        let mut args = Vec::new();
        if !self.accept(")") {
            loop {
                args.push(self.choice()?);
                if !self.accept(",") {
                    break;
                }
            }
            self.expect(")", "RP")?;
        }
        let text = &self.source[start..self.at];
        let wanted = if F1.iter().any(|(known, _)| *known == name) {
            1
        } else if F2.iter().any(|(known, _)| *known == name) {
            2
        } else if name == "haversin" {
            4
        } else {
            let message = format!("Invalid expression '{text}': Unrecognized function call ({name}).");
            return self.fail(start, message, None);
        };
        let found = args.len();
        let mut args = args.into_iter();
        let formula = match (found == wanted, args.next(), args.next(), args.next(), args.next()) {
            (true, Some(a), None, ..) => {
                F1.iter().find(|(known, _)| *known == name).map(|(_, run)| Formula::F1(*run, Box::new(a)))
            }
            (true, Some(a), Some(b), None, _) => F2
                .iter()
                .find(|(known, _)| *known == name)
                .map(|(_, run)| Formula::F2(*run, Box::new([a, b]))),
            (true, Some(a), Some(b), Some(c), Some(d)) => Some(Formula::Haversin(Box::new([a, b, c, d]))),
            _ => None,
        };
        match formula {
            Some(formula) => Ok(formula),
            None => {
                let message = format!(
                    "Invalid expression '{text}': Expected ({wanted}) arguments for function call ({name}), \
                     but found ({found})."
                );
                self.fail(start, message, None)
            }
        }
    }

    /// `doc['name']` and what follows it, which Lucene reads as one name
    /// without spaces.
    fn doc(&mut self, start: usize) -> Compiled<Formula> {
        if !self.rest().starts_with('[') {
            self.path();
            return Ok(self.named(start, What::Unknown("doc".to_string())));
        }
        let Some(name) = self.bracket() else { return self.no_token() };
        let field = number(&mut self.fields, &name);
        self.uses.doc = true;
        if self.bracket().is_some() {
            let why = "Only member variables or member methods may be accessed on a field when not accessing the \
                       field directly";
            return Ok(self.named(start, What::Mistake(why)));
        }
        let read = self.member()?;
        if self.path() {
            let why = "Variable [{}] does not follow an allowed format of either doc['field'] or \
                       doc['field'].method()";
            return Ok(self.named(start, What::Mistake(why)));
        }
        Ok(self.named(start, What::Doc(field, read)))
    }

    /// `['name']`
    fn bracket(&mut self) -> Option<String> {
        let rest = self.rest().strip_prefix('[')?;
        let quote = rest.chars().next().filter(|c| matches!(c, '\'' | '"'))?;
        let inner = &rest[1..];
        let mut escaped = false;
        let end = inner.find(|c| {
            let ends = c == quote && !escaped;
            escaped = c == '\\' && !escaped;
            ends
        })?;
        if !inner[end + 1..].starts_with(']') {
            return None;
        }
        self.at += end + 4;
        Some(inner[..end].replace("\\'", "'").replace("\\\"", "\""))
    }

    /// `.value`, `.min()`, `.date.year`, or nothing.
    fn member(&mut self) -> Compiled<Read> {
        if !self.rest().starts_with('.') || self.word_at(1).is_none() {
            return Ok(Read::Member(Member::Value));
        }
        self.at += 1;
        let member = self.word().unwrap_or_default();
        if self.rest().starts_with("()") {
            self.at += 2;
            let part = DATE_METHODS.iter().find(|(known, _)| *known == member);
            let method = METHODS.iter().find(|(known, _)| *known == member);
            return Ok(match (part, method) {
                (Some((name, part)), _) => Read::Date(*part, name),
                (_, Some((_, method))) => Read::Member(*method),
                _ => Read::Unknown { name: member.to_string(), called: true, of_date: false },
            });
        }
        if member == "date" && self.rest().starts_with('.') && self.word_at(1).is_some() {
            self.at += 1;
            let part = self.word().unwrap_or_default();
            return Ok(match DATE_PARTS.iter().find(|(known, _)| *known == part) {
                Some((name, part)) => Read::Date(*part, name),
                None => Read::Unknown { name: part.to_string(), called: false, of_date: true },
            });
        }
        Ok(match VARIABLES.iter().find(|(known, _)| *known == member) {
            Some((_, member)) => Read::Member(*member),
            None => Read::Unknown { name: member.to_string(), called: false, of_date: false },
        })
    }
}
