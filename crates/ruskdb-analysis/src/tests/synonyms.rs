//! Sets of synonyms, and many or long rules.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use ruskdb_common::{AnalysisConfig, Error, SynonymRules};
use serde_json::{Value, json};

use crate::{
    GramLimits, Limits, Piece, Registry, Shelf, SynonymMap, SynonymSets, SynonymSources, for_searches_only,
    mistake_in_rule, needs_all_of_sets, sets_in,
};

fn config(filter: Value) -> AnalysisConfig {
    serde_json::from_value(json!({
        "filter": { "same": filter, "stop": { "type": "stop", "stopwords": ["baz"] } },
        "analyzer": { "search": { "tokenizer": "standard", "filter": ["lowercase", "stop", "same"] } }
    }))
    .unwrap()
}

fn set(rules: &[&str]) -> Arc<SynonymRules> {
    Arc::new(rules.iter().enumerate().map(|(n, rule)| (format!("{n:03}"), rule.to_string())).collect())
}

fn sets(all: &[(&str, &[&str])]) -> SynonymSets {
    let mut sets = SynonymSets::default();
    for (name, rules) in all {
        sets.insert(name.to_string(), format!("{name} {rules:?}"), set(rules));
    }
    sets
}

/// The words that a query for this text looks for, those for the same place
/// with a `/` between them.
fn query(registry: &Registry, text: &str) -> String {
    let pieces = registry.analyzer("search").unwrap().analyze_query(text, 1000).unwrap();
    let show = |piece: &Piece| match piece {
        Piece::Word { text, .. } => text.clone(),
        Piece::Any { alternatives, .. } => {
            let words = |phrase: &Vec<(usize, String)>| {
                phrase.iter().map(|(_, word)| word.as_str()).collect::<Vec<_>>().join(" ")
            };
            alternatives.iter().map(words).collect::<Vec<_>>().join("/")
        }
    };
    pieces.iter().map(show).collect::<Vec<_>>().join(", ")
}

fn reason(error: Error) -> String {
    match error {
        Error::Problem(problem) => {
            let cause = problem.cause.map(|cause| format!(": {}", cause.reason)).unwrap_or_default();
            format!("{} {} {}{cause}", problem.status, problem.kind, problem.reason)
        }
        other => other.to_string(),
    }
}

#[test]
fn rules_come_from_sets() {
    let filter = json!({ "type": "synonym_graph", "synonyms_set": ["a", "gone", "b"], "updateable": true });
    let config = config(filter);
    let both = sets(&[("a", &["hi, hello there"]), ("b", &["bye => ciao", "a => b => c", "baz, cheers"])]);
    let r = Registry::for_index(&config, false, Some(both)).unwrap();
    // It is lenient, being updateable: a set that is not there and rules that
    // mean nothing are passed over.
    assert_eq!(query(&r, "Hello there, bye baz cheers"), "hello there/hi, ciao, cheers");
    // Without the sets there are no synonyms, and documents have none anyway.
    assert_eq!(query(&Registry::new(&config).unwrap(), "hi bye"), "hi, bye");
    let words = r.analyzer("search").unwrap().words("hi bye");
    assert_eq!(words.iter().map(|word| word.text.as_str()).collect::<Vec<_>>(), ["hi", "bye"]);
    // `_analyze` shows them.
    let shown = |sets: SynonymSets, text: &str| {
        let r = Registry::for_requests(&config, GramLimits::default(), sets);
        let shown = r.analyzer("search").unwrap().analyze(&[text.into()], &Limits::default()).unwrap();
        shown.tokens.iter().map(|token| token.text.as_str()).collect::<Vec<_>>().join(" ")
    };
    assert_eq!(shown(sets(&[("b", &["bye => ciao"])]), "bye"), "ciao");
    // Rules go by their ids, as if they were all in one set.
    let two = sets(&[("a", &["x, a0", "x, a1"]), ("b", &["x, b0", "x, b1"])]);
    assert_eq!(shown(two, "x"), "a0 b0 a1 b1 x");
}

#[test]
fn what_is_not_lenient_needs_all_of_its_sets() {
    let filter = |lenient: bool| {
        config(json!({
            "type": "synonym", "synonyms_set": "a", "updateable": true, "lenient": lenient,
        }))
    };
    let check = |lenient: bool, there: &[(&str, &[&str])]| {
        Registry::check_sets(&filter(lenient), sets(there)).err().map(reason)
    };
    assert_eq!(check(false, &[]).unwrap(), "404 resource_not_found_exception synonyms sets [a] not found");
    let bad = check(false, &[("a", &["x, y", "foo, baz"])]).unwrap();
    assert!(bad.contains("[a] synonyms_sets") && bad.contains("line 2"), "{bad}");
    assert_eq!(check(false, &[("a", &["x, y"])]), None);
    assert_eq!(check(true, &[]), None);
    assert!(needs_all_of_sets(&filter(false)) && !needs_all_of_sets(&filter(true)));
}

#[test]
fn sets_are_for_searches_only() {
    let strict = |filter: Value| Registry::strict(&config(filter), GramLimits::default()).err().map(reason);
    let refused = strict(json!({ "type": "synonym", "synonyms_set": "a" })).unwrap();
    assert!(refused.contains("supported only for search time synonyms"), "{refused}");
    let filter = json!({ "type": "synonym", "synonyms_set": ["b", "a", ""], "updateable": true });
    assert_eq!(strict(filter.clone()), None);
    let many: Vec<String> = (0..101).map(|n| n.to_string()).collect();
    let refused = strict(json!({ "type": "synonym", "synonyms_set": many, "updateable": true })).unwrap();
    assert!(refused.contains("At most 100"), "{refused}");

    let with_sets = config(filter);
    let named: Vec<(String, Vec<String>)> =
        sets_in(&with_sets).into_iter().map(|(set, by)| (set, by.into_iter().collect())).collect();
    assert_eq!(named, [("a".into(), vec!["search".into()]), ("b".into(), vec!["search".into()])]);
    assert_eq!(for_searches_only(&with_sets)["search"], ["same"]);
    let inline = config(json!({ "type": "synonym", "synonyms": ["a, b"], "synonyms_set": "a" }));
    assert!(sets_in(&inline).is_empty() && for_searches_only(&inline).is_empty());
}

#[test]
fn sources_are_counted_whether_used_or_not() {
    let config: AnalysisConfig = serde_json::from_value(json!({
        "filter": {
            "one": { "type": "synonym_graph", "synonyms": ["a, b"] },
            "two": { "type": "synonym_graph", "synonyms_set": ["x", "y"], "updateable": true },
            "three": { "type": "synonym", "synonyms_set": "x" },
            "four": { "type": "synonym", "synonyms_path": "a.txt" },
            "five": { "type": "length", "max": 3 }
        },
        "analyzer": { "a": { "tokenizer": "standard", "filter": ["one", "two"] },
                      "b": { "tokenizer": "standard", "filter": ["one", "four"] } }
    }))
    .unwrap();
    let names = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
    let expected = SynonymSources {
        inline: 1,
        paths: names(&["a.txt"]),
        sets: names(&["x", "y"]),
        with_several_graphs: 1,
    };
    assert_eq!(SynonymSources::of(&config), expected);
}

#[derive(Default)]
struct Kept(Mutex<HashMap<String, Arc<SynonymMap>>>);

impl Shelf for Kept {
    fn get_or_make(&self, key: String, make: &mut dyn FnMut() -> Arc<SynonymMap>) -> Arc<SynonymMap> {
        self.0.lock().unwrap().entry(key).or_insert_with(make).clone()
    }
}

/// Many indexes with the same analyzer and set have its rules once, and those
/// that differ in what matters to the rules do not share them.
#[test]
fn the_same_rules_are_analyzed_once() {
    let shelf = Arc::new(Kept::default());
    let map = |filter: Value, rules: &[&str]| {
        let mut sets = sets(&[("a", rules)]);
        sets.keep_on(shelf.clone());
        let r = Registry::for_index(&config(filter), false, Some(sets)).unwrap();
        r.analyzer("search").unwrap().synonyms().unwrap().clone()
    };
    let filter = json!({ "type": "synonym", "synonyms_set": "a", "updateable": true });
    let first = map(filter.clone(), &["a, b"]);
    assert!(Arc::ptr_eq(&first, &map(filter.clone(), &["a, b"])));
    assert!(!Arc::ptr_eq(&first, &map(filter.clone(), &["a, c"])));
    let mut other = filter;
    other["expand"] = false.into();
    assert!(!Arc::ptr_eq(&first, &map(other, &["a, b"])));
}

#[test]
fn many_and_long_rules_take_little() {
    let filter = json!({ "type": "synonym", "synonyms_set": "a", "updateable": true });
    let map = |rules: Vec<String>| {
        let mut sets = SynonymSets::default();
        let rules = rules.into_iter().enumerate().map(|(n, rule)| (n.to_string(), rule)).collect();
        sets.insert("a".into(), "1".into(), Arc::new(rules));
        Registry::for_index(&config(filter.clone()), false, Some(sets)).unwrap()
    };
    // A rule with ten thousand words that all stand for each other is kept
    // once, not once for each of them.
    let all: Vec<String> = (0..10_000).map(|n| format!("w{n}")).collect();
    let r = map(vec![all.join(", ")]);
    let analyzer = r.analyzer("search").unwrap();
    assert!(analyzer.synonyms().unwrap().bytes() < 4_000_000);
    assert!(analyzer.analyze_query("w7", 1024).is_none(), "too many words for one query");
    let pieces = analyzer.analyze_query("w7", 10_000).unwrap();
    assert!(matches!(&pieces[..], [Piece::Any { alternatives, .. }] if alternatives.len() == 10_000));

    // The longest rule counts, and one that is too long is none.
    let long = |words: usize| (0..words).map(|n| format!("l{n}")).collect::<Vec<_>>().join(" ");
    let r =
        map(vec![format!("{} => short", long(200)), format!("{} => no", long(300)), "l0 l1 => two".into()]);
    assert_eq!(query(&r, &long(200)), "short");
    assert_eq!(query(&r, "l0 l1 l3"), "two, l3");
}

#[test]
fn rules_that_cannot_be_meant() {
    for good in ["a, b", "a", "a b => c, d", "é => 水", "a\\,b, c", "# a", "a=b", "a,b,"] {
        assert_eq!(mistake_in_rule(good), None, "{good}");
    }
    for (bad, why) in [
        ("", "[synonyms] field can't be empty"),
        ("a => b => c", "More than one explicit mapping specified in the same synonyms rule: [a => b => c]"),
        ("a, , b", "Incorrect syntax for [synonyms]: [a, , b]"),
        (" ", "Incorrect syntax for [synonyms]: [ ]"),
    ] {
        assert_eq!(mistake_in_rule(bad).as_deref(), Some(why), "{bad}");
    }
}
