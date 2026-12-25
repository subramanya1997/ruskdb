//! The analyzers that need no definition, among them one for each language,
//! written as definitions of custom ones.

use ruskdb_common::Result;
use serde_json::{Value, json};

use crate::options::Options;
use crate::{bad, filters, normalize, stopwords};

/// What stands for an analyzer that is built in, with the options of `kind`
/// that a definition may set. Nothing when there is none of that name.
pub(crate) fn definition(kind: &str, options: &Options<'_>) -> Result<Option<Value>> {
    options.no_file("stopwords_path")?;
    let own_stop_words = options.value("stopwords");
    let stop = |default: &str| match own_stop_words {
        Some(words) => json!({ "type": "stop", "stopwords": words }),
        None => json!({ "type": "stop", "stopwords": format!("_{default}_") }),
    };
    // These drop no words unless they are told which.
    let own_stop = own_stop_words.map(|_| stop("none"));
    let sized = |tokenizer: &str| match options.value("max_token_length") {
        Some(length) => json!({ "type": tokenizer, "max_token_length": length }),
        None => json!(tokenizer),
    };
    let custom = |tokenizer: Value, filters: Vec<Option<Value>>| json!({ "tokenizer": tokenizer, "filter": filters.into_iter().flatten().collect::<Vec<_>>() });
    let lowercase = || Some(json!("lowercase"));
    Ok(Some(match kind {
        "standard" | "default" => custom(sized("standard"), vec![lowercase(), own_stop]),
        "simple" => custom(json!("letter"), vec![lowercase()]),
        "whitespace" => json!({ "tokenizer": "whitespace" }),
        "keyword" => json!({ "tokenizer": "keyword" }),
        "stop" => {
            let stop = if own_stop_words.is_some() { stop("english") } else { json!("stop") };
            custom(json!("letter"), vec![lowercase(), Some(stop)])
        }
        "thai" => {
            return Err(bad("analyzer type [thai] is not supported: it takes a dictionary of Thai words"));
        }
        "chinese" => custom(json!("standard"), vec![lowercase(), Some(stop("english"))]),
        "pattern" => {
            let mut tokenizer = json!({ "type": "pattern" });
            for key in ["pattern", "flags"] {
                if let Some(value) = options.value(key) {
                    tokenizer[key] = value.clone();
                }
            }
            custom(tokenizer, vec![lowercase().filter(|_| lowers(options)), own_stop])
        }
        "fingerprint" => {
            let mut fingerprint = json!({ "type": "fingerprint" });
            for key in ["separator", "max_output_size"] {
                if let Some(value) = options.value(key) {
                    fingerprint[key] = value.clone();
                }
            }
            let folding = Some(json!("asciifolding"));
            custom(json!("standard"), vec![lowercase(), folding, own_stop, Some(fingerprint)])
        }
        "snowball" => {
            let language = options.text("language").unwrap_or("English".into());
            let words = match language.as_str() {
                "English" | "Dutch" | "German" | "French" => Some(stop(&language.to_lowercase())),
                "German2" => Some(stop("german")),
                _ => own_stop,
            };
            let possessive = (language == "English").then(|| stemmer("possessive_english"));
            let snowball = json!({ "type": "snowball", "language": language });
            custom(json!("standard"), vec![possessive, lowercase(), words, Some(snowball)])
        }
        // As the names of filters alone, which is how it was first written.
        "english" if own_stop_words.is_none() && !options.has("stem_exclusion") => custom(
            json!("standard"),
            vec![
                Some(stemmer("possessive_english")),
                lowercase(),
                Some(json!("stop")),
                Some(json!("stemmer")),
            ],
        ),
        _ => return Ok(language(kind, &stop, options)),
    }))
}

fn lowers(options: &Options<'_>) -> bool {
    options.flag("lowercase", true).unwrap_or(true)
}

fn stemmer(language: &str) -> Value {
    json!({ "type": "stemmer", "language": language })
}

fn elision(articles: &[&str]) -> Value {
    json!({ "type": "elision", "articles": articles, "articles_case": true })
}

/// The analyzer of a language: Lucene's, filter by filter.
fn language(kind: &str, stop: &dyn Fn(&str) -> Value, options: &Options<'_>) -> Option<Value> {
    let named = |names: &[&str]| -> Vec<Value> { names.iter().map(|name| json!(name)).collect() };
    let lowercase = || named(&["lowercase"]);
    // What comes before the stop words, between them and the words that are
    // not to be stemmed, and after those.
    let (before, after, stem) = match kind {
        "arabic" => (
            named(&["lowercase", "decimal_digit"]),
            named(&["arabic_normalization"]),
            vec![stemmer("arabic")],
        ),
        "armenian" | "basque" | "danish" | "estonian" | "finnish" | "hungarian" | "lithuanian"
        | "norwegian" | "russian" | "serbian" | "swedish" | "brazilian" | "bulgarian" | "czech"
        | "galician" | "indonesian" | "latvian" => (lowercase(), vec![], vec![stemmer(kind)]),
        "bengali" | "hindi" => {
            // Here the stop words come last but for the stemmer.
            let own = format!("{kind}_normalization");
            let mut filters = named(&["lowercase", "decimal_digit"]);
            filters.extend(excluded(options));
            filters.extend(named(&["indic_normalization", &own]));
            filters.extend([stop(kind), stemmer(kind)]);
            return Some(json!({ "tokenizer": "standard", "filter": filters }));
        }
        "catalan" => {
            (vec![elision(&["d", "l", "m", "n", "s", "t"]), json!("lowercase")], vec![], vec![stemmer(kind)])
        }
        "cjk" => {
            let stop = match options.has("stopwords") {
                true => stop(kind),
                false => json!({ "type": "stop", "stopwords": stopwords::of("cjk") }),
            };
            let mut filters = named(&["cjk_width", "lowercase", "cjk_bigram"]);
            filters.push(stop);
            return Some(json!({ "tokenizer": "standard", "filter": filters }));
        }
        "dutch" => {
            let words = ["fiets => fiets", "bromfiets => bromfiets", "ei => eier", "kind => kinder"];
            let own = json!({ "type": "stemmer_override", "rules": words });
            (lowercase(), vec![], vec![own, stemmer(kind)])
        }
        "english" => {
            (vec![stemmer("possessive_english"), json!("lowercase")], vec![], named(&["porter_stem"]))
        }
        "french" => {
            let elision = elision(normalize::FRENCH_ARTICLES);
            (vec![elision, json!("lowercase")], vec![], vec![stemmer("light_french")])
        }
        "german" => (lowercase(), vec![], vec![json!("german_normalization"), stemmer("light_german")]),
        "greek" => {
            let lowercase = json!({ "type": "lowercase", "language": "greek" });
            let filters = [lowercase, stop(kind), stemmer(kind)];
            return Some(json!({ "tokenizer": "standard", "filter": filters }));
        }
        "irish" => {
            // What a hyphen leaves of `n-athair` or `t-uisce`.
            let split = json!({ "type": "stop", "stopwords": ["h", "n", "t"], "ignore_case": true });
            let lowercase = json!({ "type": "lowercase", "language": "irish" });
            (vec![split, elision(&["d", "m", "b"]), lowercase], vec![], vec![stemmer(kind)])
        }
        "italian" => {
            let articles = [
                "c", "l", "all", "dall", "dell", "nell", "sull", "coll", "pell", "gl", "agl", "dagl", "degl",
                "negl", "sugl", "un", "m", "t", "s", "v", "d",
            ];
            (vec![elision(&articles), json!("lowercase")], vec![], vec![stemmer("light_italian")])
        }
        "persian" => (
            named(&["lowercase", "decimal_digit", "arabic_normalization", "persian_normalization"]),
            vec![],
            named(&["persian_stem"]),
        ),
        "portuguese" => (lowercase(), vec![], vec![stemmer("light_portuguese")]),
        "romanian" => {
            // Letters with a cedilla are a common mistake for those with a comma.
            let comma = |from: &str, to: &str| json!({ "type": "pattern_replace", "pattern": from, "replacement": to });
            (lowercase(), vec![comma("ş", "ș"), comma("ţ", "ț")], vec![stemmer(kind)])
        }
        "sorani" => {
            (named(&["sorani_normalization", "lowercase", "decimal_digit"]), vec![], vec![stemmer(kind)])
        }
        "spanish" => (lowercase(), vec![], vec![stemmer("light_spanish")]),
        "turkish" => {
            let lowercase = json!({ "type": "lowercase", "language": "turkish" });
            (vec![json!("apostrophe"), lowercase], vec![], vec![stemmer(kind)])
        }
        _ => return None,
    };
    let mut chain = before;
    chain.push(stop(kind));
    chain.extend(after);
    chain.extend(excluded(options));
    chain.extend(stem);
    if kind == "serbian" {
        chain.push(json!("serbian_normalization"));
    }
    let mut definition = json!({ "tokenizer": "standard", "filter": chain });
    if kind == "persian" {
        // A mark that parts letters without a space ends a word here.
        definition["char_filter"] = json!([{ "type": "mapping", "mappings": ["\\u200C => \\u0020"] }]);
    }
    Some(definition)
}

/// Marks the words of `stem_exclusion`, which the stemmer then leaves alone.
fn excluded(options: &Options<'_>) -> Option<Value> {
    let words = options.list("stem_exclusion").map(filters::stop_words)?;
    (!words.is_empty()).then(|| json!({ "type": "keyword_marker", "keywords": words }))
}
