//! Scripts for RuskDB: the Painless language, Lucene expressions and Mustache
//! templates, as Elasticsearch runs them.
//!
//! A script is compiled once for a [`Context`], which says what variables it
//! sees and what it returns. Each thread then makes an [`Env`] from it, binds
//! the documents of a segment with a [`Host`], and runs it once per document:
//!
//! ```
//! use std::rc::Rc;
//!
//! use ruskdb_script::{Column, Context, FieldKind, Host, Lang, Refusal, Values, compile};
//!
//! /// Documents with one number each, in the field `views`.
//! struct Segment(Vec<i64>);
//!
//! impl Host for Segment {
//!     fn column(&self, field: &str) -> Result<Option<Column>, String> {
//!         Ok((field == "views").then_some(Column { id: 0, kind: FieldKind::Long }))
//!     }
//!
//!     fn read(&self, _column: usize, doc: u32, out: &mut Values) -> Result<(), Refusal> {
//!         out.push_long(self.0[doc as usize]);
//!         Ok(())
//!     }
//! }
//!
//! let source = "_score * Math.log10(params.base + doc['views'].value)";
//! let script = compile(source, Lang::Painless, Context::Score)?;
//! let mut env = script.env(&serde_json::json!({ "base": 10 }));
//! env.bind(Rc::new(Segment(vec![90, 990])));
//! let mut scores = Vec::new();
//! for doc in 0..2 {
//!     env.set_doc(doc);
//!     env.set_score(1.5);
//!     scores.push(env.run_double()?);
//! }
//! assert_eq!(scores, [3.0, 4.5]);
//! # Ok::<(), Box<ruskdb_script::ScriptError>>(())
//! ```
//!
//! Scripts come from whoever may call the API. A run is bounded in loops,
//! work, memory and depth ([`Limits`]), reaches nothing but what the host
//! gives it, and fails with a [`ScriptError`] that says what Elasticsearch's
//! `script_exception` does.

mod api;
mod ast;
mod compile;
mod context;
mod ctx;
mod cycles;
mod docs;
mod elastic;
mod env;
mod error;
mod expression;
mod function;
mod ir;
mod json;
mod lexer;
mod made;
mod map;
mod meter;
mod metric;
mod mustache;
mod ops;
mod parser;
mod ready;
mod record;
mod regexes;
mod request;
mod sent;
mod text;
mod time;
mod types;
mod value;
mod vm;
mod walk;

pub use api::may_change;
pub use context::Context;
pub use docs::{Column, FieldKind, Host, Values};
pub use env::{Env, Lang, MAX_SOURCE, Script, Statistics, Summary, TermStats, Token, compile};
pub use error::{Explained, Position, Refusal, ScriptError};
pub use ir::Uses;
pub use meter::Limits;
pub use metric::{Given, Metric};
pub use mustache::{Escape, Template};
pub use request::{
    Asked, CONTENT_TYPE, FOR_TEMPLATES, JSON_CONTENT, TEMPLATES, Which, check_options, check_stored,
    compilations, compile_once,
};
pub use sent::Sent;
pub use text::{java_double, java_float};
