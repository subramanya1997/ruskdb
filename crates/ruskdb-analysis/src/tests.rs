use ruskdb_common::AnalysisConfig;
use serde_json::{Value, json};

use crate::{Custom, GramLimits, Limits, MAX_WORD, Piece, Registry, SynonymSets};

mod reference;
mod synonyms;

fn registry(analysis: serde_json::Value) -> Registry {
    let config: AnalysisConfig = serde_json::from_value(analysis).unwrap();
    Registry::new(&config).unwrap()
}

fn words(registry: &Registry, analyzer: &str, text: &str) -> Vec<String> {
    let stage = registry.analyzer(analyzer).unwrap().analyze(&[text.to_string()], &Limits::default());
    stage.unwrap().tokens.into_iter().map(|t| t.text).collect()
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
    assert_eq!(words(&r, "english", "the plumber\u{2019}s valves are fitted"), ["plumber", "valv", "fit"]);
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
    assert_eq!(words(&r, "stemmed", "The Fittings for 2 inch pipes"), ["fitting", "2", "pipes"]);
    assert_eq!(words(&r, "typing", "Café pipe"), ["ca", "caf", "cafe", "pi", "pip", "pipe"]);
    assert_eq!(
        words(&r, "phrases", "brass ball valve"),
        ["brass", "brass ball", "brass ball valve", "ball", "ball valve", "valve"]
    );
    assert_eq!(words(&r, "sized", "a an valve valve thermostat"), ["an", "valve"]);
    assert_eq!(words(&r, "part", "77CLF-105-01"), ["77clf-105-01", "77clf10501", "77clf", "105", "01"]);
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
    let typing = r.analyzer("typing").unwrap().analyze(&["ab cde".to_string()], &Limits::default()).unwrap();
    assert_eq!(typing.tokens.iter().map(|t| t.position).collect::<Vec<_>>(), [0, 1, 1]);
}

#[test]
fn words_are_there_or_not() {
    let part = |more: Value| {
        let mut part = json!({ "type": "word_delimiter_graph" });
        part.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        part
    };
    let filter = json!({
        "parts": part(json!({})),
        "older_parts": { "type": "word_delimiter", "protected_words": ["-"] },
        "all": part(json!({ "generate_word_parts": false, "generate_number_parts": false, "catenate_all": true })),
        "no_numbers": part(json!({ "generate_number_parts": false })),
        "no_words": part(json!({ "generate_word_parts": false })),
        "odd": part(json!({ "type_table": ["a => SUBWORD_DELIM", "1 => SUBWORD_DELIM", "- => ALPHA"] })),
        "grams": { "type": "ngram", "min_gram": 2, "max_gram": 3 },
        "stops": { "type": "stop", "stopwords": ["a", "a1"] },
        "none": { "type": "pattern_replace", "pattern": "[a1]", "replacement": "" },
    });
    let names: Vec<String> = filter.as_object().unwrap().keys().cloned().collect();
    let some = names.iter().map(|name| (name.clone(), vec!["lowercase", "asciifolding", name.as_str()]));
    let some = some.chain([("lower".to_string(), vec!["lowercase"]), ("nothing".to_string(), vec![])]);
    let chains: Vec<(String, Vec<&str>)> = some.collect();
    let mut analyzers = serde_json::Map::new();
    for (name, filters) in &chains {
        for tokenizer in ["keyword", "standard"] {
            let analyzer = json!({ "tokenizer": tokenizer, "filter": filters });
            analyzers.insert(format!("{tokenizer}_{name}"), analyzer);
        }
    }
    let r = registry(json!({ "filter": filter, "analyzer": analyzers.clone() }));
    let letters = ["a", "1", "-", " ", "'s", "A", "\u{e9}", "\u{130}", "\u{2019}", "\u{4e2d}"];
    let texts = (0..1000).map(|n| {
        let digits = [n / 100, n / 10 % 10, n % 10];
        digits.iter().map(|digit| letters[*digit]).collect::<String>()
    });
    let long = [
        "a".repeat(MAX_WORD),
        "a".repeat(MAX_WORD + 1),
        "\u{130}".repeat(MAX_WORD / 3),
        "\u{130}".repeat(MAX_WORD / 2),
    ];
    let texts: Vec<String> = texts.chain(long).chain([String::new(), "a".into(), "-".into()]).collect();
    for name in analyzers.keys() {
        let analyzer = r.analyzer(name).unwrap();
        for text in &texts {
            let words = analyzer.words(text);
            assert_eq!(analyzer.has_words(text), !words.is_empty(), "{name}: {text:?}");
        }
    }
    assert!(!r.analyzer("keyword_all").unwrap().has_words("-"));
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
    let tokens = r.analyzer("sizes").unwrap().words_in_place(text);
    let slices: Vec<&str> = tokens.iter().map(|t| &text[t.start..t.end]).collect();
    assert_eq!(slices, ["a", "1-1/2\"", "valve"]);
}

/// Where words are is told the same way as by `_analyze`, which counts in
/// UTF-16 units.
#[test]
fn words_are_in_the_same_place_for_all() {
    let r = registry(json!({
        "char_filter": {
            "letters": { "type": "mapping", "mappings": ["ph => f", "x =>", "ß => ss", "& => and", "😀 => smile"] },
            "ends": { "type": "pattern_replace", "pattern": "ies\\b", "replacement": "y" }
        },
        "filter": { "parts": { "type": "word_delimiter_graph" } },
        "analyzer": {
            "marked_up": { "tokenizer": "standard", "char_filter": ["html_strip", "letters", "ends"] },
            "parts": { "tokenizer": "whitespace", "char_filter": ["ends"], "filter": ["parts"] }
        }
    }));
    let pieces = [
        "Caf&eacute; ",
        "r&eacute;sum&eacute; ",
        "<b>bold</b> ",
        "graph ",
        "boxx ",
        "part",
        "ies ",
        "straße ",
        "😀 ",
        "&#x1F600;b ",
        "Fish &amp; Chips ",
        "é",
        "x",
        " ",
        "wi-fi ",
        "PowerShot ",
        "ha-ha ",
        "parties-x2 ",
    ];
    let mut seed = 7u64;
    for length in (0..60).chain([400, 401]) {
        let text: String = (0..length)
            .map(|_| {
                seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                pieces[(seed >> 33) as usize % pieces.len()]
            })
            .collect();
        for name in ["marked_up", "parts"] {
            let analyzer = r.analyzer(name).unwrap();
            let units = |at: usize| text[..at].encode_utf16().count();
            let words = analyzer.words_in_place(&text).into_iter();
            let words: Vec<_> = words.map(|word| (word.text, units(word.start), units(word.end))).collect();
            let shown =
                analyzer.analyze(std::slice::from_ref(&text), &Limits::default()).unwrap().tokens.into_iter();
            let shown: Vec<_> = shown.map(|token| (token.text, token.start, token.end)).collect();
            assert_eq!(words, shown, "{name}: {text}");
        }
    }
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
    let indexed: Vec<String> = search.words("Push Fit vlv").into_iter().map(|t| t.text).collect();
    assert_eq!(indexed, ["push", "fit", "vlv"]);
    let phrase =
        |words: &[&str]| words.iter().enumerate().map(|(i, w)| (i, w.to_string())).collect::<Vec<_>>();
    assert_eq!(
        search.analyze_query("brass Push Fit vlv", 100).unwrap(),
        [
            Piece::Word { position: 0, text: "brass".into() },
            Piece::Any {
                position: 1,
                length: 2,
                alternatives: vec![
                    phrase(&["push", "fit"]),
                    phrase(&["sharkbite"]),
                    phrase(&["push", "to", "connect"])
                ]
            },
            Piece::Any { position: 3, length: 1, alternatives: vec![phrase(&["valve"])] },
        ]
    );
    // The longest rule wins.
    assert!(matches!(&search.analyze_query("push to connect", 100).unwrap()[..], [Piece::Any { .. }]));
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
    assert!(
        broken(json!({ "analyzer": { "a": { "tokenizer": "nope" } } }))
            .contains("tokenizer under name [nope]")
    );
    assert!(
        broken(json!({ "analyzer": { "a": { "tokenizer": "standard", "filter": ["nope"] } } }))
            .contains("filter under name [nope]")
    );
    assert!(
        broken(json!({ "analyzer": { "a": { "filter": ["lowercase"] } } }))
            .contains("must be configured with a tokenizer")
    );
    assert!(
        broken(json!({ "char_filter": { "c": { "type": "pattern_replace", "pattern": "(" } },
                           "analyzer": { "a": { "tokenizer": "standard", "char_filter": ["c"] } } }))
        .contains("invalid pattern")
    );
}

/// Each stem is what Lucene 10.5 gives for the word.
#[test]
fn english_stems() {
    let text = "couplings unions schedules conditioning fittings galvanized unthreaded crosses calories \
                flies aided aging happily militarily capacity flexibility productivity resignation \
                complication definition organizer carrier bibliographical optimal injunctive determinative \
                disappearance adherence efficiency compensable canonic darkness terrorism agreement baggers \
                heuristically probably relational generously analogy dying kitty's added skis";
    let stems = |filter: Value| {
        let r = registry(json!({
            "filter": { "stems": filter },
            "analyzer": { "stemmed": { "tokenizer": "whitespace", "filter": ["stems"] } }
        }));
        words(&r, "stemmed", text).join(" ")
    };
    let named = |language: &str| stems(json!({ "type": "stemmer", "language": language }));
    assert_eq!(
        named("light_english"),
        "coupling union schedule condition fitting galvanize unthreaded cross calorie flies \
         aid age happily military capacity flexible productivity resignation complication \
         definition organize carrier bibliography optimum injunction determine disappearance \
         adherence efficiency compensate canonical dark terrorism agreement bag heuristic \
         probably relational generous analogy die kitty's add ski"
    );
    assert_eq!(
        named("english"),
        "coupl union schedul condit fit galvan unthread cross calori fli aid ag happili \
         militarili capac flexibl product resign complic definit organ carrier bibliograph \
         optim injunct determin disappear adher effici compens canon dark terror agreement \
         bagger heurist probabl relat gener analog dy kitty' ad ski"
    );
    assert_eq!(
        named("porter2"),
        "coupl union schedul condit fit galvan unthread cross calori fli aid age happili \
         militarili capac flexibl product resign complic definit organ carrier bibliograph \
         optim injunct determin disappear adher effici compens canon dark terror agreement \
         bagger heurist probabl relat generous analog die kitti add ski"
    );
    assert_eq!(
        named("minimal_english"),
        "coupling union schedule conditioning fitting galvanized unthreaded crosse calory fly \
         aided aging happily militarily capacity flexibility productivity resignation \
         complication definition organizer carrier bibliographical optimal injunctive \
         determinative disappearance adherence efficiency compensable canonic darkness \
         terrorism agreement bagger heuristically probably relational generously analogy \
         dying kitty' added ski"
    );
    assert_eq!(
        named("possessive_english"),
        "couplings unions schedules conditioning fittings galvanized unthreaded crosses \
         calories flies aided aging happily militarily capacity flexibility productivity \
         resignation complication definition organizer carrier bibliographical optimal \
         injunctive determinative disappearance adherence efficiency compensable canonic \
         darkness terrorism agreement baggers heuristically probably relational generously \
         analogy dying kitty added skis"
    );
    assert_eq!(named("kstem"), named("light_english"));
    assert_eq!(stems(json!({ "type": "snowball" })), named("porter2"));
    assert_eq!(stems(json!({ "type": "stemmer" })), named("english"));
    // Not another stemmer in its place.
    let unknown = AnalysisConfig {
        filter: [("x".to_string(), json!({ "type": "stemmer", "language": "light_klingon" }))].into(),
        analyzer: [("a".to_string(), json!({ "tokenizer": "standard", "filter": ["x"] }))].into(),
        ..Default::default()
    };
    assert!(Registry::new(&unknown).is_err());
}

/// What an index stores of a word that `_analyze` shows in several places.
#[test]
fn an_index_keeps_parts_in_one_place() {
    let r = registry(json!({
        "filter": { "parts": { "type": "word_delimiter_graph", "preserve_original": true } },
        "analyzer": { "a": { "tokenizer": "whitespace", "filter": ["parts"] } }
    }));
    let words = r.analyzer("a").unwrap().words("AB-12 end");
    let placed: Vec<(usize, &str)> = words.iter().map(|t| (t.position, t.text.as_str())).collect();
    assert_eq!(placed, [(0, "AB-12"), (0, "AB"), (0, "12"), (1, "end")]);
    // Only who wants to know where they are is told of all of them.
    let analyzer = r.analyzer("a").unwrap();
    assert_eq!(analyzer.words("ha-ha").len(), 2);
    let words = analyzer.words_in_place("ha-ha");
    let places: Vec<_> = words.iter().map(|t| (t.position, t.text.as_str(), t.start..t.end)).collect();
    assert_eq!(places, [(0, "ha-ha", 0..5), (0, "ha", 0..2), (0, "ha", 3..5)]);
    // Longer than a term may be.
    assert!(r.analyzer("keyword").unwrap().words(&"x".repeat(MAX_WORD + 1)).is_empty());
    // An empty value is one word nevertheless.
    assert_eq!(r.analyzer("keyword").unwrap().words("").len(), 1);
}

fn custom(r: &Registry, tokenizer: &str, filters: Value) -> Result<crate::Analyzer, ruskdb_common::Error> {
    let filters = filters.as_array().unwrap();
    r.custom(&Custom { tokenizer: Some(&tokenizer.into()), char_filters: &[], filters })
}

#[test]
fn several_values_and_every_step() {
    let r = Registry::global(SynonymSets::default());
    let analyzer =
        custom(&r, "whitespace", json!(["lowercase", { "type": "stop", "stopwords": ["b"] }])).unwrap();
    let texts = ["A b".to_string(), "C".to_string()];
    let limits = Limits::default();
    // A gap keeps phrases from reaching over from one value to the next.
    let place = |t: &crate::Shown| (t.text.clone(), t.position, t.start, t.end);
    let tokens = analyzer.analyze(&texts, &limits).unwrap().tokens;
    assert_eq!(
        tokens.iter().map(place).collect::<Vec<_>>(),
        [("a".into(), 0, 0, 1), ("c".into(), 102, 4, 5)]
    );

    let steps = analyzer.explain(&texts, &limits).unwrap();
    assert_eq!(steps.tokenizer.name, "whitespace");
    let words = |stage: &crate::Stage| stage.tokens.iter().map(|t| t.text.clone()).collect::<Vec<_>>();
    assert_eq!(words(&steps.tokenizer), ["A", "b", "C"]);
    let filters: Vec<_> = steps.filters.iter().map(|stage| (stage.name.as_str(), words(stage))).collect();
    assert_eq!(
        filters,
        [
            ("lowercase", vec!["a".into(), "b".into(), "c".into()]),
            ("__anonymous__stop", vec!["a".into(), "c".into()])
        ]
    );

    let few = Limits { tokens: 1, chars: 3 };
    assert!(analyzer.analyze(&texts, &few).unwrap_err().to_string().contains("maximum of [1]"));
    let long = ["four".to_string()];
    assert!(analyzer.analyze(&long, &few).unwrap_err().to_string().contains("maximum of [3]"));
}

#[test]
fn words_are_counted_without_being_made() {
    let r = registry(json!({
        "filter": { "own_stop": { "type": "stop", "stopwords": ["the"] },
                    "pairs": { "type": "shingle" } },
        "char_filter": { "joins": { "type": "mapping", "mappings": ["- => "] } },
        "analyzer": {
            "pairs": { "tokenizer": "standard", "filter": ["lowercase", "asciifolding", "pairs"] },
            "spaced": { "tokenizer": "whitespace", "filter": ["uppercase"] },
            "stopped": { "tokenizer": "standard", "filter": ["lowercase", "own_stop"] },
            "joined": { "tokenizer": "standard", "char_filter": ["joins"] },
        },
    }));
    let long = format!("a {} b", "word".repeat(100));
    let wide = format!("a {} b", "\u{0130}".repeat(120));
    let texts = ["", " , ", "The 3/4-in. brass T-fitting", "\u{65e5}\u{672c} caf\u{e9}", &long, &wide];
    for analyzer in ["standard", "pairs", "spaced", "stopped", "joined"] {
        let analyzer = r.analyzer(analyzer).unwrap();
        for text in texts {
            assert_eq!(analyzer.count_words(text), analyzer.words(text).len(), "{text}");
        }
    }
}

/// A short request must not be able to use up the memory of a node.
#[test]
fn a_flood_of_tokens_is_refused() {
    let limits = GramLimits { ngram: 100_000, shingle: 3 };
    let r = Registry::for_requests(&AnalysisConfig::default(), limits, SynonymSets::default());
    let grams = json!([{ "type": "ngram", "min_gram": 1, "max_gram": 100_000 }]);
    let analyzer = custom(&r, "keyword", grams).unwrap();
    let limits = Limits { tokens: usize::MAX, chars: usize::MAX };
    let error = analyzer.analyze(&["x".repeat(100_000)], &limits).unwrap_err();
    assert!(error.to_string().contains("too much memory"), "{error}");
}

#[test]
fn scripts() {
    let r = Registry::global(SynonymSets::default());
    let kept = |script: &str, text: &str| -> Result<String, String> {
        let filter = json!([{ "type": "predicate_token_filter", "script": { "source": script } }]);
        let analyzer = custom(&r, "standard", filter).map_err(|e| e.to_string())?;
        let tokens = analyzer.analyze(&[text.to_string()], &Limits::default()).unwrap().tokens;
        Ok(tokens.into_iter().map(|t| t.text).collect::<Vec<_>>().join(" "))
    };
    let text = "one 22 three 😀 five";
    for (script, expected) in [
        ("token.position % 2 == 0", "one three five"),
        ("token.type == '<NUM>' || token.term.length() > 4", "22 three"),
        (
            "return !(token.getTerm().toString().startsWith('t')) && token.isKeyword() == false;",
            "one 22 😀 five",
        ),
        ("token.startOffset >= 7 && token.endOffset < 17", "three 😀"),
        ("token.positionIncrement == 1 && token.positionLength == 1", text),
    ] {
        assert_eq!(kept(script, text), Ok(expected.to_string()), "{script}");
    }
    // Refused, not misread.
    for script in ["token.nope", "token.position", "int x = 1; return true", "doc['a'].value == 1", "'a"] {
        assert!(kept(script, text).unwrap_err().contains("cannot compile script"), "{script}");
    }
    let filter = json!([{ "type": "condition", "filter": ["uppercase"], "script": { "source": "token.position == 1" } }]);
    let analyzer = custom(&r, "standard", filter).unwrap();
    let tokens = analyzer.words("a b c");
    assert_eq!(tokens.iter().map(|t| t.text.as_str()).collect::<Vec<_>>(), ["a", "B", "c"]);
}

/// A new index is checked in full; one that exists is opened as it is.
#[test]
fn new_indexes_are_checked() {
    let refused = |analysis: Value| {
        let config: AnalysisConfig = serde_json::from_value(analysis).unwrap();
        assert!(Registry::new(&config).is_ok());
        Registry::strict(&config, GramLimits::default()).err().map(|e| e.to_string()).unwrap_or_default()
    };
    let grams = json!({ "type": "ngram", "min_gram": 1, "max_gram": 5 });
    for (analysis, reason) in [
        (json!({ "filter": { "f": { "type": "nope" } } }), "Unknown filter type [nope] for [f]"),
        (json!({ "filter": { "f": { "min": 1 } } }), "filter [f] must specify"),
        (json!({ "tokenizer": { "t": grams } }), "[index.max_ngram_diff]"),
        (
            json!({ "filter": { "f": { "type": "shingle", "max_shingle_size": 9 } } }),
            "[index.max_shingle_diff]",
        ),
        (json!({ "filter": { "f": { "type": "hunspell", "locale": "en" } } }), "[hunspell] is not supported"),
        (json!({ "filter": { "f": { "type": "stop", "stopwords_path": "x" } } }), "stopwords_path: [x]"),
        (
            json!({ "normalizer": { "n": { "type": "custom", "filter": ["porter_stem"] } } }),
            "may not use filter",
        ),
        (json!({ "analyzer": { "_a": { "tokenizer": "standard" } } }), "must not start with '_'"),
    ] {
        let given = refused(analysis.clone());
        assert!(given.contains(reason), "{analysis}: {given}");
    }
    let config = serde_json::from_value(json!({ "tokenizer": { "t": grams } })).unwrap();
    assert!(Registry::strict(&config, GramLimits { ngram: 4, shingle: 3 }).is_ok());
}

/// What the languages of patterns have that Rust's does not, or not alike.
#[test]
fn java_patterns() {
    let replaced = |pattern: &str, flags: &str, text: &str| {
        let pattern = crate::patterns::Pattern::new(pattern, Some(flags)).unwrap();
        let mark = pattern.replacement("<$0>", true).unwrap();
        pattern.replace(text, &mark, true).unwrap_or_else(|| text.to_string())
    };
    for (pattern, flags, text, expected) in [
        (r"\w+", "", "été x1", "é<t>é <x1>"),
        (r"\w+", "UNICODE_CHARACTER_CLASS", "été x1", "<été> <x1>"),
        ("É", "CASE_INSENSITIVE", "É é", "<É> é"),
        ("É", "CASE_INSENSITIVE|UNICODE_CASE", "É é", "<É> <é>"),
        ("a$", "", "a a\n", "a <a>\n"),
        ("^b", "MULTILINE", "a\rb", "a\r<b>"),
        ("a.b", "", "a\rb", "a\rb"),
        ("a.b", "UNIX_LINES", "a\rb", "<a\rb>"),
        ("a.c", "LITERAL", "abc a.c", "abc <a.c>"),
        (r"(\w)\1", "", "hello", "he<ll>o"),
        (r"[a-z&&[^aeiou]]+", "", "stream", "<str>ea<m>"),
        (r"\p{Lower}+", "", "aBc", "<a>B<c>"),
        ("x*", "", "axb", "<>a<x><>b<>"),
    ] {
        assert_eq!(replaced(pattern, flags, text), expected, "{pattern} with {flags}");
    }
    assert!(crate::patterns::Pattern::new("a", Some("CANON_EQ")).is_err());
    assert!(crate::patterns::Pattern::new("(a", None).is_err());
}

/// Parts of words, as in wildcard queries, go only through what a
/// normalizer could have. Elasticsearch says the same of each.
#[test]
fn parts_of_words() {
    let r = registry(json!({
        "char_filter": { "and": { "type": "mapping", "mappings": ["& => and"] } },
        "filter": { "articles": { "type": "elision", "articles": ["l"] } },
        "analyzer": { "f": {
            "tokenizer": "standard", "char_filter": ["html_strip", "and"],
            "filter": ["uppercase", "asciifolding", "articles", "porter_stem"]
        } }
    }));
    let part = "L'ÉtÉß&I١";
    for (analyzer, expected) in [
        ("f", "L'ETEssANDI١"),
        ("english", "l'étéß&i١"),
        ("french", "étéß&i١"),
        ("german", "l'étéss&i١"),
        ("arabic", "l'étéß&i1"),
        ("turkish", "l'étéß&ı١"),
        ("whitespace", part),
    ] {
        assert_eq!(r.analyzer(analyzer).unwrap().fold(part), expected, "{analyzer}");
    }
}

/// Markup that is not finished.
#[test]
fn broken_html() {
    let r = Registry::global(SynonymSets::default());
    let filters = [json!("html_strip")];
    let definition = Custom { tokenizer: Some(&json!("keyword")), char_filters: &filters, filters: &[] };
    let analyzer = r.custom(&definition).unwrap();
    for (text, expected) in [
        ("pipe <b", "pipe "),
        ("pipe </b", "pipe "),
        ("pipe <b title", "pipe <b title"),
        ("pipe <!-- never closed", "pipe "),
        ("1 < 2 > 0 & more", "1 < 2 > 0 & more"),
        ("a&nosuch;b &amp", "a&nosuch;b &"),
    ] {
        let tokens = analyzer.analyze(&[text.to_string()], &Limits::default()).unwrap().tokens;
        assert_eq!(tokens[0].text, expected, "{text}");
    }
}

#[test]
fn documents_with_words_too_long_for_an_index_are_known() {
    let config = json!({
        "filter": { "edges": { "type": "edge_ngram", "min_gram": 1, "max_gram": 4 } },
        "tokenizer": { "wide": { "type": "whitespace", "max_token_length": 40_000 } },
        "analyzer": {
            "lower": { "tokenizer": "keyword", "filter": ["lowercase"] },
            "typing": { "tokenizer": "keyword", "filter": ["edges"] },
            "wide": { "tokenizer": "wide" },
        },
    });
    let config: AnalysisConfig = serde_json::from_value(config).unwrap();
    let (new, old) = (Registry::new(&config).unwrap(), Registry::for_index(&config, true, None).unwrap());
    let lengths = |registry: &Registry, analyzer: &str, text: &str| -> (Vec<usize>, Option<usize>) {
        let analyzer = registry.analyzer(analyzer).unwrap();
        let words = analyzer.words(text).into_iter().map(|word| word.text.len());
        (words.collect(), analyzer.too_long(text).map(|word| word.len()))
    };
    let (fits, over) = ("a".repeat(MAX_WORD), "a".repeat(MAX_WORD + 1));
    assert_eq!(lengths(&new, "lower", &fits), (vec![MAX_WORD], None));
    assert_eq!(lengths(&new, "lower", &over), (vec![], Some(MAX_WORD + 1)));
    // Two bytes that become three.
    assert_eq!(lengths(&new, "lower", &"\u{23a}".repeat(12_000)), (vec![], Some(36_000)));
    assert_eq!(lengths(&new, "wide", &format!("b {over} c")), (vec![1, 1], Some(MAX_WORD + 1)));
    assert_eq!(lengths(&new, "whitespace", &over).1, None);
    assert_eq!(lengths(&new, "typing", &fits), (vec![MAX_WORD], None));
    assert_eq!(lengths(&new, "typing", &over), (vec![4], None));
    for analyzer in ["lower", "typing", "keyword"] {
        assert_eq!(lengths(&old, analyzer, &"a".repeat(255)), (vec![255], None));
        assert_eq!(lengths(&old, analyzer, &"a".repeat(256)), (vec![], None));
        assert_eq!(lengths(&old, analyzer, &over), (vec![], None));
    }
}

/// One value must not hold up a node: what looks far ahead in vain must not
/// do so again and again.
#[test]
fn long_texts_take_no_ages() {
    let r = Registry::global(SynonymSets::default());
    let tokens = |tokenizer: &str, char_filters: &[Value], text: String| {
        let tokenizer = json!(tokenizer);
        let definition = Custom { tokenizer: Some(&tokenizer), char_filters, filters: &[] };
        r.custom(&definition).unwrap().words(&text).len()
    };
    let started = std::time::Instant::now();
    assert_eq!(tokens("standard", &[], "x".repeat(255 << 13)), 1 << 13);
    assert_eq!(tokens("uax_url_email", &[], "x".repeat(255 << 10)), 1 << 10);
    assert_eq!(tokens("standard", &[], "_".repeat(1 << 20)), 0);
    assert_eq!(tokens("classic", &[], "ab-".repeat(1 << 13)), 1 << 13);
    assert_eq!(tokens("keyword", &[json!("html_strip")], format!("a{}", "<?".repeat(100))), 1);
    assert_eq!(tokens("whitespace", &[json!("html_strip")], format!("{} a", "<?".repeat(1 << 18))), 2058);
    assert!(started.elapsed().as_secs() < 60, "{:?}", started.elapsed());
    // Words may begin with as many joiners as leave room for a letter.
    let cut = json!({ "type": "standard", "max_token_length": 4 });
    let analyzer = r.custom(&Custom { tokenizer: Some(&cut), char_filters: &[], filters: &[] }).unwrap();
    let words: Vec<String> = analyzer.words("______ab abcd_____e").into_iter().map(|t| t.text).collect();
    assert_eq!(words, ["___a", "b", "abcd", "___e"]);
}
