//! Scripts that want too much. Each has to end, with an error or without, in
//! a thread with as little stack as those of the server; a stack that
//! overflows takes the process with it, and so the test.

use std::time::{Duration, Instant};

use ruskdb_script::{Context, Escape, Lang, Limits, Template, compile};
use serde_json::{Value as Json, json};

const STACK: usize = 2 << 20;

/// Runs a script; `Err` is the class of what went wrong.
fn run(source: &str) -> Result<Option<String>, String> {
    run_within(Limits::default(), source)
}

fn run_within(limits: Limits, source: &str) -> Result<Option<String>, String> {
    let source = source.to_string();
    let thread = std::thread::Builder::new().stack_size(STACK).spawn(move || {
        let script = compile(&source, Lang::Painless, Context::PainlessTest).map_err(|e| e.cause.kind)?;
        let mut env = script.env(&json!({ "n": 1 })).with_limits(limits);
        env.run_text().map_err(|e| e.cause.kind)
    });
    thread.unwrap().join().unwrap()
}

/// Runs a script that must not succeed, and checks why it does not.
#[track_caller]
fn refused(source: &str, class: &str) {
    let start = Instant::now();
    let found = run(source);
    let shown: String = source.chars().take(120).collect();
    assert_eq!(found, Err(class.to_string()), "{shown}");
    assert!(start.elapsed() < Duration::from_secs(60), "{shown} took {:?}", start.elapsed());
}

/// Runs a script that may or may not succeed, but has to end.
#[track_caller]
fn ends(source: &str) {
    let start = Instant::now();
    let _ = run(source);
    let shown: String = source.chars().take(120).collect();
    assert!(start.elapsed() < Duration::from_secs(60), "{shown} took {:?}", start.elapsed());
}

#[test]
fn loops_end() {
    for source in [
        "while (true) { int i = 0 }",
        "for (;;) { int i = 0 }",
        "do { int i = 0 } while (true)",
        "int i = 0; while (true) { if (i++ > 5) continue; i++ }",
        "for (int i = 0; i < 2000; i++) for (int j = 0; j < 2000; j++) { int k = 0 }",
        "def l = new ArrayList(); for (int i = 0; i < 999999; i++) l.add(i); for (def x : l) for (def y : l) { int k = 0 }",
    ] {
        refused(source, "painless_error");
    }
    assert_eq!(
        run("int n = 0; for (int i = 0; i < 1000000; i++) { n++ } return n"),
        Ok(Some("1000000".into()))
    );
}

#[test]
fn work_without_loops_ends() {
    for source in [
        "return IntStream.range(0, 2000000000).sum()",
        "return LongStream.rangeClosed(1, 9000000000000000000L).filter(x -> x < 0).count()",
        "List l = Collections.nCopies(2000000000, 'x'); return l.contains('y')",
        "List l = Collections.nCopies(100000, 'x'); return l.stream().flatMap(x -> l.stream()).count()",
        "def l = Collections.nCopies(1000000, 5L); for (int i = 0; i < 900000; i++) { l.contains(6L) } return 1",
        "String s = 'a'; for (int i = 0; i < 20; i++) s += s; for (int i = 0; i < 900000; i++) { s.indexOf('b') } return 1",
    ] {
        let limits = Limits { work: 5_000_000, ..Limits::default() };
        assert!(run_within(limits, source).is_err(), "{source}");
    }
}

#[test]
fn memory_is_bounded() {
    for source in [
        "String s = 'aaaaaaaa'; for (int i = 0; i < 60; i++) s += s; return s.length()",
        "def l = [1, 2, 3, 4]; for (int i = 0; i < 60; i++) l.addAll(new ArrayList(l)); return l.size()",
        "Map m = [:]; for (int i = 0; i < 999999; i++) m.put(i, 'value ' + i); return m.size()",
        "return new long[2000000000].length",
        "return new int[50000][50000].length",
        "StringBuilder b = new StringBuilder(); b.setLength(2000000000); return b.length()",
        "return String.format('%2000000000d', new def[] {1}).length()",
        "return new ArrayList(Collections.nCopies(2000000000, 'x')).size()",
        "return Collections.nCopies(2000000000, 'x').toString().length()",
        "return IntStream.range(0, 2000000000).boxed().collect(Collectors.toList()).size()",
        "def s = new StringBuilder('ab'); for (int i = 0; i < 60; i++) s.append(s.toString()); return s.length()",
    ] {
        refused(source, "circuit_breaking_exception");
    }
}

#[test]
fn calls_do_not_go_too_deep() {
    for source in [
        "int f(int x) { return f(x + 1) } return f(0)",
        "int f(int x) { return 1 + (1 + (1 + (1 + f(x + 1)))) } return f(0)",
        "int a(int x) { return b(x) } int b(int x) { if (x > 0) { for (int i = 0; i < 1; i++) { return a(x) } } return 1 } return a(1)",
        "def f(def x) { try { return f(x) } finally_ = 1; }",
        "def f(def x) { return [x, [x, [f(x)]]] } return f(1)",
        "def f(def x) { return 'a' + f(x) + 'b' } return f(1)",
        "def f(def l) { return l.stream().map(x -> f(l)).collect(Collectors.toList()) } return f([1])",
        "def f(def l) { return l.stream().filter(x -> f(l)).findFirst() } return f([1, 2])",
        "def f(def l) { l.sort((a, b) -> f(l)); return 0 } return f([1, 2])",
        "def f(def l) { l.forEach(x -> f(l)); return 0 } return f([1, 2])",
        "def f(def l) { l.removeIf(x -> f(l)); return true } return f([1, 2])",
        "def f(def l) { return l.collect(x -> f(l)) } return f([1, 2])",
        "def f(def l) { return l.groupBy(x -> f(l)) } return f([1, 2])",
        "def f(def l) { return l.stream().collect(Collectors.groupingBy(x -> f(l))) } return f([1, 2])",
        "def f(def l) { return l.stream().sorted(Comparator.comparing(x -> f(l))).count() } return f([1, 2])",
        "def f(def l) { return l.stream().flatMap(x -> f(l).stream()).collect(Collectors.toList()) } return f([1, 2])",
        "def f(Map m) { return m.computeIfAbsent(m.size(), k -> f(m)) } return f([:])",
        "def f(String s) { return /a/.matcher(s).replaceAll(m -> f(s)) } return f('aa')",
        "def f(def x) { Supplier s = () -> f(x); return s.get() } return f(1)",
        "def f(def x) { return Optional.of(x).map(y -> f(y)).orElse(1) } return f(1)",
        "def f(def x) { Function g = y -> f(y); return g.andThen(z -> z).compose(z -> z).apply(x) } return f(1)",
    ] {
        ends(source);
    }
    refused("int f(int x) { return f(x + 1) } return f(0)", "stack_overflow_error");
}

/// A piece of source, repeated.
fn nested(open: &str, middle: &str, close: &str, times: usize) -> String {
    format!("{}{middle}{}", open.repeat(times), close.repeat(times))
}

#[test]
fn source_may_be_deep() {
    for times in [100, 900, 5_000, 60_000] {
        for (open, middle, close) in [
            ("(", "1", ")"),
            ("[", "1", "]"),
            ("-", "1", ""),
            ("- -", "1", ""),
            ("!", "true", ""),
            ("~", "1", ""),
            ("(int)", "1", ""),
            ("{", "int x = 1", "}"),
            ("if (true) ", "return 1", ""),
            ("if (true) {", "return 1", "}"),
            ("while (true) ", "return 1", ""),
            ("try {", "return 1", "} catch (Exception e) {}"),
            ("true ? ", "1", " : 2"),
            ("true ? 1 : ", "2", ""),
            ("1 + ", "1", ""),
            ("params.n + ", "1", ""),
            ("'a' + ", "1", ""),
            ("true && ", "true", ""),
            ("params?.", "n", ""),
            ("params.a ?: ", "1", ""),
            ("Math.abs(", "1", ")"),
            ("[1].stream().map(x -> ", "1", ")"),
            ("if (params.n == 2) return 2; else ", "return 1", ""),
            ("['a': ", "1", "]"),
            ("new ArrayList(", "[1]", ")"),
        ] {
            ends(&nested(open, middle, close, times));
            ends(&format!("return {}", nested(open, middle, close, times)));
        }
        ends(&format!("def x; return x{}", ".y".repeat(times)));
        ends(&format!("def x = [1]; return x{}", "[0]".repeat(times)));
        ends(&format!("def x; {} 1", "x = ".repeat(times)));
        ends(&format!("return ''{}", ".trim()".repeat(times)));
        ends(&format!("return params.n{}", " + 1".repeat(times)));
        ends(&format!("return ({}", "+".repeat(times)));
        ends(&"int f() { return 1 } ".repeat(times));
        ends(&"x".repeat(times));
        ends(&"'".repeat(times));
        ends(&"/".repeat(times));
        ends(&"{".repeat(times));
    }
}

#[test]
fn values_may_be_deep_or_contain_themselves() {
    let deep = "def l = []; for (int i = 0; i < 300000; i++) { l = [l] }";
    let maps = "def l = [:]; for (int i = 0; i < 100000; i++) { l = ['a': l] }";
    let own = "def l = []; l.add(l); def k = []; k.add(l); l.add(k);";
    let map = "Map l = [:]; l.a = l; l.b = [l];";
    for start in [deep, maps, own, map] {
        for end in [
            "return 1",
            "return l",
            "return l.toString().length()",
            "return l.hashCode()",
            "return l == l",
            "def m = [l]; return m == [l]",
            "return [l].contains([l])",
            "return new HashSet([l, [l]]).size()",
            "return Json.dump(l)",
            "Debug.explain(l)",
            "return '' + l",
            "return String.format('%s', [l])",
            "return Arrays.deepToString(new Object[] {l})",
            "return [l, [l]].stream().sorted().count()",
            "l = null; return 1",
        ] {
            ends(&format!("{start} {end}"));
        }
    }
    let queue = "def l = Optional.of(1); for (int i = 0; i < 300000; i++) { l = Optional.of(l) }";
    ends(&format!("{queue} return l.hashCode()"));
    let lambdas =
        "Function f = x -> x; for (int i = 0; i < 300000; i++) { Function g = f; f = x -> g.apply(x) }";
    ends(&format!("{lambdas} return f.apply(1)"));
    let composed = "Function f = x -> x; for (int i = 0; i < 300000; i++) { f = f.andThen(x -> x) }";
    ends(&format!("{composed} return f.apply(1)"));
    ends("return Json.load('[[[[' + String.join('', Collections.nCopies(100000, '[')) + ']')");
}

#[test]
fn values_given_back_to_the_host_may_be_deep() {
    let source = "def l = []; for (int i = 0; i < 300000; i++) { l = [l] } ctx._source.l = l";
    let thread = std::thread::Builder::new().stack_size(STACK).spawn(move || {
        let script = compile(source, Lang::Painless, Context::Update).unwrap();
        let mut env = script.env(&Json::Null);
        env.set_ctx(r#"{"_source":{}}"#).unwrap();
        env.run().and_then(|_| env.ctx()).map(|text| text.len()).is_err()
    });
    assert!(thread.unwrap().join().unwrap());
}

#[test]
fn formulas_and_templates_may_be_deep() {
    let thread = std::thread::Builder::new().stack_size(STACK).spawn(|| {
        for times in [100, 190, 390, 1_000, 30_000] {
            for (open, middle, close) in
                [("(", "1", ")"), ("-", "1", ""), ("abs(", "1", ")"), ("1 + ", "1", ""), ("1 ? ", "1", ": 1")]
            {
                if let Ok(script) = compile(&nested(open, middle, close, times), Lang::Expression, Context::Score) {
                    let _ = script.env(&Json::Null).run_double();
                }
            }
            let sections = nested("{{#a}}", "{{b}}", "{{/a}}", times);
            if let Ok(template) = Template::compile(&sections, Escape::Json) {
                let _ = template.render(&json!({ "a": { "a": [1, 2] }, "b": 1 }));
            }
        }
        let doubling = "{{#a}}{{#a}}{{#a}}{{#a}}{{#a}}{{#a}}{{#a}}{{#a}}x{{/a}}{{/a}}{{/a}}{{/a}}{{/a}}{{/a}}{{/a}}{{/a}}";
        let many = json!({ "a": vec![1; 100] });
        assert!(Template::compile(doubling, Escape::Json).unwrap().render(&many).is_err());
    });
    thread.unwrap().join().unwrap();
}

#[test]
fn a_host_may_set_its_own_limits() {
    let script =
        compile("int n = 0; while (n < 500) { n++ } return n", Lang::Painless, Context::PainlessTest)
            .unwrap();
    let limits = |loop_iterations| Limits { loop_iterations, ..Limits::default() };
    assert!(script.env(&Json::Null).with_limits(limits(400)).run().is_err());
    assert_eq!(script.env(&Json::Null).with_limits(limits(500)).run().unwrap(), 500);
}
