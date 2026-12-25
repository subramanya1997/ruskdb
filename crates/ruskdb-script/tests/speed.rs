//! How long a run takes. To see it:
//! `cargo test --release -p ruskdb-script --test speed -- --ignored --nocapture`

use std::hint::black_box;
use std::rc::Rc;
use std::time::Instant;

use ruskdb_script::{Column, Context, FieldKind, Host, Lang, Refusal, Values, compile};
use serde_json::json;

const DOCS: u32 = 2_000_000;

/// Documents with a number `n`, a price and a keyword.
struct Segment;

impl Host for Segment {
    fn column(&self, field: &str) -> Result<Option<Column>, String> {
        Ok(Some(match field {
            "n" => Column { id: 0, kind: FieldKind::Long },
            "price" => Column { id: 1, kind: FieldKind::Double },
            "colour" => Column { id: 2, kind: FieldKind::Keyword },
            _ => return Ok(None),
        }))
    }

    fn read(&self, column: usize, doc: u32, out: &mut Values) -> Result<(), Refusal> {
        match column {
            0 => out.push_long(i64::from(doc % 1000)),
            1 => out.push_double(f64::from(doc % 100) + 0.5),
            _ => out.push_str(["red", "green", "blue"][doc as usize % 3]),
        }
        Ok(())
    }
}

#[test]
#[ignore = "a measurement, not a check"]
fn nanoseconds_per_run() {
    let params = json!({ "f": 1.5, "colour": "red", "boost": 2, "limit": 50 });
    for (context, lang, source) in [
        (Context::Score, Lang::Painless, "_score * Math.log(2 + doc['n'].value) * params.f"),
        (
            Context::Filter,
            Lang::Painless,
            "doc['price'].size() != 0 && doc['price'].value > params.limit && doc['colour'].value == params.colour",
        ),
        (
            Context::Score,
            Lang::Painless,
            "double total = 0; for (def v : doc['n']) { total += v * params.boost } \
             if (doc['colour'].value == 'red') { return total / 2 } return total",
        ),
        (Context::Score, Lang::Painless, "saturation(doc['n'].value, 10) * _score"),
        (Context::Score, Lang::Expression, "_score * ln(2 + doc['n'].value) * f"),
    ] {
        let script = compile(source, lang, context).unwrap();
        let mut env = script.env(&params);
        env.bind(Rc::new(Segment));
        let start = Instant::now();
        for doc in 0..DOCS {
            env.set_doc(doc);
            env.set_score(1.25);
            if context == Context::Filter {
                black_box(env.run_bool().unwrap());
            } else {
                black_box(env.run_double().unwrap());
            }
        }
        let each = start.elapsed().as_nanos() as f64 / f64::from(DOCS);
        println!("{each:6.0} ns  {source}");
    }
}
