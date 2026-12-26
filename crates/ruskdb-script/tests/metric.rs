//! Scripted metrics: what their scripts share, and what becomes of it.

use std::rc::Rc;
use std::time::{Duration, Instant};

use ruskdb_script::{
    Column, Context, FieldKind, Given, Host, Lang, Metric, Refusal, Script, Sent, Values, compile,
};
use serde_json::{Value as Json, json};

/// Documents that have their own number in the field `n`.
struct Numbers;

impl Host for Numbers {
    fn column(&self, field: &str) -> Result<Option<Column>, String> {
        Ok((field == "n").then_some(Column { id: 0, kind: FieldKind::Long }))
    }

    fn read(&self, _column: usize, doc: u32, out: &mut Values) -> Result<(), Refusal> {
        out.push_long(i64::from(doc));
        Ok(())
    }
}

struct Scripts {
    init: Script,
    map: Script,
    combine: Script,
    reduce: Script,
}

impl Scripts {
    fn new([init, map, combine, reduce]: [&str; 4]) -> Self {
        let compiled = |source: &str, context| {
            compile(source, Lang::Painless, context).unwrap_or_else(|error| panic!("{source}: {error}"))
        };
        Self {
            init: compiled(init, Context::AggsInit),
            map: compiled(map, Context::AggsMap),
            combine: compiled(combine, Context::AggsCombine),
            reduce: compiled(reduce, Context::AggsReduce),
        }
    }

    fn metric(&self, params: &Json) -> Metric {
        let given = |script| Given { script, params: &Json::Null };
        let host: Rc<dyn Host> = Rc::new(Numbers);
        let never: Rc<dyn Fn() -> bool> = Rc::new(|| false);
        Metric::new(Some(given(&self.init)), given(&self.map), given(&self.combine), params, &host, &never)
    }

    /// The answer over three documents, or why there is none.
    fn answer(&self, params: Json) -> Result<Json, String> {
        let mut metric = self.metric(&params);
        for doc in 0..3 {
            metric.add(0, doc, 1.5).map_err(|error| error.to_string())?;
        }
        let state = metric.combine(0).map_err(|error| error.reason)?;
        let mut reduce = self.reduce.env(&params);
        reduce.set_states(&[state]);
        reduce.run_reduce().map_err(|error| error.reason)
    }
}

const INIT: &str = "state.t = ['i']";
const MAP: &str = "state.t.add(doc.n.value)";
const COMBINE: &str = "return state.t";
const REDUCE: &str = "return states";

#[test]
fn scripts_share_the_state_and_what_is_in_the_parameters() {
    let answer = |scripts, params| Scripts::new(scripts).answer(params).unwrap();
    assert_eq!(answer([INIT, MAP, COMBINE, REDUCE], Json::Null), json!([["i", 0, 1, 2]]));
    assert_eq!(answer([INIT, MAP, "state.x = 1", REDUCE], Json::Null), json!([1]));
    assert_eq!(
        answer([INIT, "state.t.add(_score)", COMBINE, REDUCE], Json::Null),
        json!([["i", 1.5, 1.5, 1.5]])
    );
    // Inside of a parameter the scripts see what the others changed, except
    // for the last one.
    let inside = [
        "params.c.n = 5; state.t = []",
        "state.t.add(params.c.n)",
        "state.t.add(params.c.n); return state.t",
        "states.add(params.c.n); return states",
    ];
    assert_eq!(answer(inside, json!({ "c": { "n": 1 } })), json!([[5, 5, 5, 5], 1]));
    // What one of them puts there only that one sees again.
    let beside = [
        "params.x = 3; state.t = [params.x]",
        "state.t.add(params.x); params.x = 7",
        "state.t.add(params.x); return state.t",
        REDUCE,
    ];
    assert_eq!(answer(beside, json!({ "x": 1 })), json!([[3, 1, 7, 7, 1]]));
}

#[test]
fn buckets_have_nothing_in_common() {
    let scripts = Scripts::new([INIT, "params.x += 1; state.t.add(params.x)", COMBINE, REDUCE]);
    let mut metric = scripts.metric(&json!({ "x": 1 }));
    for doc in 0..6 {
        metric.add(doc % 2, doc, 0.0).unwrap();
        metric.add(3, doc, 0.0).unwrap();
    }
    let mut shown = |bucket| {
        let mut reduce = scripts.reduce.env(&Json::Null);
        reduce.set_states(&[metric.combine(bucket).unwrap()]);
        reduce.run_reduce().unwrap()
    };
    assert_eq!(shown(1), json!([["i", 2, 3, 4]]));
    assert_eq!(shown(0), json!([["i", 2, 3, 4]]));
    assert_eq!(shown(3), json!([["i", 2, 3, 4, 5, 6, 7]]));
    // One without documents, known or not.
    assert_eq!(shown(2), json!([["i"]]));
    assert_eq!(shown(70), json!([["i"]]));
}

#[test]
fn values_keep_their_types_on_the_way() {
    let kinds = |value: &str, wanted: &str| {
        let combine = format!("return {value}");
        let reduce = format!("def s = states[0]; return {wanted}");
        Scripts::new([INIT, MAP, &combine, &reduce]).answer(Json::Null)
    };
    for (value, wanted) in [
        ("1", "s instanceof Integer && s == 1"),
        ("1L", "s instanceof Long && s == 1"),
        ("(byte) 1", "s instanceof Byte"),
        ("(short) 1", "s instanceof Short"),
        ("(float) 1.5", "s instanceof Float && s == 1.5"),
        ("Double.NaN", "s instanceof Double && s != s"),
        ("new BigInteger('12345678901234567890')", "s instanceof BigInteger && s.longValue() < 0"),
        ("[1, 'x', null, true]", "s instanceof ArrayList && s.size() == 4 && s[2] == null"),
        ("new HashSet([1])", "s instanceof HashSet && !s.add(1)"),
        ("['a': 1].keySet()", "s instanceof Set && s.contains('a')"),
        ("['b': 1, 'a': [2L]]", "s instanceof HashMap && s.a[0] instanceof Long"),
        ("[1.5: 'x', null: 2, 'k': 3, [1]: 4]", "s[1.5] == 'x' && s[null] == 2 && s.k == 3 && s[[1]] == 4"),
        ("[2L: 1]", "s.containsKey(2L) && !s.containsKey(2)"),
        ("new int[] { 1, 2 }", "((int[]) s)[1] == 2"),
        ("new String[] { 'a' }", "((def[]) s)[0] == 'a'"),
        ("new Date(5L)", "((Date) s).getTime() == 5"),
        ("Duration.ofMillis(-1500)", "((Duration) s).toMillis() == -1500"),
        ("Period.ofDays(5)", "((Period) s).getDays() == 5"),
        ("new GeoPoint(1, 2)", "((GeoPoint) s).lon == 2"),
        (
            "ZonedDateTime.parse('2020-01-02T03:04:05+01:00[Europe/Paris]')",
            "s instanceof ZonedDateTime && s.getZone().getId() == 'Europe/Paris' && s.getHour() == 3",
        ),
    ] {
        assert_eq!(kinds(value, wanted), Ok(json!(true)), "{value}: {wanted}");
    }
    let order = "def o = []; for (k in s.keySet()) { o.add(k) } return o";
    let linked = "def m = new LinkedHashMap(); m.z = 1; m.a = 2; return m";
    let scripts = Scripts::new([INIT, MAP, linked, &format!("def s = states[0]; {order}")]);
    assert_eq!(scripts.answer(Json::Null), Ok(json!(["z", "a"])));
}

#[test]
fn what_cannot_be_told_is_refused() {
    let why = |combine: &str, reduce: &str| {
        Scripts::new([INIT, MAP, combine, reduce]).answer(Json::Null).unwrap_err()
    };
    for (value, class) in [
        ("new StringBuilder('x')", "java.lang.StringBuilder"),
        ("(char) 'x'", "java.lang.Character"),
        ("Instant.ofEpochMilli(5)", "java.time.Instant"),
        ("new ArrayDeque([3, 1])", "java.util.ArrayDeque"),
        ("new boolean[] { true }", "boolean[]"),
        ("[1, [Optional.of(1)]]", "java.util.Optional"),
    ] {
        assert_eq!(why(&format!("return {value}"), REDUCE), format!("Cannot write type [{class}] to stream"));
    }
    assert_eq!(
        why("state.s = state; return state", REDUCE),
        "Iterable object is self-referencing itself (Scripted metric aggs combine script)"
    );
    assert_eq!(
        why(COMBINE, "def a = []; a.add(a); return a"),
        "Iterable object is self-referencing itself (reduce script)"
    );
    assert_eq!(
        why(COMBINE, "return new StringBuilder('x')"),
        "can not write type [class java.lang.StringBuilder]"
    );
    // Good enough for another script, but no JSON.
    assert_eq!(
        why("def m = new HashMap(); m.put(1, 2); return m", REDUCE),
        "can not write a map with keys of type [class java.lang.Integer]"
    );
}

#[test]
fn copies_of_a_value_count_as_what_they_take() {
    // Small to keep, but 2^40 values once written out.
    let doubled = "def a = [1]; for (int i = 0; i < 40; i++) { a = [a, a] } return a";
    let start = Instant::now();
    let why = Scripts::new([INIT, MAP, doubled, REDUCE]).answer(Json::Null).unwrap_err();
    assert_eq!(why, "runtime error", "{why}");
    assert!(start.elapsed() < Duration::from_secs(20));
}

#[test]
fn states_may_be_large_or_many() {
    let start = Instant::now();
    // Each document leaves a list that is part of itself, and one that stays.
    let circles = "def a = [doc.n.value]; a.add(a); state.t.add([[doc.n.value]])";
    let scripts = Scripts::new([INIT, circles, "return state.t.size()", REDUCE]);
    let mut metric = scripts.metric(&Json::Null);
    (0..60_000).for_each(|doc| metric.add(0, doc, 0.0).unwrap());
    let size = metric.size();
    assert_eq!(metric.combine(0).unwrap(), Sent::Int(60_001));
    // The lists that stay take about 200 bytes each.
    assert!(size < 60_000 * 300, "{size}");
    let mut metric = scripts.metric(&json!({ "a": [1] }));
    (0..20_000).for_each(|doc| metric.add(doc, doc, 0.0).unwrap());
    (0..20_000).for_each(|bucket| assert_eq!(metric.combine(bucket).unwrap(), Sent::Int(2)));
    // No room is made for the buckets up to one that nothing was in.
    assert_eq!(metric.combine(u32::MAX).unwrap(), Sent::Int(1));
    assert!(!metric.has(u32::MAX) && metric.size() < 10 << 20, "{}", metric.size());
    assert!(start.elapsed() < Duration::from_secs(60), "{:?}", start.elapsed());
}
