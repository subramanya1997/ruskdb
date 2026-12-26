//! Queries in words, for those who want to know what became of a request.
//! Written the way Lucene writes its queries, as far as they are alike.

use tantivy::Term;
use tantivy::query::{
    AllQuery, EmptyQuery, ExistsQuery, Occur, PhrasePrefixQuery, PhraseQuery, Query, RangeQuery, TermQuery,
};
use tantivy::schema::{Field, Schema, Type};

use crate::features::FeatureQuery;
use crate::fuzzy::ScoredFuzzyQuery;
use crate::geo::{LyingQuery, WithinQuery};
use crate::knn::{NearestQuery, RankedQuery, VectorQuery};
use crate::nested::query::NestedQuery;
use crate::phrase::PrunedPhraseQuery;
use crate::query::across::AnyFieldQuery;
use crate::query::bitmap::BitmapQuery;
use crate::query::combined::OneTextQuery;
use crate::query::constant::ConstantQuery;
use crate::query::covering::CoveringQuery;
use crate::query::distance_text;
use crate::query::functions::FunctionScoreQuery;
use crate::query::guarded::clauses_of;
use crate::query::more_like_this::TellingWords;
use crate::query::pattern::PatternQuery;
use crate::query::positions_text;
use crate::query::runtime::RuntimeQuery;
use crate::query::same_word::SameWordQuery;
use crate::query::scripts::{ScriptQuery, ScriptScoreQuery};
use crate::query::shingles::{ShingledPhrase, ShingledQuery, ShingledWord};
use crate::query::similarity::FieldQuery;
use crate::query::telling::{BegunQuery, BestOf, Boosted};
use crate::term::CachedTermQuery;

/// Letters a description may have. A query may have a million words.
const MAX_LEN: usize = 10_000;
/// Words told of a query that chooses among them.
const MOST_WORDS: usize = 1000;

/// A query in words.
#[derive(Debug, Clone, Default)]
pub(crate) struct Described {
    pub kind: &'static str,
    pub text: String,
}

impl Described {
    pub fn new(kind: &'static str, text: impl Into<String>) -> Self {
        Self { kind, text: text.into() }
    }

    /// A search for the nearest to a vector.
    pub fn of_nearest(field: &str) -> Self {
        Self::new("KnnVectorQuery", format!("KnnVectorQuery [field={field}]"))
    }
}

/// A query as part of a longer text.
fn part(query: &Described) -> String {
    match query.kind == "BooleanQuery" && query.text.len() > 1 {
        true => format!("({})", query.text),
        false => query.text.clone(),
    }
}

/// Several as parts of a longer text, up to about as many as that may have.
fn joined(queries: impl Iterator<Item = Described>, between: &str) -> String {
    let mut text = String::new();
    for query in queries {
        if text.len() > MAX_LEN {
            break;
        }
        if !text.is_empty() {
            text.push_str(between);
        }
        text.push_str(&part(&query));
    }
    text
}

pub(crate) fn value_of(term: &Term) -> String {
    let value = term.value();
    match value.typ() {
        Type::Str => value.as_str().unwrap_or_default().to_string(),
        Type::U64 => value.as_u64().map(|n| n.to_string()).unwrap_or_default(),
        Type::I64 => value.as_i64().map(|n| n.to_string()).unwrap_or_default(),
        Type::F64 => value.as_f64().map(|n| format!("{n:?}")).unwrap_or_default(),
        Type::Bool => value.as_bool().map(|b| b.to_string()).unwrap_or_default(),
        Type::Date => {
            value.as_date().map(|date| date.into_timestamp_millis().to_string()).unwrap_or_default()
        }
        _ => {
            // `Term(field=1, type=IpAddr, ::1)`
            let text = format!("{term:?}");
            text.splitn(3, ", ").nth(2).unwrap_or_default().trim_end_matches(')').to_string()
        }
    }
}

fn term(term: &Term, schema: &Schema) -> String {
    format!("{}:{}", schema.get_field_name(term.field()), value_of(term))
}

/// What stands after something that counts for more or less.
fn raised(boost: f32) -> String {
    if boost == 1.0 { String::new() } else { format!("^{boost:?}") }
}

fn phrase(terms: &[Term], end: &str, schema: &Schema) -> String {
    let words: Vec<String> = terms.iter().map(value_of).collect();
    let field = terms.first().map(|term| schema.get_field_name(term.field())).unwrap_or_default();
    format!("{field}:\"{}{end}\"", words.join(" "))
}

/// Reads what comes before `end`, or a text in quotation marks.
fn value(text: &str) -> Option<(&str, &str)> {
    let Some(quoted) = text.strip_prefix('"') else { return text.split_once(')') };
    let mut escaped = false;
    let end = quoted.find(|c| {
        let ends = c == '"' && !escaped;
        escaped = c == '\\' && !escaped;
        ends
    })?;
    Some((&quoted[..end], quoted[end + 1..].strip_prefix(')')?))
}

/// Puts `title:fox` for `Term(field=7, type=Str, "fox")`.
pub(crate) fn with_names(debug: &str, schema: &Schema) -> String {
    let mut text = String::new();
    let mut rest = debug;
    while let Some((before, after)) = rest.split_once("Term(field=") {
        text.push_str(before);
        let term = after.split_once(", type=").and_then(|(number, after)| {
            let field = Field::from_field_id(number.parse().ok()?);
            let known = (field.field_id() as usize) < schema.num_fields();
            let (value, after) = value(after.split_once(", ")?.1)?;
            known.then(|| (schema.get_field_name(field), value, after))
        });
        rest = match term {
            Some((name, value, after)) => {
                text.push_str(&format!("{name}:{value}"));
                after
            }
            None => {
                text.push_str("Term(field=");
                after
            }
        };
    }
    text.push_str(rest);
    text
}

/// One end of a range, from `Included(size:4)`.
fn bound(text: &str, open: [&str; 2]) -> Option<(String, String)> {
    let of = |kind: &str| text.strip_prefix(kind)?.strip_prefix('(')?.strip_suffix(')')?.split_once(':');
    match (of("Included"), of("Excluded")) {
        (Some((name, value)), _) => Some((name.to_string(), format!("{}{value}", open[0]))),
        (_, Some((name, value))) => Some((name.to_string(), format!("{}{value}", open[1]))),
        _ => None,
    }
}

/// What a query without a description of its own comes to.
fn in_its_words(query: &dyn Query, schema: &Schema) -> Described {
    let text = with_names(&format!("{query:?}"), schema);
    let between = |start: &str, end: &str| Some(text.split_once(start)?.1.rsplit_once(end)?.0);
    if query.is::<RangeQuery>()
        && let Some((lower, upper)) =
            between("lower_bound: ", " }").and_then(|bounds| bounds.split_once(", upper_bound: "))
    {
        let upper = upper.trim_end_matches([' ', '}']);
        let (from, to) = (bound(lower, ["[", "{"]), bound(upper, ["]", "}"]));
        let name = from.as_ref().or(to.as_ref()).map_or("", |(name, _)| name);
        let from = from.as_ref().map_or("[*", |(_, value)| value);
        let to = to.as_ref().map_or("*]".into(), |(_, value)| format!("{}{}", &value[1..], &value[..1]));
        return Described::new("RangeQuery", format!("{name}:{from} TO {to}"));
    }
    if query.is::<ExistsQuery>() {
        let name = between("field_name: \"", "\"").unwrap_or_default();
        return Described::new("FieldExistsQuery", format!("FieldExistsQuery [field={name}]"));
    }
    if let Some(terms) = between("TermSetQuery { terms_map: {", "]} }") {
        let terms = terms.split_once(": [").map_or("", |(_, terms)| terms);
        return Described::new("TermInSetQuery", format!("TermInSetQuery [{terms}]"));
    }
    Described::new("Query", text)
}

pub(crate) fn describe(query: &dyn Query, schema: &Schema) -> Described {
    let mut described = with_parts(query, schema);
    if described.text.len() > MAX_LEN {
        let end = (0..=MAX_LEN).rev().find(|end| described.text.is_char_boundary(*end)).unwrap_or(0);
        described.text.truncate(end);
        described.text.push_str("...");
    }
    described
}

fn with_parts(query: &dyn Query, schema: &Schema) -> Described {
    if query.is::<AllQuery>() {
        return Described::new("MatchAllDocsQuery", "*:*");
    }
    if query.is::<EmptyQuery>() {
        return Described::new("MatchNoDocsQuery", "MatchNoDocsQuery");
    }
    if let Some(query) = query.downcast_ref::<TermQuery>() {
        return Described::new("TermQuery", term(query.term(), schema));
    }
    if let Some(query) = query.downcast_ref::<CachedTermQuery>() {
        return Described::new("TermQuery", term(query.term(), schema));
    }
    if let Some(query) = query.downcast_ref::<PrunedPhraseQuery>() {
        return Described::new("PhraseQuery", phrase(&query.phrase().phrase_terms(), "", schema));
    }
    if let Some(query) = query.downcast_ref::<PhraseQuery>() {
        return Described::new("PhraseQuery", phrase(&query.phrase_terms(), "", schema));
    }
    if let Some(query) = query.downcast_ref::<PhrasePrefixQuery>() {
        return Described::new("PhrasePrefixQuery", phrase(&query.phrase_terms(), "*", schema));
    }
    if let Some(query) = query.downcast_ref::<ScoredFuzzyQuery>() {
        let end = if query.near().is_prefix() { "*" } else { "~" };
        return Described::new("FuzzyQuery", term(query.term(), schema) + end);
    }
    if let Some(query) = query.downcast_ref::<BegunQuery>() {
        return Described::new("PrefixQuery", term(query.term(), schema) + "*");
    }
    if let Some(query) = query.downcast_ref::<Boosted>() {
        let inner = describe(query.inner(), schema).text;
        return Described::new("BoostQuery", format!("({inner})^{:?}", query.boost()));
    }
    if let Some(query) = query.downcast_ref::<BestOf>() {
        let texts = joined(query.each().map(|clause| describe(clause, schema)), " | ");
        let share = if query.share() > 0.0 { format!("~{:?}", query.share()) } else { String::new() };
        return Described::new("DisjunctionMaxQuery", format!("({texts}){share}"));
    }
    if let Some(query) = query.downcast_ref::<CoveringQuery>() {
        let texts = joined(query.each().map(|clause| describe(clause, schema)), ", ");
        let text = format!("CoveringQuery(queries=[{texts}], minimumNumberMatch={})", query.least());
        return Described::new("CoveringQuery", text);
    }
    if let Some(query) = query.downcast_ref::<AnyFieldQuery>() {
        let word = |(word, boost): &(Term, f32)| term(word, schema) + &raised(*boost);
        let terms: Vec<String> = query.words().iter().map(word).collect();
        return Described::new("BlendedTermQuery", format!("blended(terms:[{}])", terms.join(", ")));
    }
    if let Some(query) = query.downcast_ref::<TellingWords>() {
        let words: Vec<String> = query.terms().take(MOST_WORDS).map(|word| term(word, schema)).collect();
        return Described::new("MoreLikeThisQuery", format!("like:[{}]", words.join(", ")));
    }
    if let Some(query) = query.downcast_ref::<OneTextQuery>() {
        let field = |(field, weight)| schema.get_field_name(field).to_string() + &raised(weight);
        let fields: Vec<String> = query.fields().map(field).collect();
        let words: Vec<String> = query.words().iter().map(value_of).collect();
        let text = format!("CombinedFieldQuery(({})({}))", fields.join(" "), words.join(" "));
        return Described::new("CombinedFieldQuery", text);
    }
    if let Some(query) = query.downcast_ref::<SameWordQuery>() {
        let terms: Vec<String> = query.terms().iter().map(|word| term(word, schema)).collect();
        return Described::new("SynonymQuery", format!("Synonym({})", terms.join(" ")));
    }
    if let Some(query) = query.downcast_ref::<PatternQuery>() {
        let name = schema.get_field_name(query.field());
        return Described::new("MultiTermQuery", format!("{name}:{}", query.text()));
    }
    if let Some(query) = query.downcast_ref::<WithinQuery>() {
        return Described::new("IndexOrDocValuesQuery", query.text());
    }
    if let Some(query) = query.downcast_ref::<BitmapQuery>() {
        return Described::new("BitmapTermsQuery", query.text());
    }
    if let Some(query) = query.downcast_ref::<LyingQuery>() {
        return Described::new("IndexOrDocValuesQuery", query.text());
    }
    if let Some(text) = positions_text(query, schema) {
        return Described::new("PhraseQuery", text);
    }
    if let Some(VectorQuery { sought, .. }) = query.downcast_ref() {
        return Described::of_nearest(&sought.field);
    }
    if let Some(query) = query.downcast_ref::<FeatureQuery>() {
        let (text, is_one_of_several) = query.text();
        return Described::new(if is_one_of_several { "BooleanQuery" } else { "FeatureQuery" }, text);
    }
    if let Some(text) = distance_text(query) {
        return Described::new("DistanceFeatureQuery", text);
    }
    if query.is::<NearestQuery>() || query.is::<RankedQuery>() {
        return Described::new("KnnScoreDocQuery", "KnnScoreDocQuery");
    }
    if let Some(query) = query.downcast_ref::<FieldQuery>() {
        return describe(query.inner(), schema);
    }
    if let Some(query) = query.downcast_ref::<ShingledQuery>() {
        return describe(query.inner(), schema);
    }
    if let Some(query) = query.downcast_ref::<ShingledWord>() {
        return Described::new("SynonymQuery", query.text(schema));
    }
    if let Some(query) = query.downcast_ref::<ShingledPhrase>() {
        return describe(query.inner(), schema);
    }
    if let Some(query) = query.downcast_ref::<ConstantQuery>() {
        let inner = describe(query.inner(), schema);
        let as_it_is = matches!(inner.kind, "MatchAllDocsQuery" | "ScriptQuery" | "RuntimeQuery");
        let text = if as_it_is { inner.text.clone() } else { format!("ConstantScore({})", inner.text) };
        let text = match query.score() {
            1.0 | 0.0 => text,
            boost => format!("({text})^{boost:?}"),
        };
        return Described { kind: "ConstantScoreQuery", text };
    }
    if let Some(query) = query.downcast_ref::<NestedQuery>() {
        let objects = describe(&*query.objects, &query.schema);
        return Described::new(
            "ToParentBlockJoinQuery",
            format!("ToParentBlockJoinQuery ({})", objects.text),
        );
    }
    if let Some(query) = query.downcast_ref::<ScriptQuery>() {
        return Described::new("ScriptQuery", query.to_string());
    }
    if let Some(query) = query.downcast_ref::<RuntimeQuery>() {
        return Described::new("RuntimeQuery", query.to_string());
    }
    if let Some(query) = query.downcast_ref::<ScriptScoreQuery>() {
        let inner = describe(query.inner(), schema);
        let text = format!("script_score ({}, script: {{{}}}", inner.text, query.script());
        let text = match query.boost() {
            1.0 => text,
            boost => format!("({text})^{boost:?}"),
        };
        return Described::new("ScriptScoreQuery", text);
    }
    if let Some(query) = query.downcast_ref::<FunctionScoreQuery>() {
        let inner = describe(query.inner(), schema);
        let text = format!("function score ({}, functions: [{query}])", inner.text);
        return Described::new("FunctionScoreQuery", text);
    }
    let Some((clauses, required)) = clauses_of(query) else {
        return in_its_words(query, schema);
    };
    let mut texts = Vec::new();
    for (occur, clause) in clauses.iter().map(|(occur, clause)| (*occur, &**clause)) {
        // What only has to match counts nothing.
        let filter = clause.downcast_ref::<ConstantQuery>().filter(|filter| filter.score() == 0.0);
        let (sign, clause) = match (occur, filter) {
            (Occur::Must, Some(filter)) => ("#", describe(filter.inner(), schema)),
            (Occur::Must, None) => ("+", describe(clause, schema)),
            (Occur::MustNot, _) => ("-", describe(clause, schema)),
            (Occur::Should, _) => ("", describe(clause, schema)),
        };
        texts.push(format!("{sign}{}", part(&clause)));
        if texts.iter().map(String::len).sum::<usize>() > MAX_LEN {
            break;
        }
    }
    let mut text = texts.join(" ");
    let optional = clauses.iter().filter(|(occur, _)| *occur == Occur::Should).count();
    if required > 1 || (required == 1 && optional < clauses.len() && optional > 0) {
        text = format!("({text})~{required}");
    }
    Described { kind: "BooleanQuery", text }
}

#[cfg(test)]
mod tests {
    use std::ops::Bound;

    use tantivy::query::BooleanQuery;
    use tantivy::query::TermSetQuery;
    use tantivy::schema::{FAST, INDEXED, STRING, TEXT};

    use super::*;
    use crate::query::QueryBuilder;

    #[test]
    fn queries_read_like_lucene_queries() {
        let mut schema = Schema::builder();
        let title = schema.add_text_field("title", TEXT);
        let size = schema.add_i64_field("size", INDEXED | FAST);
        let tag = schema.add_text_field("tag", STRING);
        let schema = schema.build();
        let word = |text: &str| Term::from_field_text(title, text);
        let term = |text: &str| CachedTermQuery::boxed(word(text), Default::default());
        let sizes = |from, to| Box::new(RangeQuery::new(from, to)) as Box<dyn Query>;
        let four = || Term::from_field_i64(size, 4);
        let text = |query: &dyn Query| describe(query, &schema).text;

        assert_eq!(text(&AllQuery), "*:*");
        assert_eq!(text(&PrunedPhraseQuery::new(vec![(0, word("a")), (1, word("b"))])), "title:\"a b\"");
        assert_eq!(text(&*SameWordQuery::boxed(vec![word("a"), word("b")])), "Synonym(title:a title:b)");
        assert_eq!(text(&*sizes(Bound::Included(four()), Bound::Unbounded)), "size:[4 TO *]");
        assert_eq!(text(&*sizes(Bound::Unbounded, Bound::Excluded(four()))), "size:[* TO 4}");
        assert_eq!(text(&ExistsQuery::new("tag".into(), false)), "FieldExistsQuery [field=tag]");
        // Values that look like the end of a term, or like a term.
        for odd in ["a)\"b", "Term(field=1, type=Str, \"x\")", "\\"] {
            let set = TermSetQuery::new([Term::from_field_text(tag, odd)]);
            assert!(text(&set).contains(&format!("tag:{}", odd.escape_debug())), "{}", text(&set));
        }
        let clauses = vec![
            (Occur::Must, term("a")),
            (Occur::Must, ConstantQuery::boxed(term("b"), 0.0)),
            (Occur::MustNot, term("c")),
            (Occur::Should, Box::new(BooleanQuery::union(vec![term("d"), term("e")]))),
            (Occur::Should, ConstantQuery::boxed(term("f"), 2.0)),
        ];
        let described = describe(&BooleanQuery::with_minimum_required_clauses(clauses, 0), &schema);
        let expected = "+title:a #title:b -title:c (title:d title:e) (ConstantScore(title:f))^2.0";
        assert_eq!((described.kind, described.text.as_str()), ("BooleanQuery", expected));
        assert_eq!(text(&*Boosted::boxed(term("a"), 2.0)), "(title:a)^2.0");
        let best = |share| BestOf::boxed(vec![term("a"), term("b")], share);
        assert_eq!(text(&*best(0.0)), "(title:a | title:b)");
        assert_eq!(text(&*best(0.3)), "(title:a | title:b)~0.3");
        assert_eq!(text(&*BegunQuery::boxed(word("a"), 0)), "title:a*");
        let both = || Box::new(BooleanQuery::union(vec![term("a"), term("b")])) as Box<dyn Query>;
        let best = BestOf::boxed(vec![both(), Boosted::boxed(both(), 0.5)], 0.25);
        assert_eq!(text(&*best), "((title:a title:b) | (title:a title:b)^0.5)~0.25");
        assert_eq!(text(&*Boosted::boxed(best, 3.0)).matches("title").count(), 4);
        let many = (0..100_000).map(|n| term(&n.to_string())).collect();
        assert!(text(&BooleanQuery::union(many)).len() < MAX_LEN + 10);
    }

    #[test]
    fn phrases_and_patterns_read_as_they_were_asked_for() {
        let config = serde_json::from_value(serde_json::json!({
            "name": "x", "format": 3,
            "mapping": { "properties": { "t": { "type": "text" }, "k": { "type": "keyword" } } },
        }));
        let builder = QueryBuilder::new(ruskdb_split::DocMapper::new(&config.unwrap()).unwrap());
        for (dsl, expected) in [
            (r#"{ "match_phrase_prefix": { "t": "red bo" } }"#, "t:\"red bo*\""),
            (r#"{ "match_phrase": { "t": { "query": "red boat", "slop": 3 } } }"#, "t:\"red boat\"~3"),
            (
                r#"{ "constant_score": { "filter": { "wildcard": { "k": "b?t*" } } } }"#,
                "ConstantScore(k:b?t*)",
            ),
            (
                r#"{ "intervals": { "t": { "match": { "query": "red boat", "ordered": true, "max_gaps": 2 } } } }"#,
                "t:MAXGAPS/2(ORDERED(red,boat))",
            ),
            (
                r#"{ "intervals": { "t": { "match": { "query": "red", "filter": {
                    "not_containing": { "match": { "query": "boat" } } } } } } }"#,
                "t:NOT_CONTAINING(red,boat)",
            ),
            (
                r#"{ "span_near": { "clauses": [{ "span_term": { "t": "red" } }, { "span_gap": { "t": 1 } },
                    { "span_multi": { "match": { "prefix": { "t": "bo" } } } }], "slop": 2 } }"#,
                "spanNear([t:red, SpanGap(:1), SpanMultiTermQueryWrapper(t:bo*)], 2, true)",
            ),
            (
                r#"{ "multi_match": { "query": "red boat", "fields": ["t", "k^2"] } }"#,
                "((t:red t:boat) | (k:red boat)^2.0)",
            ),
        ] {
            let query = builder.build(&serde_json::from_str(dsl).unwrap()).unwrap();
            assert_eq!(describe(&*query, builder.mapper().schema()).text, expected, "{dsl}");
        }
    }
}
