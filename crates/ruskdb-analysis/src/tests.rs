use ruskdb_common::AnalysisConfig;
use serde_json::json;

use crate::{Piece, Registry};

fn registry(analysis: serde_json::Value) -> Registry {
    let config: AnalysisConfig = serde_json::from_value(analysis).unwrap();
    Registry::new(&config).unwrap()
}

fn words(registry: &Registry, analyzer: &str, text: &str) -> Vec<String> {
    registry.analyzer(analyzer).unwrap().analyze(text).into_iter().map(|t| t.text).collect()
}

#[test]
fn built_in_analyzers() {
    let r = registry(json!({}));
    assert_eq!(
        words(&r, "standard", "The 1.5 inch O'Neil ball-valve, 2,000 PSI!"),
        ["the", "1.5", "inch", "o'neil", "ball", "valve", "2,000", "psi"]
    );
    assert_eq!(words(&r, "whitespace", "Ball-Valve  1/2"), ["Ball-Valve", "1/2"]);
    assert_eq!(words(&r, "keyword", "Ball Valve"), ["Ball Valve"]);
    assert_eq!(words(&r, "english", "the valves are fitted"), ["valv", "fit"]);
    assert!(r.analyzer("nope").is_err());
}

#[test]
fn filters() {
    let r = registry(json!({
        "filter": {
            "stems": { "type": "stemmer", "language": "light_english" },
            "stops": { "type": "stop", "stopwords": ["_english_", "inch"] },
            "edges": { "type": "edge_ngram", "min_gram": "2", "max_gram": "4" },
            "pairs": { "type": "shingle", "min_shingle_size": 2, "max_shingle_size": 3 },
            "short": { "type": "length", "min": 2, "max": 5 },
            "once": { "type": "unique" },
            "parts": { "type": "word_delimiter_graph", "preserve_original": "true", "catenate_all": "true",
                       "split_on_numerics": "false", "split_on_case_change": "false" }
        },
        "tokenizer": {
            "path": { "type": "path_hierarchy", "delimiter": ">" },
            "grams": { "type": "edge_ngram", "min_gram": 2, "max_gram": 3, "token_chars": ["letter", "digit"] }
        },
        "analyzer": {
            "stemmed": { "tokenizer": "standard", "filter": ["lowercase", "stops", "stems"] },
            "typing": { "tokenizer": "standard", "filter": ["lowercase", "asciifolding", "edges"] },
            "phrases": { "tokenizer": "standard", "filter": ["lowercase", "pairs"] },
            "lowered": { "tokenizer": "standard", "filter": ["lowercase"] },
            "sized": { "tokenizer": "standard", "filter": ["short", "once"] },
            "part": { "tokenizer": "keyword", "filter": ["lowercase", "parts"] },
            "backwards": { "tokenizer": "keyword", "filter": ["lowercase", "reverse"] },
            "category": { "tokenizer": "path", "filter": ["trim"] },
            "prefixes": { "tokenizer": "grams" }
        }
    }));
    assert_eq!(words(&r, "stemmed", "The Fittings for 2 inch pipes"), ["fit", "2", "pipe"]);
    assert_eq!(words(&r, "typing", "Café pipe"), ["ca", "caf", "cafe", "pi", "pip", "pipe"]);
    assert_eq!(
        words(&r, "phrases", "brass ball valve"),
        ["brass", "brass ball", "brass ball valve", "ball", "ball valve", "valve"]
    );
    assert_eq!(words(&r, "sized", "a an valve valve thermostat"), ["an", "valve"]);
    assert_eq!(words(&r, "part", "77CLF-105-01"), ["77clf-105-01", "77clf", "105", "01", "77clf10501"]);
    assert_eq!(words(&r, "backwards", "AB-12"), ["21-ba"]);
    assert_eq!(words(&r, "category", "Valves > Ball Valves"), ["Valves", "Valves > Ball Valves"]);
    assert_eq!(words(&r, "prefixes", "ball-va"), ["ba", "bal", "va"]);

    // The final shingle or prefix filter is what an index leaves out.
    let typing_analyzer = r.analyzer("typing").unwrap();
    assert_eq!(typing_analyzer.expansion(), Some(crate::Expansion::Prefix { min: 2, max: 4 }));
    let stored: Vec<String> = typing_analyzer.words("Café pipe").into_iter().map(|t| t.text).collect();
    assert_eq!(stored, ["cafe", "pipe"]);
    let phrases = r.analyzer("phrases").unwrap();
    assert_eq!(phrases.expansion(), Some(crate::Expansion::Shingle { min: 2, max: 3, unigrams: true }));
    assert_eq!(r.analyzer("stemmed").unwrap().expansion(), None);
    // Analyzers that give the same words say so.
    assert_eq!(phrases.identity(), r.analyzer("lowered").unwrap().identity());
    assert_ne!(phrases.identity(), typing_analyzer.identity());

    // Tokens that stand in the same place share a position.
    let typing = r.analyzer("typing").unwrap().analyze("ab cd");
    assert_eq!(typing.iter().map(|t| t.position).collect::<Vec<_>>(), [0, 1]);
}

#[test]
fn char_filters_keep_original_offsets() {
    let r = registry(json!({
        "char_filter": {
            "fractions": { "type": "mapping", "mappings": ["1-1/2 => 1.5", "1/2 => 0.5", "\" => inch"] },
            "thousands": { "type": "pattern_replace", "pattern": "(\\d+)[kK](?![a-zA-Z])", "replacement": "$1000" },
            "no_hyphens": { "type": "pattern_replace", "pattern": "-", "replacement": "" }
        },
        "analyzer": {
            "sizes": { "tokenizer": "standard", "filter": ["lowercase"], "char_filter": ["fractions", "thousands"] },
            "joined": { "tokenizer": "standard", "char_filter": ["no_hyphens"] }
        }
    }));
    assert_eq!(
        words(&r, "sizes", "1-1/2\" valve 1/2 x 40K btu, 5kg"),
        ["1.5inch", "valve", "0.5", "x", "40000", "btu", "5kg"]
    );
    assert_eq!(words(&r, "joined", "PEX-AL-PEX"), ["PEXALPEX"]);

    // Highlighting needs the place in the text as it was written.
    let text = "a 1-1/2\" valve";
    let tokens = r.analyzer("sizes").unwrap().analyze(text);
    let slices: Vec<&str> = tokens.iter().map(|t| &text[t.start..t.end]).collect();
    assert_eq!(slices, ["a", "1-1/2\"", "valve"]);
}

#[test]
fn synonyms_expand_queries_only() {
    let r = registry(json!({
        "filter": { "trade": { "type": "synonym_graph", "synonyms": [
            "sharkbite, push fit, push to connect",
            "vlv, vv => valve",
            "# a comment",
            ""
        ] } },
        "analyzer": { "search": { "tokenizer": "standard", "filter": ["lowercase", "trade"] } }
    }));
    let search = r.analyzer("search").unwrap();
    // Documents are indexed as written.
    assert_eq!(words(&r, "search", "Push Fit vlv"), ["push", "fit", "vlv"]);
    let phrase =
        |words: &[&str]| words.iter().enumerate().map(|(i, w)| (i, w.to_string())).collect::<Vec<_>>();
    assert_eq!(
        search.analyze_query("brass Push Fit vlv"),
        [
            Piece::Word { position: 0, text: "brass".into() },
            Piece::Any {
                position: 1,
                alternatives: vec![
                    phrase(&["push", "fit"]),
                    phrase(&["sharkbite"]),
                    phrase(&["push", "to", "connect"])
                ]
            },
            Piece::Any { position: 3, alternatives: vec![phrase(&["valve"])] },
        ]
    );
    // The longest rule wins.
    assert!(matches!(&search.analyze_query("push to connect")[..], [Piece::Any { .. }]));
}

#[test]
fn normalizers_and_errors() {
    let r = registry(
        json!({ "normalizer": { "plain": { "type": "custom", "filter": ["lowercase", "asciifolding"] } } }),
    );
    assert_eq!(r.normalizer("plain").unwrap().normalize("Café Société"), "cafe societe");
    assert_eq!(r.normalizer("lowercase").unwrap().normalize("ABC"), "abc");
    // A keyword is one value of any length, not a word that is too long.
    let long = "É ".repeat(5000);
    assert_eq!(r.normalizer("plain").unwrap().normalize(&long), "e ".repeat(5000));
    assert!(r.normalizer("nope").is_err());

    let broken = |analysis: serde_json::Value| {
        let config: AnalysisConfig = serde_json::from_value(analysis).unwrap();
        Registry::new(&config).err().map(|e| e.to_string()).unwrap_or_default()
    };
    assert!(broken(json!({ "analyzer": { "a": { "tokenizer": "nope" } } })).contains("tokenizer [nope]"));
    assert!(
        broken(json!({ "analyzer": { "a": { "tokenizer": "standard", "filter": ["nope"] } } }))
            .contains("filter [nope]")
    );
    assert!(
        broken(json!({ "analyzer": { "a": { "filter": ["lowercase"] } } }))
            .contains("requires a [tokenizer]")
    );
    assert!(
        broken(json!({ "char_filter": { "c": { "type": "pattern_replace", "pattern": "(" } },
                           "analyzer": { "a": { "tokenizer": "standard", "char_filter": ["c"] } } }))
        .contains("invalid pattern")
    );
}
