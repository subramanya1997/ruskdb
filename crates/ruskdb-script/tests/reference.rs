//! Runs scripts whose results, types and errors were recorded from
//! Elasticsearch 9.6, and compares.
//!
//! A line with `differs` says why this crate does something else on purpose;
//! it fails when that is no longer so.

mod common;

use std::rc::Rc;
use std::sync::LazyLock;

use common::{Segment, file, lines};
use regex::Regex;
use ruskdb_common::Cause;
use ruskdb_script::{Context, Escape, Lang, Script, ScriptError, Template, Values, compile};
use serde_json::{Value as Json, json};

/// An error the way the files have it.
fn shape(error: &ScriptError, wanted: &Json) -> Json {
    fn chain(cause: &Cause) -> Vec<Json> {
        let mut all = vec![json!([cause.kind, cause.reason])];
        all.extend(cause.cause.iter().flat_map(|inner| chain(inner)));
        all
    }
    let mut found = json!({ "reason": error.reason, "cause": chain(&error.cause) });
    if error.kind != "script_exception" {
        found["type"] = error.kind.into();
    }
    if let Some(at) = error.position {
        found["position"] = json!([at.offset, at.start, at.end]);
    }
    if wanted.get("stack").is_some() || error.position.is_none() && !error.script_stack.is_empty() {
        found["stack"] = json!(error.script_stack);
    }
    if let Some(explained) = &error.explained {
        found["to_string"] = explained.text.as_str().into();
        for (name, class) in
            [("painless_class", &explained.painless_class), ("java_class", &explained.java_class)]
        {
            if let Some(class) = class {
                found[name] = class.as_str().into();
            }
        }
    }
    found
}

/// Numbers are equal if they are the same number, however it is written. The
/// number at the end of `org.example.Thing@1b2c3d` differs from run to run.
fn same(a: &Json, b: &Json) -> bool {
    static IDENTITY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"([a-z]{3}\S*|\[\S+)@[0-9a-f]{1,8}\b").unwrap());
    match (a, b) {
        (Json::String(x), Json::String(y)) => {
            // What follows names variables of the class Java made of the script.
            let null = |text: &str| {
                text.starts_with("Cannot ").then(|| text.split(" because ").next().map(str::len))
            };
            x == y
                || IDENTITY.replace_all(x, "$1") == IDENTITY.replace_all(y, "$1") && x.contains('@')
                || null(x).flatten().zip(null(y).flatten()).is_some_and(|(a, b)| x[..a] == y[..b])
        }
        (Json::Number(x), Json::Number(y)) => x == y || x.as_f64() == y.as_f64(),
        (Json::Array(x), Json::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(x, y)| same(x, y)),
        (Json::Object(x), Json::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(key, x)| y.get(key).is_some_and(|y| same(x, y)))
        }
        _ => a == b,
    }
}

/// Compares every line of a file. `run` gives the name of the key a result
/// belongs under, and the result.
fn check(name: &str, run: impl Fn(&Json) -> (&'static str, Result<Json, Box<ScriptError>>)) {
    let mut wrong = Vec::new();
    let cases = lines(name);
    for case in &cases {
        let (key, result) = run(case);
        let (matches, found) = match (&result, case.get("error")) {
            (Ok(found), None) => (same(found, &case[key]), json!({ key: found })),
            (Ok(found), Some(_)) => (false, json!({ key: found })),
            (Err(error), wanted) => {
                let found = shape(error, wanted.unwrap_or(&Json::Null));
                (wanted.is_some_and(|wanted| same(wanted, &found)), json!({ "error": found }))
            }
        };
        if matches != case.get("differs").is_none() {
            let wanted = case
                .get("error")
                .map_or_else(|| json!({ key: case[key] }), |error| json!({ "error": error }));
            let context = case["context"].as_str().unwrap_or("");
            wrong.push(format!("{context} {}\n  wanted {wanted}\n  found  {found}", case["source"]));
        }
    }
    let (wrong_count, all) = (wrong.len(), cases.len());
    assert!(wrong.is_empty(), "{wrong_count} of {all} in {name} differ:\n{}", wrong.join("\n"));
}

/// JSON has no way to write every number.
fn number(value: f64) -> Json {
    if value.is_finite() { value.into() } else { format!("{value}").replace("inf", "Infinity").into() }
}

fn source(case: &Json) -> &str {
    case["source"].as_str().unwrap()
}

fn context(case: &Json, default: Context) -> Context {
    case["context"].as_str().map_or(default, |name| Context::named(name).unwrap())
}

#[test]
fn painless() {
    let common = file("common.json");
    let segment = Rc::new(Segment::new(&common["mapping"], &common["document"]));
    check("painless.jsonl", |case| {
        let context = context(case, Context::PainlessTest);
        let params = case.get("params").unwrap_or(&common["params"]);
        let run = || run_painless(&compile(source(case), Lang::Painless, context)?, params, &segment);
        ("result", run())
    });
}

fn run_painless(script: &Script, params: &Json, segment: &Rc<Segment>) -> Result<Json, Box<ScriptError>> {
    let mut env = script.env(params);
    env.name_field(script.context().name());
    if script.context() != Context::PainlessTest {
        env.bind(segment.clone());
        env.set_doc(0);
        env.set_score(2.5);
    }
    let mut values = Values::default();
    Ok(match script.context() {
        Context::PainlessTest => env.run_text()?.unwrap_or("null".into()).into(),
        Context::Score | Context::NumberSort => number(env.run_double()?),
        Context::Filter => env.run_bool()?.into(),
        Context::BooleanField => {
            env.run_field(&mut values)?;
            values.longs().iter().map(|v| *v != 0).collect()
        }
        Context::LongField => {
            env.run_field(&mut values)?;
            values.longs().into()
        }
        Context::DateField => {
            env.run_field(&mut values)?;
            values.longs().iter().map(|v| common::iso(*v)).collect()
        }
        Context::DoubleField => {
            env.run_field(&mut values)?;
            values.doubles().iter().copied().map(number).collect()
        }
        Context::KeywordField | Context::IpField | Context::GeometryField => {
            env.run_field(&mut values)?;
            values.strings().collect()
        }
        Context::GeoPointField => {
            env.run_field(&mut values)?;
            let point = |(lat, lon): &(f64, f64)| json!({ "type": "Point", "coordinates": [number(*lon), number(*lat)] });
            values.points().iter().map(point).collect()
        }
        Context::CompositeField => {
            let mut fields: Vec<(String, Vec<Json>)> = Vec::new();
            env.run_composite(|name, value| match fields.iter_mut().find(|(known, _)| known == name) {
                Some((_, values)) => values.push(value),
                None => fields.push((name.to_string(), vec![value])),
            })?;
            fields.into_iter().map(|(name, values)| (name, Json::from(values))).collect()
        }
        _ => env.run()?,
    })
}

#[test]
fn expressions() {
    let common = file("common.json");
    let segment = Rc::new(Segment::new(&common["mapping"], &common["document"]));
    check("expressions.jsonl", |case| {
        let run = || {
            let script = compile(source(case), Lang::Expression, context(case, Context::Field))?;
            let mut env = script.env(&case["params"]);
            env.bind(segment.clone());
            env.link()?;
            env.set_doc(0);
            Ok(number(env.run_double()?))
        };
        ("result", run())
    });
}

#[test]
fn templates() {
    check("templates.jsonl", |case| {
        let escape = match case["type"].as_str() {
            Some("text/plain") => Escape::Nothing,
            Some("application/x-www-form-urlencoded") => Escape::Url,
            _ => Escape::Json,
        };
        let rendered =
            Template::compile(source(case), escape).and_then(|template| template.render(&case["params"]));
        if case.get("json").is_some() {
            return ("json", rendered.map(|text| serde_json::from_str(&text).unwrap_or(text.into())));
        }
        ("text", rendered.map(Json::from))
    });
}

#[test]
fn ingest() {
    check("ingest.jsonl", |case| {
        let context = context(case, Context::Ingest);
        let key = if context == Context::Ingest { "after" } else { "result" };
        let run = || {
            let script = compile(source(case), Lang::Painless, context)?;
            let mut env = script.env(&case["params"]);
            let mut ctx = case["ctx"].clone();
            ctx["_version"] = (-3).into();
            env.set_ctx(&ctx.to_string())?;
            if context == Context::ProcessorConditional {
                return Ok(env.run_bool()?.into());
            }
            env.run()?;
            let mut after: Json = serde_json::from_str(&env.ctx()?).unwrap();
            // The server leaves out what is null, and shows these as text.
            after.as_object_mut().unwrap().retain(|key, value| !(key.starts_with('_') && value.is_null()));
            for key in ["_version", "_if_seq_no", "_if_primary_term"] {
                if let Some(number) = after.get_mut(key) {
                    *number = number.to_string().into();
                }
            }
            Ok(after)
        };
        (key, run())
    });
}

#[test]
fn knows_what_goes_by_the_clock_or_by_chance() {
    for changing in [
        "System.currentTimeMillis()",
        "new Date ().getTime()",
        "Supplier now = Date::new; now.get()",
        "Math.random() < 0.5",
        "UUID.randomUUID().toString()",
        "Collections.shuffle(list)",
        "TimeZone.getDefault().rawOffset",
    ] {
        assert!(ruskdb_script::may_change(changing), "{changing}");
    }
    for same in ["doc['Dates'].value", "new SimpleDateFormat('y')", "emit(params._source.at)", "nowhere"] {
        assert!(!ruskdb_script::may_change(same), "{same}");
    }
}
