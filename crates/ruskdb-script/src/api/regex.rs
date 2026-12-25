//! `Pattern` and `Matcher`.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use super::string::chars;
use super::{Builder, stream};
use crate::error::{Result, illegal_argument, illegal_state, index_out_of_bounds, null_pointer, throw_bare};
use crate::function::Lambda;
use crate::meter::{self};
use crate::ops::wrong_class;
use crate::regexes::{Pattern, PatternObject};
use crate::text::Out;
use crate::types::{self, ClassId, ty};
use crate::value::{Object, Text, Value};
use crate::vm::Vm;

pub(crate) fn pattern(value: &Value) -> Result<&Arc<Pattern>> {
    match value.as_obj::<PatternObject>() {
        Some(PatternObject(pattern)) => Ok(pattern),
        None if value.is_null() => Err(null_pointer("a pattern is null")),
        None => Err(wrong_class(value, ty::class(types::PATTERN))),
    }
}

/// Matching takes time with the length of the text and the size of the
/// pattern, whatever they are.
fn charge(text: &str, pattern: &Pattern) {
    meter::work(text.len() * (4 + pattern.source.len()) / 128);
}

/// Where the groups of a match are, in bytes. The first is the whole match.
type Groups = Vec<Option<(usize, usize)>>;

struct State {
    pattern: Arc<Pattern>,
    /// The part of the text that is searched, in bytes.
    region: (usize, usize),
    found: Option<Groups>,
    /// Where the next search begins; past the end once there is nothing left.
    next: usize,
}

pub(crate) struct Matcher {
    text: Rc<Text>,
    state: RefCell<State>,
}

impl Object for Matcher {
    fn class(&self) -> ClassId {
        types::MATCHER
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        let state = self.state.borrow();
        let last = state
            .found
            .as_ref()
            .and_then(|groups| groups[0])
            .map_or("", |(from, to)| &self.text.as_str()[from..to]);
        out.push(&format!(
            "java.util.regex.Matcher[pattern={} region={},{} lastmatch={last}]",
            state.pattern.source,
            self.text.unit_of(state.region.0),
            self.text.unit_of(state.region.1)
        ))
    }
}

impl Matcher {
    fn new(pattern: Arc<Pattern>, text: Rc<Text>) -> Matcher {
        let region = (0, text.as_str().len());
        let state = State { pattern, region, found: None, next: 0 };
        Matcher { text, state: RefCell::new(state) }
    }

    fn matches(&self) -> bool {
        let mut state = self.state.borrow_mut();
        let (from, to) = state.region;
        let part = &self.text.as_str()[from..to];
        charge(part, &state.pattern);
        let found = state.pattern.whole().captures(part).map(|c| groups(&c, from));
        state.next = found.as_ref().map_or(from, |groups| after(groups, self.text.as_str()));
        state.found = found;
        state.found.is_some()
    }

    fn find(&self) -> bool {
        let mut state = self.state.borrow_mut();
        let (from, to) = state.region;
        state.found = None;
        if state.next > to {
            return false;
        }
        let part = &self.text.as_str()[from..to];
        charge(&self.text.as_str()[state.next..to], &state.pattern);
        let found = state.pattern.regex().captures_at(part, state.next - from).map(|c| groups(&c, from));
        state.next = found.as_ref().map_or(usize::MAX, |groups| after(groups, self.text.as_str()));
        state.found = found;
        state.found.is_some()
    }

    fn looking_at(&self) -> bool {
        let start = {
            let mut state = self.state.borrow_mut();
            state.next = state.region.0;
            state.next
        };
        // The first match is one at the start, if there is any.
        let found = self.find();
        let mut state = self.state.borrow_mut();
        if state.found.as_ref().and_then(|groups| groups[0]).is_none_or(|(from, _)| from != start) {
            state.found = None;
            state.next = start;
            return false;
        }
        found
    }

    fn reset(&self) {
        let mut state = self.state.borrow_mut();
        state.region = (0, self.text.as_str().len());
        state.found = None;
        state.next = 0;
    }

    /// The place of a group of the last match, which there has to be.
    fn group(&self, at: i32) -> Result<Option<(usize, usize)>> {
        let state = self.state.borrow();
        let groups = state.found.as_ref().ok_or_else(|| illegal_state("No match found"))?;
        let at = usize::try_from(at).ok().and_then(|at| groups.get(at));
        at.copied().ok_or_else(|| throw_bare(types::INDEX_OUT_OF_BOUNDS))
    }

    fn numbered(&self, at: &Value) -> Result<Option<(usize, usize)>> {
        self.group(at.to_i32()).map_err(|error| match error.message {
            Some(_) => error,
            None => index_out_of_bounds(format!("No group {}", at.to_i32())),
        })
    }

    fn text_of(&self, group: Option<(usize, usize)>) -> Value {
        group.map_or(Value::Null, |(from, to)| Value::str(&self.text.as_str()[from..to]))
    }

    fn unit(&self, byte: Option<usize>) -> Value {
        Value::Int(byte.map_or(-1, |byte| self.text.unit_of(byte) as i32))
    }
}

fn groups(captures: &regex::Captures, offset: usize) -> Groups {
    captures.iter().map(|group| group.map(|g| (g.start() + offset, g.end() + offset))).collect()
}

/// Where to look on after a match. After an empty one, a sign is skipped.
fn after(groups: &Groups, text: &str) -> usize {
    match groups[0] {
        Some((from, to)) if from == to => to + text[to..].chars().next().map_or(1, char::len_utf8),
        Some((_, to)) => to,
        None => usize::MAX,
    }
}

fn own(value: &Value) -> Result<&Matcher> {
    value.as_obj::<Matcher>().ok_or_else(|| wrong_class(value, ty::class(types::MATCHER)))
}

pub(crate) fn matcher(on: &Value, text: &Value) -> Result {
    Ok(Value::obj(Matcher::new(pattern(on)?.clone(), chars(text)?)))
}

/// `text.replaceAll(pattern, function)`: the function gets the matcher, and
/// what it returns is taken as it is.
pub(crate) fn replace(vm: &mut Vm, a: &[Value], most: usize) -> Result {
    let own_matcher = Value::obj(Matcher::new(pattern(&a[1])?.clone(), chars(&a[0])?));
    let matcher = own(&own_matcher)?;
    let text = matcher.text.as_str();
    let (mut out, mut done, mut count) = (Out::new(), 0, 0);
    while count < most && matcher.find() {
        let Some((from, to)) = matcher.group(0)? else { break };
        let replacement = vm.call(&a[2], std::slice::from_ref(&own_matcher))?;
        out.push(&text[done..from])?;
        if replacement.is_null() {
            return Err(null_pointer("Cannot invoke \"String.indexOf(int)\" because \"s\" is null"));
        }
        out.push(chars(&replacement)?.as_str())?;
        done = to;
        count += 1;
        vm.check()?;
    }
    out.push(&text[done..])?;
    Ok(Value::str(out.finish()))
}

/// Replaces matches by a text in which `$1` and `${name}` stand for groups.
fn substitute(a: &[Value], most: usize) -> Result {
    let (matcher, replacement) = (own(&a[0])?, a[1].as_str()?);
    matcher.reset();
    let text = matcher.text.as_str();
    let (mut out, mut done, mut count) = (Out::new(), 0, 0);
    while count < most && matcher.find() {
        let Some((from, to)) = matcher.group(0)? else { break };
        out.push(&text[done..from])?;
        expand(matcher, replacement, &mut out)?;
        done = to;
        count += 1;
        meter::check(None)?;
    }
    out.push(&text[done..])?;
    Ok(Value::str(out.finish()))
}

fn expand(matcher: &Matcher, replacement: &str, out: &mut Out) -> Result<()> {
    let mut chars = replacement.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(escaped) => out.push_char(escaped)?,
                None => return Err(illegal_argument("character to be escaped is missing")),
            },
            '$' => {
                let group = match chars.peek() {
                    None => return Err(illegal_argument("Illegal group reference: group index is missing")),
                    Some('{') => {
                        chars.next();
                        let mut name = String::new();
                        let mut closed = false;
                        for c in chars.by_ref() {
                            if c == '}' {
                                closed = true;
                                break;
                            }
                            name.push(c);
                        }
                        if !closed {
                            return Err(illegal_argument("named capturing group is missing trailing '}'"));
                        }
                        named(matcher, &name)
                            .map_err(|_| illegal_argument(format!("No group with name {{{name}}}")))?
                    }
                    Some(digit) => {
                        let Some(first) = digit.to_digit(10) else {
                            return Err(illegal_argument("Illegal group reference"));
                        };
                        chars.next();
                        let groups = matcher.state.borrow().pattern.regex().captures_len() as u32;
                        let mut group = first;
                        // Further digits belong to it as long as there is such a group.
                        while let Some(next) = chars.peek().and_then(|c| c.to_digit(10)) {
                            if group * 10 + next >= groups {
                                break;
                            }
                            group = group * 10 + next;
                            chars.next();
                        }
                        matcher.numbered(&Value::Int(group as i32))?
                    }
                };
                if let Some((from, to)) = group {
                    out.push(&matcher.text.as_str()[from..to])?;
                }
            }
            c => out.push_char(c)?,
        }
    }
    Ok(())
}

fn named(matcher: &Matcher, name: &str) -> Result<Option<(usize, usize)>> {
    let at = matcher.state.borrow().pattern.regex().capture_names().position(|own| own == Some(name));
    match at {
        Some(at) => matcher.group(at as i32),
        None => Err(illegal_argument(format!("No group with name <{name}>"))),
    }
}

/// `split` as in Java: an empty match at the start gives no empty part, and
/// without a limit empty parts at the end are dropped.
fn split(pattern: &Pattern, text: &str, limit: i32) -> Result<Vec<Value>> {
    charge(text, pattern);
    let most = usize::try_from(limit).ok().filter(|most| *most > 0).unwrap_or(usize::MAX);
    let (mut parts, mut done) = (Vec::new(), 0);
    let (mut room, mut next) = (0, 0);
    // Unlike the iterator of the crate, Java finds an empty match right
    // behind another one.
    while next <= text.len() && parts.len() + 1 < most {
        let Some(found) = pattern.regex().find_at(text, next) else { break };
        next = after(&vec![Some((found.start(), found.end()))], text);
        if found.end() == 0 || found.is_empty() && found.start() >= text.len() {
            continue;
        }
        if parts.len() >= room {
            room = (parts.len() + 8) * 2;
            meter::reserve(room * (size_of::<Value>() + 48))?;
        }
        parts.push(Value::str(&text[done..found.start()]));
        done = found.end();
    }
    if parts.is_empty() && done == 0 {
        return Ok(vec![Value::str(text)]);
    }
    parts.push(Value::str(&text[done..]));
    if limit == 0 {
        while parts.last().is_some_and(|part| part.as_str().is_ok_and(str::is_empty)) {
            parts.pop();
        }
    }
    Ok(parts)
}

pub(super) fn install(b: &mut Builder) {
    b.class(types::PATTERN)
        .fixed("String quote(String)", |_, a| {
            let text = a[0].as_str()?;
            meter::reserve(text.len() * 3)?;
            Ok(Value::str(format!("\\Q{}\\E", text.replace("\\E", "\\E\\\\E\\Q"))))
        })
        .method("Predicate asPredicate()", |_, a| {
            let code: crate::function::Made = |_, held, a| {
                let (pattern, text) = (pattern(&held[0].0)?, chars(&a[0])?);
                charge(text.as_str(), pattern);
                Ok(Value::Bool(pattern.finds(text.as_str())))
            };
            Ok(Lambda::made(code, vec![a[0].clone()], types::PREDICATE))
        })
        .method("int flags()", |_, a| Ok(Value::Int(pattern(&a[0])?.flags)))
        .method("Matcher matcher(CharSequence)", |_, a| matcher(&a[0], &a[1]))
        .method("String pattern()", |_, a| Ok(Value::str(pattern(&a[0])?.source.as_str())))
        .method("String[] split(CharSequence)", |_, a| {
            Ok(Value::array(ty::STRING, split(pattern(&a[0])?, chars(&a[1])?.as_str(), 0)?))
        })
        .method("String[] split(CharSequence, int)", |_, a| {
            Ok(Value::array(ty::STRING, split(pattern(&a[0])?, chars(&a[1])?.as_str(), a[2].to_i32())?))
        })
        .method("Stream splitAsStream(CharSequence)", |_, a| {
            Ok(stream::numbers(types::STREAM, split(pattern(&a[0])?, chars(&a[1])?.as_str(), 0)?))
        });
    install_matcher(b);
}

fn install_matcher(b: &mut Builder) {
    b.class(types::MATCHER)
        .fixed("String quoteReplacement(String)", |_, a| {
            let text = a[0].as_str()?;
            meter::reserve(text.len() * 2)?;
            Ok(Value::str(text.replace('\\', "\\\\").replace('$', "\\$")))
        })
        .method("int end()", |_, a| {
            let matcher = own(&a[0])?;
            Ok(matcher.unit(matcher.group(0)?.map(|g| g.1)))
        })
        .method("int end(int)", |_, a| {
            let matcher = own(&a[0])?;
            Ok(matcher.unit(matcher.numbered(&a[1])?.map(|g| g.1)))
        })
        .method("boolean find()", |_, a| Ok(Value::Bool(own(&a[0])?.find())))
        .method("boolean find(int)", |_, a| {
            let (matcher, at) = (own(&a[0])?, a[1].to_i32());
            let Some(at) = usize::try_from(at).ok().filter(|at| *at <= matcher.text.len()) else {
                return Err(index_out_of_bounds("Illegal start index"));
            };
            matcher.reset();
            matcher.state.borrow_mut().next = matcher.text.byte_of(at);
            Ok(Value::Bool(matcher.find()))
        })
        .method("String group()", |_, a| {
            let matcher = own(&a[0])?;
            Ok(matcher.text_of(matcher.group(0)?))
        })
        .method("String group(int)", |_, a| {
            let matcher = own(&a[0])?;
            Ok(matcher.text_of(matcher.numbered(&a[1])?))
        })
        .method("int groupCount()", |_, a| {
            Ok(Value::Int(own(&a[0])?.state.borrow().pattern.regex().captures_len() as i32 - 1))
        })
        .method("boolean lookingAt()", |_, a| Ok(Value::Bool(own(&a[0])?.looking_at())))
        .method("boolean matches()", |_, a| Ok(Value::Bool(own(&a[0])?.matches())))
        .method("String namedGroup(String)", |_, a| {
            let matcher = own(&a[0])?;
            Ok(matcher.text_of(named(matcher, a[1].as_str()?)?))
        })
        .method("Pattern pattern()", |_, a| {
            Ok(Value::obj(PatternObject(own(&a[0])?.state.borrow().pattern.clone())))
        })
        .method("Matcher region(int, int)", |_, a| {
            let (matcher, from, to) = (own(&a[0])?, a[1].to_i32(), a[2].to_i32());
            let len = matcher.text.len() as i32;
            if from < 0 || from > len {
                return Err(index_out_of_bounds("start"));
            }
            if to < 0 || to > len {
                return Err(index_out_of_bounds("end"));
            }
            if from > to {
                return Err(index_out_of_bounds("start > end"));
            }
            matcher.reset();
            let mut state = matcher.state.borrow_mut();
            state.region = (matcher.text.byte_of(from as usize), matcher.text.byte_of(to as usize));
            state.next = state.region.0;
            drop(state);
            Ok(a[0].clone())
        })
        .method("int regionEnd()", |_, a| {
            let matcher = own(&a[0])?;
            Ok(matcher.unit(Some(matcher.state.borrow().region.1)))
        })
        .method("int regionStart()", |_, a| {
            let matcher = own(&a[0])?;
            Ok(matcher.unit(Some(matcher.state.borrow().region.0)))
        })
        .method("String replaceAll(String)", |_, a| substitute(a, usize::MAX))
        .method("String replaceFirst(String)", |_, a| substitute(a, 1))
        .method("Matcher reset()", |_, a| {
            own(&a[0])?.reset();
            Ok(a[0].clone())
        })
        .method("int start()", |_, a| {
            let matcher = own(&a[0])?;
            Ok(matcher.unit(matcher.group(0)?.map(|g| g.0)))
        })
        .method("int start(int)", |_, a| {
            let matcher = own(&a[0])?;
            Ok(matcher.unit(matcher.numbered(&a[1])?.map(|g| g.0)))
        })
        .method("Matcher usePattern(Pattern)", |_, a| {
            let mut state = own(&a[0])?.state.borrow_mut();
            state.pattern = pattern(&a[1])?.clone();
            state.found = None;
            drop(state);
            Ok(a[0].clone())
        });
}
