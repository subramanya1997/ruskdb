//! Streams. As in Java nothing happens until a result is asked for, and then
//! each element goes through all steps before the next one is looked at.

use std::cell::RefCell;
use std::rc::Rc;

use super::collections::elements;
use super::functions::Optional;
use super::{Builder, Native, collectors, list};
use crate::error::{Result, illegal_argument, illegal_state, throw_bare};
use crate::map::{Map, MapKind};
use crate::meter::{self, Charged};
use crate::ops::{self, wrong_class};
use crate::text::{Out, java_double};
use crate::types::{self, ClassId, Ty, ty};
use crate::value::{List, ListKind, Object, Value};
use crate::vm::{Vm, order};
use crate::walk::{Cursor, Rest, Walk};

/// Java runs out of stack if there are many more steps than this.
const MOST_STEPS: usize = 5_000;

struct Stream {
    class: ClassId,
    /// Gone once something was done with the stream.
    plan: RefCell<Option<Plan>>,
}

/// What a stream will do.
struct Plan {
    from: Value,
    steps: Vec<Step>,
}

enum Step {
    Map(Value, Ty),
    /// The same number as another type.
    Turn(Ty),
    FlatMap(Value),
    Filter(Value),
    Peek(Value),
    Distinct(Rc<Map>),
    /// How many may still pass.
    Limit(usize),
    /// How many are still held back.
    Skip(usize),
    /// The order, and what waits for the last element.
    Sort(Value, Option<Vec<Value>>),
}

impl Object for Stream {
    fn class(&self) -> ClassId {
        self.class
    }

    fn refers(&self, visit: &mut dyn FnMut(&Value)) {
        let plan = self.plan.borrow();
        let Some(plan) = &*plan else { return };
        visit(&plan.from);
        for step in &plan.steps {
            match step {
                Step::Map(f, _) | Step::FlatMap(f) | Step::Filter(f) | Step::Peek(f) | Step::Sort(f, _) => {
                    visit(f)
                }
                _ => {}
            }
        }
    }
}

/// A stream of the elements of a collection.
pub(crate) fn over(collection: &Value) -> Value {
    planned(types::STREAM, Plan { from: collection.clone(), steps: Vec::new() })
}

/// A stream of a class, whose elements must be of its type already.
pub(crate) fn numbers(class: ClassId, items: Vec<Value>) -> Value {
    planned(class, Plan { from: Value::list(items), steps: Vec::new() })
}

fn planned(class: ClassId, plan: Plan) -> Value {
    Value::obj(Stream { class, plan: RefCell::new(Some(plan)) })
}

/// What a stream was to do. The stream is used up by this.
fn take(on: &Value) -> Result<(ClassId, Plan)> {
    let stream = on.as_obj::<Stream>().ok_or_else(|| wrong_class(on, ty::class(types::BASE_STREAM)))?;
    match stream.plan.take() {
        Some(plan) => Ok((stream.class, plan)),
        None => Err(illegal_state("stream has already been operated upon or closed")),
    }
}

/// The stream with one more step.
fn then(on: &Value, class: Option<ClassId>, step: Step) -> Result {
    let (own, mut plan) = take(on)?;
    if plan.steps.len() == MOST_STEPS {
        return Err(throw_bare(types::STACK_OVERFLOW));
    }
    plan.steps.push(step);
    Ok(planned(class.unwrap_or(own), plan))
}

/// A stream at work.
struct Running {
    steps: Vec<Step>,
    /// Elements that enter at a step, the innermost last.
    inputs: Vec<(usize, Charged<Value>)>,
}

fn open(vm: &mut Vm, on: &Value) -> Result<(ClassId, Running)> {
    let (class, plan) = take(on)?;
    let mut running = Running { inputs: vec![(0, elements(vm, &plan.from)?)], steps: plan.steps };
    for at in 0..running.steps.len() {
        if matches!(running.steps[at], Step::Limit(0)) {
            running.cut(at);
        }
    }
    Ok((class, running))
}

/// All that comes out of a stream.
fn all(vm: &mut Vm, on: &Value) -> Result<(ClassId, Charged<Value>)> {
    let (class, mut running) = open(vm, on)?;
    if running.steps.is_empty() {
        let items = running.inputs.pop().map_or_else(|| Charged::new(Vec::new()), |(_, items)| items);
        return Ok((class, items));
    }
    let results = List::new(ListKind::ArrayList, Vec::new());
    while let Some(item) = running.next(vm)? {
        results.push(item)?;
    }
    Ok((class, Charged::new(results.take())))
}

impl Running {
    fn next(&mut self, vm: &mut Vm) -> Result<Option<Value>> {
        loop {
            vm.check()?;
            let Some((at, items)) = self.inputs.last_mut() else {
                if self.release(vm)? {
                    continue;
                }
                return Ok(None);
            };
            let at = *at;
            match items.next() {
                None => drop(self.inputs.pop()),
                Some(item) => {
                    if let Some(result) = self.pass(vm, item, at)? {
                        return Ok(Some(result));
                    }
                }
            }
        }
    }

    /// Takes an element through the steps from one on, if it gets through.
    fn pass(&mut self, vm: &mut Vm, mut item: Value, from: usize) -> Result<Option<Value>> {
        for at in from..self.steps.len() {
            meter::work(1);
            match &mut self.steps[at] {
                Step::Map(f, to) => item = vm.call_number(f, &[item], *to)?,
                Step::Turn(to) if to.is_def() => {}
                Step::Turn(to) => item = ops::convert(to.base, &item),
                Step::Peek(f) => drop(vm.call(f, std::slice::from_ref(&item))?),
                Step::Filter(f) => {
                    if !vm.call_bool(f, std::slice::from_ref(&item))? {
                        return Ok(None);
                    }
                }
                Step::FlatMap(f) => {
                    let inner = vm.call(f, &[item])?;
                    if !inner.is_null() {
                        let items = all(vm, &inner)?.1;
                        self.inputs.push((at + 1, items));
                    }
                    return Ok(None);
                }
                Step::Distinct(seen) => {
                    if seen.put(item.clone(), Value::Null).is_some() {
                        return Ok(None);
                    }
                }
                Step::Limit(0) => return Ok(None),
                Step::Limit(left) => {
                    *left -= 1;
                    if *left == 0 {
                        self.cut(at);
                    }
                }
                Step::Skip(0) => {}
                Step::Skip(left) => {
                    *left -= 1;
                    return Ok(None);
                }
                Step::Sort(_, held) => {
                    let held = held.get_or_insert_default();
                    if held.len() == held.capacity() {
                        meter::reserve(held.len() * 2 * size_of::<Value>())?;
                    }
                    held.push(item);
                    return Ok(None);
                }
            }
        }
        Ok(Some(item))
    }

    /// Nothing before a step matters any more.
    fn cut(&mut self, at: usize) {
        self.inputs.retain(|(from, _)| *from > at);
        for step in &mut self.steps[..at] {
            if let Step::Sort(_, held) = step {
                *held = None;
            }
        }
    }

    /// Lets the elements go on that waited to be sorted.
    fn release(&mut self, vm: &mut Vm) -> Result<bool> {
        for (at, step) in self.steps.iter_mut().enumerate() {
            if let Step::Sort(by, held) = step
                && let Some(items) = held.take()
            {
                let sorted = list::sort(vm, items, by)?;
                self.inputs.push((at + 1, Charged::new(sorted)));
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn element(class: ClassId) -> Ty {
    match class {
        types::INT_STREAM => ty::INT,
        types::LONG_STREAM => ty::LONG,
        types::DOUBLE_STREAM => ty::DOUBLE,
        _ => ty::DEF,
    }
}

fn optional(class: ClassId, value: Option<Value>) -> Value {
    let class = match class {
        types::INT_STREAM => types::OPTIONAL_INT,
        types::LONG_STREAM => types::OPTIONAL_LONG,
        types::DOUBLE_STREAM => types::OPTIONAL_DOUBLE,
        _ => types::OPTIONAL,
    };
    Optional::value(class, value)
}

// Steps.

/// `map` and its variants, into a stream of a class.
fn map_to(args: &[Value], class: ClassId) -> Result {
    then(&args[0], Some(class), Step::Map(args[1].clone(), element(class)))
}

fn map_same(_: &mut Vm, args: &[Value]) -> Result {
    map_to(args, args[0].class().unwrap_or(types::STREAM))
}

/// The same numbers as a stream of another class.
fn turned(on: &Value, class: ClassId) -> Result {
    then(on, Some(class), Step::Turn(element(class)))
}

fn filter(_: &mut Vm, args: &[Value]) -> Result {
    then(&args[0], None, Step::Filter(args[1].clone()))
}

fn flat_map(args: &[Value], class: ClassId) -> Result {
    then(&args[0], Some(class), Step::FlatMap(args[1].clone()))
}

fn flat_map_same(_: &mut Vm, args: &[Value]) -> Result {
    then(&args[0], None, Step::FlatMap(args[1].clone()))
}

fn distinct(_: &mut Vm, args: &[Value]) -> Result {
    then(&args[0], None, Step::Distinct(Map::new_set(MapKind::Linked)))
}

fn peek(_: &mut Vm, args: &[Value]) -> Result {
    then(&args[0], None, Step::Peek(args[1].clone()))
}

fn amount(value: &Value) -> Result<usize> {
    usize::try_from(value.to_i64()).map_err(|_| illegal_argument(value.to_i64().to_string()))
}

fn limit(_: &mut Vm, args: &[Value]) -> Result {
    then(&args[0], None, Step::Limit(amount(&args[1])?))
}

fn skip(_: &mut Vm, args: &[Value]) -> Result {
    then(&args[0], None, Step::Skip(amount(&args[1])?))
}

fn sorted(_: &mut Vm, args: &[Value]) -> Result {
    then(&args[0], None, Step::Sort(args.get(1).cloned().unwrap_or_default(), None))
}

/// Unlike in Java both streams are gone through at once.
fn concat(vm: &mut Vm, args: &[Value]) -> Result {
    let (class, first) = all(vm, &args[0])?;
    let both = List::new(ListKind::ArrayList, first.into_vec());
    both.extend(usize::MAX, all(vm, &args[1])?.1.into_vec())?;
    Ok(planned(class, Plan { from: Value::List(both), steps: Vec::new() }))
}

// Results.

fn all_match(vm: &mut Vm, args: &[Value]) -> Result {
    found(vm, args, false).map(|found| Value::Bool(!found))
}

fn any_match(vm: &mut Vm, args: &[Value]) -> Result {
    found(vm, args, true).map(Value::Bool)
}

fn none_match(vm: &mut Vm, args: &[Value]) -> Result {
    found(vm, args, true).map(|found| Value::Bool(!found))
}

/// Whether a test gives an answer for any of the elements.
fn found(vm: &mut Vm, args: &[Value], answer: bool) -> Result<bool> {
    let mut items = open(vm, &args[0])?.1;
    while let Some(item) = items.next(vm)? {
        if vm.call_bool(&args[1], &[item])? == answer {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Like Java this calls no functions if it knows the number without them.
fn count(vm: &mut Vm, args: &[Value]) -> Result {
    let (_, mut items) = open(vm, &args[0])?;
    let start = items.inputs.first().map_or(0, |(_, items)| items.len());
    let known = items.steps.iter().try_fold(start, |count, step| match step {
        Step::Filter(_) | Step::FlatMap(_) | Step::Distinct(_) => None,
        Step::Limit(most) => Some(count.min(*most)),
        Step::Skip(first) => Some(count.saturating_sub(*first)),
        _ => Some(count),
    });
    if let Some(known) = known {
        return Ok(Value::Long(known as i64));
    }
    let mut count = 0;
    while items.next(vm)?.is_some() {
        count += 1;
    }
    Ok(Value::Long(count))
}

fn first(vm: &mut Vm, args: &[Value]) -> Result {
    let (class, mut items) = open(vm, &args[0])?;
    match items.next(vm)? {
        Some(Value::Null) => Err(throw_bare(types::NULL_POINTER)),
        first => Ok(optional(class, first)),
    }
}

fn for_each(vm: &mut Vm, args: &[Value]) -> Result {
    let mut items = open(vm, &args[0])?.1;
    while let Some(item) = items.next(vm)? {
        vm.call(&args[1], &[item])?;
    }
    Ok(Value::Null)
}

/// `reduce(function)`
fn reduce(vm: &mut Vm, args: &[Value]) -> Result {
    let (class, mut items) = open(vm, &args[0])?;
    let Some(mut sum) = items.next(vm)? else { return Ok(optional(class, None)) };
    while let Some(item) = items.next(vm)? {
        sum = vm.call_number(&args[1], &[sum, item], element(class))?;
    }
    Ok(optional(class, Some(sum)))
}

/// `reduce(start, function)`, and with a combiner that is never needed.
fn fold(vm: &mut Vm, args: &[Value]) -> Result {
    let (class, mut items) = open(vm, &args[0])?;
    let mut sum = args[1].clone();
    while let Some(item) = items.next(vm)? {
        sum = vm.call_number(&args[2], &[sum, item], element(class))?;
    }
    Ok(sum)
}

fn extreme(vm: &mut Vm, args: &[Value], largest: bool) -> Result {
    let (class, mut items) = open(vm, &args[0])?;
    let by = args.get(1).cloned().unwrap_or_default();
    let Some(mut best) = items.next(vm)? else { return Ok(optional(class, None)) };
    while let Some(item) = items.next(vm)? {
        let found = order(vm, &by, &best, &item)?;
        if if largest { found.is_lt() } else { found.is_gt() } {
            best = item;
        }
    }
    Ok(optional(class, Some(best)))
}

fn largest(vm: &mut Vm, args: &[Value]) -> Result {
    extreme(vm, args, true)
}

fn smallest(vm: &mut Vm, args: &[Value]) -> Result {
    extreme(vm, args, false)
}

/// `collect(supplier, accumulator, combiner)`
fn collect_into(vm: &mut Vm, args: &[Value]) -> Result {
    let mut items = open(vm, &args[0])?.1;
    let into = vm.call(&args[1], &[])?;
    while let Some(item) = items.next(vm)? {
        vm.call(&args[2], &[into.clone(), item])?;
    }
    Ok(into)
}

fn to_array(vm: &mut Vm, args: &[Value]) -> Result {
    let (class, items) = all(vm, &args[0])?;
    Ok(Value::array(element(class), items.into_vec()))
}

fn iterator(vm: &mut Vm, args: &[Value]) -> Result {
    Ok(Cursor::value(Walk::items(all(vm, &args[0])?.1.into_vec())))
}

fn spliterator(vm: &mut Vm, args: &[Value]) -> Result {
    let items = all(vm, &args[0])?.1.into_vec();
    Ok(Value::obj(Rest(RefCell::new(items.into_iter()))))
}

fn itself(_: &mut Vm, args: &[Value]) -> Result {
    Ok(args[0].clone())
}

/// Numbers from one to another.
fn range(class: ClassId, from: i64, to: i64) -> Result {
    let len = usize::try_from(to as i128 - from as i128).unwrap_or(0);
    meter::reserve(len.saturating_mul(size_of::<Value>()))?;
    meter::work(len / 4);
    let number = |v: i64| if class == types::INT_STREAM { Value::Int(v as i32) } else { Value::Long(v) };
    Ok(numbers(class, (from..to).map(number).collect()))
}

fn range_closed(class: ClassId, from: i64, to: i64) -> Result {
    match to.checked_add(1) {
        Some(end) => range(class, from, end),
        None => Err(illegal_argument("the range is too long")),
    }
}

// Numbers.

/// Count, sum and extremes of numbers.
#[derive(Clone)]
struct Tally {
    kind: Ty,
    count: i64,
    whole: i64,
    sum: Exact,
    low: Value,
    high: Value,
}

/// A sum that keeps track of what rounding loses.
#[derive(Clone, Copy, Default)]
pub(crate) struct Exact {
    sum: f64,
    lost: f64,
    simple: f64,
}

impl Exact {
    pub fn add(&mut self, v: f64) {
        let next = v - self.lost;
        let sum = self.sum + next;
        self.lost = (sum - self.sum) - next;
        self.sum = sum;
        self.simple += v;
    }

    pub fn total(&self) -> f64 {
        let exact = self.sum - self.lost;
        if exact.is_nan() && self.simple.is_infinite() { self.simple } else { exact }
    }
}

impl Tally {
    fn new(kind: Ty) -> Tally {
        let (low, high) = match kind {
            ty::INT => (Value::Int(i32::MAX), Value::Int(i32::MIN)),
            ty::LONG => (Value::Long(i64::MAX), Value::Long(i64::MIN)),
            _ => (Value::Double(f64::INFINITY), Value::Double(f64::NEG_INFINITY)),
        };
        Tally { kind, count: 0, whole: 0, sum: Exact::default(), low, high }
    }

    fn of(kind: Ty, items: impl Iterator<Item = Value>) -> Tally {
        let mut tally = Tally::new(kind);
        items.for_each(|item| tally.add(&item));
        tally
    }

    fn add(&mut self, item: &Value) {
        self.count += 1;
        if self.kind == ty::DOUBLE {
            self.sum.add(item.to_f64())
        } else {
            self.whole = self.whole.wrapping_add(item.to_i64())
        }
        self.stretch(item);
    }

    fn stretch(&mut self, item: &Value) {
        if item.compare(&self.low).is_ok_and(|o| o.is_lt()) {
            self.low = item.clone();
        }
        if item.compare(&self.high).is_ok_and(|o| o.is_gt()) {
            self.high = item.clone();
        }
    }

    fn sum(&self) -> Value {
        if self.kind == ty::DOUBLE { Value::Double(self.sum.total()) } else { Value::Long(self.whole) }
    }

    fn average(&self) -> f64 {
        if self.count == 0 { 0.0 } else { self.sum().to_f64() / self.count as f64 }
    }
}

struct Statistics(RefCell<Tally>);

impl Object for Statistics {
    fn class(&self) -> ClassId {
        match self.0.borrow().kind {
            ty::INT => types::INT_STATISTICS,
            ty::LONG => types::LONG_STATISTICS,
            _ => types::DOUBLE_STATISTICS,
        }
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        let name = self.class().name().rsplit('.').next().unwrap_or_default();
        let tally = self.0.borrow();
        let number = |v: Value| match v {
            Value::Double(v) if v.is_finite() => format!("{v:.6}"),
            Value::Double(v) => java_double(v),
            v => v.to_i64().to_string(),
        };
        out.push(&format!(
            "{name}{{count={}, sum={}, min={}, average={}, max={}}}",
            tally.count,
            number(tally.sum()),
            number(tally.low.clone()),
            number(Value::Double(tally.average())),
            number(tally.high.clone()),
        ))
    }
}

pub(crate) fn statistics(kind: Ty, items: impl Iterator<Item = Value>) -> Value {
    Value::obj(Statistics(RefCell::new(Tally::of(kind, items))))
}

fn tally(on: &Value) -> Result<&RefCell<Tally>> {
    on.as_obj::<Statistics>()
        .map(|s| &s.0)
        .ok_or_else(|| wrong_class(on, ty::class(types::DOUBLE_STATISTICS)))
}

fn combine(_: &mut Vm, args: &[Value]) -> Result {
    let other = tally(&args[1])?.borrow().clone();
    let mut own = tally(&args[0])?.borrow_mut();
    own.count += other.count;
    own.whole = own.whole.wrapping_add(other.whole);
    own.sum.add(other.sum.total());
    own.stretch(&other.low);
    own.stretch(&other.high);
    Ok(Value::Null)
}

/// Adds a number to statistics that a script made itself.
fn accept(_: &mut Vm, args: &[Value]) -> Result {
    tally(&args[0])?.borrow_mut().add(&args[1]);
    Ok(Value::Null)
}

fn sum(vm: &mut Vm, args: &[Value]) -> Result {
    let (class, items) = all(vm, &args[0])?;
    let sum = Tally::of(element(class), items).sum();
    Ok(if class == types::INT_STREAM { Value::Int(sum.to_i64() as i32) } else { sum })
}

fn average(vm: &mut Vm, args: &[Value]) -> Result {
    let (class, items) = all(vm, &args[0])?;
    let tally = Tally::of(element(class), items);
    let average = (tally.count > 0).then(|| Value::Double(tally.average()));
    Ok(Optional::value(types::OPTIONAL_DOUBLE, average))
}

fn summary(vm: &mut Vm, args: &[Value]) -> Result {
    let (class, items) = all(vm, &args[0])?;
    Ok(statistics(element(class), items))
}

/// Declares a class of statistics.
macro_rules! statistics_class {
    ($b:ident, $class:ident, $name:literal, $ty:literal, $sum:literal, $kind:expr) => {
        $b.class(types::$class)
            .create("()", |_, _| Ok(statistics($kind, std::iter::empty())))
            .method(concat!("void combine(", $name, "SummaryStatistics)"), combine)
            .method("double getAverage()", |_, a| Ok(Value::Double(tally(&a[0])?.borrow().average())))
            .method("long getCount()", |_, a| Ok(Value::Long(tally(&a[0])?.borrow().count)))
            .method(concat!($ty, " getMax()"), |_, a| Ok(tally(&a[0])?.borrow().high.clone()))
            .method(concat!($ty, " getMin()"), |_, a| Ok(tally(&a[0])?.borrow().low.clone()))
            .method(concat!($sum, " getSum()"), |_, a| Ok(tally(&a[0])?.borrow().sum()));
    };
}

/// Declares what the three streams of numbers have in common.
macro_rules! number_stream {
    ($b:ident, $class:ident, $name:literal, $ty:literal) => {
        $b.class(types::$class)
            .fixed(concat!($name, "Stream concat(", $name, "Stream, ", $name, "Stream)"), concat)
            .fixed(concat!($name, "Stream empty()"), |_, _| Ok(numbers(types::$class, Vec::new())))
            .fixed(concat!($name, "Stream of(", $ty, "[])"), |vm, a| {
                Ok(numbers(types::$class, elements(vm, &a[0])?.into_vec()))
            })
            .method(concat!("boolean allMatch(", $name, "Predicate)"), all_match)
            .method(concat!("boolean anyMatch(", $name, "Predicate)"), any_match)
            .method(concat!("boolean noneMatch(", $name, "Predicate)"), none_match)
            .method("OptionalDouble average()", average)
            .method("Stream boxed()", |_, a| turned(&a[0], types::STREAM))
            .method(concat!("def collect(Supplier, Obj", $name, "Consumer, BiConsumer)"), collect_into)
            .method("long count()", count)
            .method(concat!($name, "Stream distinct()"), distinct)
            .method(concat!($name, "Stream filter(", $name, "Predicate)"), filter)
            .method(concat!("Optional", $name, " findAny()"), first)
            .method(concat!("Optional", $name, " findFirst()"), first)
            .method(concat!($name, "Stream flatMap(", $name, "Function)"), flat_map_same)
            .method(concat!("void forEach(", $name, "Consumer)"), for_each)
            .method(concat!("void forEachOrdered(", $name, "Consumer)"), for_each)
            .method("Iterator iterator()", iterator)
            .method("Spliterator spliterator()", spliterator)
            .method(concat!($name, "Stream limit(long)"), limit)
            .method(concat!($name, "Stream map(", $name, "UnaryOperator)"), map_same)
            .method(concat!("Stream mapToObj(", $name, "Function)"), |_, a| map_to(a, types::STREAM))
            .method(concat!("Optional", $name, " max()"), largest)
            .method(concat!("Optional", $name, " min()"), smallest)
            .method(concat!($name, "Stream peek(", $name, "Consumer)"), peek)
            .method(concat!("Optional", $name, " reduce(", $name, "BinaryOperator)"), reduce)
            .method(concat!($ty, " reduce(", $ty, ", ", $name, "BinaryOperator)"), fold)
            .method(concat!($name, "Stream sequential()"), itself)
            .method(concat!($name, "Stream skip(long)"), skip)
            .method(concat!($name, "Stream sorted()"), sorted)
            .method(concat!($ty, " sum()"), sum)
            .method(concat!($name, "SummaryStatistics summaryStatistics()"), summary)
            .method(concat!($ty, "[] toArray()"), to_array);
    };
}

pub(super) fn install(b: &mut Builder) {
    b.class(types::BASE_STREAM)
        .method("void close()", |_, a| {
            // A closed stream cannot be used, but may be closed again.
            let _ = take(&a[0]);
            Ok(Value::Null)
        })
        .method("boolean isParallel()", |_, _| Ok(Value::Bool(false)))
        .method("Iterator iterator()", iterator)
        .method("Spliterator spliterator()", spliterator)
        .method("BaseStream sequential()", itself)
        .method("BaseStream unordered()", itself);
    let of_all: Native = |_, a| Ok(over(&a[0]));
    b.class(types::STREAM)
        .fixed("Stream concat(Stream, Stream)", concat)
        .fixed("Stream empty()", |_, _| Ok(numbers(types::STREAM, Vec::new())))
        .fixed("Stream of(def[])", of_all)
        .method("boolean allMatch(Predicate)", all_match)
        .method("boolean anyMatch(Predicate)", any_match)
        .method("boolean noneMatch(Predicate)", none_match)
        .method("def collect(Collector)", |vm, a| {
            let items = all(vm, &a[0])?.1;
            collectors::collect(vm, &a[1], items)
        })
        .method("def collect(Supplier, BiConsumer, BiConsumer)", collect_into)
        .method("long count()", count)
        .method("Stream distinct()", distinct)
        .method("Stream filter(Predicate)", filter)
        .method("Optional findAny()", first)
        .method("Optional findFirst()", first)
        .method("Stream flatMap(Function)", flat_map_same)
        .method("DoubleStream flatMapToDouble(Function)", |_, a| flat_map(a, types::DOUBLE_STREAM))
        .method("IntStream flatMapToInt(Function)", |_, a| flat_map(a, types::INT_STREAM))
        .method("LongStream flatMapToLong(Function)", |_, a| flat_map(a, types::LONG_STREAM))
        .method("void forEach(Consumer)", for_each)
        .method("void forEachOrdered(Consumer)", for_each)
        .method("Stream limit(long)", limit)
        .method("Stream map(Function)", map_same)
        .method("DoubleStream mapToDouble(ToDoubleFunction)", |_, a| map_to(a, types::DOUBLE_STREAM))
        .method("IntStream mapToInt(ToIntFunction)", |_, a| map_to(a, types::INT_STREAM))
        .method("LongStream mapToLong(ToLongFunction)", |_, a| map_to(a, types::LONG_STREAM))
        .method("Optional max(Comparator)", largest)
        .method("Optional min(Comparator)", smallest)
        .method("Stream peek(Consumer)", peek)
        .method("Optional reduce(BinaryOperator)", reduce)
        .method("def reduce(def, BinaryOperator)", fold)
        .method("def reduce(def, BiFunction, BinaryOperator)", fold)
        .method("Stream skip(long)", skip)
        .method("Stream sorted()", sorted)
        .method("Stream sorted(Comparator)", sorted)
        .method("def[] toArray()", to_array)
        .method("def[] toArray(IntFunction)", to_array);
    number_stream!(b, INT_STREAM, "Int", "int");
    number_stream!(b, LONG_STREAM, "Long", "long");
    number_stream!(b, DOUBLE_STREAM, "Double", "double");
    b.class(types::INT_STREAM)
        .fixed("IntStream range(int, int)", |_, a| range(types::INT_STREAM, a[0].to_i64(), a[1].to_i64()))
        .fixed("IntStream rangeClosed(int, int)", |_, a| {
            range_closed(types::INT_STREAM, a[0].to_i64(), a[1].to_i64())
        })
        .method("DoubleStream asDoubleStream()", |_, a| turned(&a[0], types::DOUBLE_STREAM))
        .method("LongStream asLongStream()", |_, a| turned(&a[0], types::LONG_STREAM))
        .method("DoubleStream mapToDouble(IntToDoubleFunction)", |_, a| map_to(a, types::DOUBLE_STREAM))
        .method("LongStream mapToLong(IntToLongFunction)", |_, a| map_to(a, types::LONG_STREAM));
    b.class(types::LONG_STREAM)
        .fixed("LongStream range(long, long)", |_, a| range(types::LONG_STREAM, a[0].to_i64(), a[1].to_i64()))
        .fixed("LongStream rangeClosed(long, long)", |_, a| {
            range_closed(types::LONG_STREAM, a[0].to_i64(), a[1].to_i64())
        })
        .method("DoubleStream asDoubleStream()", |_, a| turned(&a[0], types::DOUBLE_STREAM))
        .method("DoubleStream mapToDouble(LongToDoubleFunction)", |_, a| map_to(a, types::DOUBLE_STREAM))
        .method("IntStream mapToInt(LongToIntFunction)", |_, a| map_to(a, types::INT_STREAM));
    b.class(types::DOUBLE_STREAM)
        .method("IntStream mapToInt(DoubleToIntFunction)", |_, a| map_to(a, types::INT_STREAM))
        .method("LongStream mapToLong(DoubleToLongFunction)", |_, a| map_to(a, types::LONG_STREAM));
    statistics_class!(b, INT_STATISTICS, "Int", "int", "long", ty::INT);
    statistics_class!(b, LONG_STATISTICS, "Long", "long", "long", ty::LONG);
    statistics_class!(b, DOUBLE_STATISTICS, "Double", "double", "double", ty::DOUBLE);
    // Statistics take numbers in as the consumers they are.
    b.class(types::INT_STATISTICS).method("void accept(int)", accept);
    b.class(types::LONG_STATISTICS).method("void accept(long)", accept);
    b.class(types::DOUBLE_STATISTICS).method("void accept(double)", accept);
}
