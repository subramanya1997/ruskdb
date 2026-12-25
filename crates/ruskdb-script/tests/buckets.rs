//! Scripts that compute with the buckets of aggregations.

use ruskdb_script::{Context, Env, Lang, compile};
use serde_json::{Value as Json, json};

fn env(source: &str, lang: Lang, context: Context, params: Json) -> Env {
    compile(source, lang, context).unwrap_or_else(|error| panic!("{source}: {error}")).env(&params)
}

#[test]
fn any_number_is_an_answer() {
    let run = |source: &str, params: Json| {
        let answer = env(source, Lang::Painless, Context::BucketAggregation, params).run_number();
        answer.map_err(|error| error.cause.kind)
    };
    for (source, number) in [
        ("BigDecimal.valueOf(2.25).setScale(1, RoundingMode.HALF_UP)", 2.3),
        ("BigInteger.valueOf(12345)", 12345.0),
        ("BigInteger.TEN.pow(400)", f64::INFINITY),
        ("params.large", 12345678901234567890.0),
        ("(byte) 3", 3.0),
        ("7L", 7.0),
    ] {
        assert_eq!(run(source, json!({ "large": 12345678901234567890u64 })), Ok(Some(number)), "{source}");
    }
    assert_eq!(run("params.none", Json::Null), Ok(None));
    for value in ["true", "'1'", "(char) 65", "[1]"] {
        let source = format!("def value = {value}; return value");
        assert_eq!(run(&source, Json::Null), Err("class_cast_exception".to_string()), "{source}");
    }
}

#[test]
fn expressions_choose_buckets_with_one() {
    for (number, chosen, matches) in [(1.0, true, true), (2.0, false, true), (0.0, false, false)] {
        let run = |context| env("n", Lang::Expression, context, json!({ "n": number })).run_bool().unwrap();
        assert_eq!(run(Context::AggregationSelector), chosen, "{number}");
        assert_eq!(run(Context::Filter), matches, "{number}");
    }
}

#[test]
fn what_is_inside_of_parameters_lasts() {
    let source = "params.n += 1; def o = params.o; o.all.add(params.n); o.last = [params.n]; \
                  params.remove('o'); return o.all.size() * 100 + o.last[0] * 10 + params.n";
    let params = json!({ "n": 1, "o": { "all": [] } });
    let mut env = env(source, Lang::Painless, Context::BucketAggregation, params);
    for run in 1..=3 {
        env.renew_params();
        assert_eq!(env.run_number().unwrap(), Some(f64::from(run * 100 + 22)));
    }
    env.set_params(&json!({ "n": 4, "o": { "all": [] } }));
    env.renew_params();
    assert_eq!(env.run_number().unwrap(), Some(155.0));
}

#[test]
fn windows_with_gaps_that_scripts_make() {
    let run = |call: &str| {
        let source = format!("MovingFunctions.{call}");
        let number = env(&source, Lang::Painless, Context::MovingFunction, Json::Null).run_double().unwrap();
        (!number.is_nan()).then_some(number)
    };
    let list = |numbers: &str| format!("new double[] {{{numbers}}}");
    for (numbers, least, most) in [
        ("1, 3, 2", Some(1.0), Some(3.0)),
        ("Double.NaN, 1, 3", None, None),
        ("1, 3, Double.NaN", None, None),
        ("", None, None),
    ] {
        assert_eq!(run(&format!("min({})", list(numbers))), least, "{numbers}");
        assert_eq!(run(&format!("max({})", list(numbers))), most, "{numbers}");
    }
    // Numbers of Elasticsearch 9.6.
    let season = |numbers: &str, multiply: bool| {
        run(&format!("holtWinters({}, 0.3, 0.1, 0.1, 2, {multiply})", list(numbers)))
    };
    let close = |computed: Option<f64>, expected: f64| (computed.unwrap() - expected).abs() < 1e-12;
    assert!(close(season("1, Double.NaN, 3, 4", false), 1.87165));
    assert!(close(season("Double.NaN, 2, 3, 4, 5, 9", true), 4.433091303117817));
    assert_eq!(season("Double.NaN, Double.NaN, Double.NaN, Double.NaN", false), None);
}
