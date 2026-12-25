//! Texts and definitions of our own, with what Elasticsearch 9.6 makes of
//! them: each token with its position, its offsets and, if it is more than
//! one, the number of positions it takes up.

use serde_json::{Value, json};

use crate::{Custom, Limits, Registry, Stage, SynonymSets};

fn show(stage: &Stage) -> String {
    let show = |token: &crate::Shown| {
        let length = if token.length > 1 { format!("+{}", token.length) } else { String::new() };
        format!("{}@{}[{}-{}]{length}", token.text, token.position, token.start, token.end)
    };
    stage.tokens.iter().map(show).collect::<Vec<_>>().join(" | ")
}

/// What a request with these parts returns.
fn analyze(definition: &Value, text: &str) -> String {
    let list = |key: &str| definition[key].as_array().cloned().unwrap_or_default();
    let (char_filters, filters) = (list("char_filter"), list("filter"));
    let custom =
        Custom { tokenizer: definition.get("tokenizer"), char_filters: &char_filters, filters: &filters };
    let analyzer = Registry::global(SynonymSets::default()).custom(&custom).unwrap();
    show(&analyzer.analyze(&[text.to_string()], &Limits::default()).unwrap())
}

fn check(cases: Vec<(Value, &str, &str)>) {
    for (definition, text, expected) in cases {
        assert_eq!(analyze(&definition, text), expected, "{definition} on {text:?}");
    }
}

#[test]
fn tokenizers() {
    check(vec![
        (
            json!({"tokenizer": "standard"}),
            "Ball-valve 1.5\" O'Neil's 2,000psi a_b x.y.z 5:30",
            "Ball@0[0-4] | valve@1[5-10] | 1.5@2[11-14] | O'Neil's@3[16-24] | 2,000psi@4[25-33] | a_b@5[34-37] | x.y.z@6[38-43] | 5@7[44-45] | 30@8[46-48]",
        ),
        (
            json!({"tokenizer": "standard"}),
            "ｶﾀｶﾅ カタカナ 東京 ひらがな 한국어 नमस्ते 👩‍🔧 🇨🇦 é",
            "ｶﾀｶﾅ@0[0-4] | カタカナ@1[5-9] | 東@2[10-11] | 京@3[11-12] | ひ@4[13-14] | ら@5[14-15] | が@6[15-16] | な@7[16-17] | 한국어@8[18-21] | नमस्ते@9[22-28] | 👩‍🔧@10[29-34] | 🇨🇦@11[35-39] | é@12[40-42]",
        ),
        (
            json!({"tokenizer": {"type": "standard", "max_token_length": 4}}),
            "galvanized pipe",
            "galv@0[0-4] | aniz@1[4-8] | ed@2[8-10] | pipe@3[11-15]",
        ),
        (
            json!({"tokenizer": "uax_url_email"}),
            "mail sales@parts.example.com or see https://example.com/a?b=1, example.org",
            "mail@0[0-4] | sales@parts.example.com@1[5-28] | or@2[29-31] | see@3[32-35] | https://example.com/a?b=1,@4[36-62] | example.org@5[63-74]",
        ),
        (
            json!({"tokenizer": "classic"}),
            "I.B.M. AT&T part AB-12/3 joe@example.com www.example.com 東京",
            "I.B.M.@0[0-6] | AT&T@1[7-11] | part@2[12-16] | AB-12/3@3[17-24] | joe@example.com@4[25-40] | www.example.com@5[41-56] | 東@6[57-58] | 京@7[58-59]",
        ),
        (json!({"tokenizer": "whitespace"}), "a b  c\td", "a b@0[0-3] | c@1[5-6] | d@2[7-8]"),
        (
            json!({"tokenizer": "letter"}),
            "O'Neil 3x4cm été",
            "O@0[0-1] | Neil@1[2-6] | x@2[8-9] | cm@3[10-12] | été@4[13-16]",
        ),
        (
            json!({"tokenizer": "lowercase"}),
            "Copper PIPE2 ÉTÉ",
            "copper@0[0-6] | pipe@1[7-11] | été@2[13-16]",
        ),
        (json!({"tokenizer": "keyword"}), "New York", "New York@0[0-8]"),
        (
            json!({"tokenizer": {"type": "ngram", "min_gram": 2, "max_gram": 3, "token_chars": ["letter"]}}),
            "abc-de 1",
            "ab@0[0-2] | abc@1[0-3] | bc@2[1-3] | de@3[4-6]",
        ),
        (
            json!({"tokenizer": {"type": "edge_ngram", "min_gram": 1, "max_gram": 3, "token_chars": ["uppercase_letter", "custom"], "custom_token_chars": "+"}}),
            "AB+CD e",
            "A@0[0-1] | AB@1[0-2] | AB+@2[0-3]",
        ),
        (
            json!({"tokenizer": {"type": "path_hierarchy"}}),
            "/usr/local/lib",
            "/usr@0[0-4] | /usr/local@1[0-10] | /usr/local/lib@2[0-14]",
        ),
        (
            json!({"tokenizer": {"type": "path_hierarchy", "delimiter": ">", "replacement": "/", "skip": 1}}),
            "a>b>c>d",
            "/b@0[1-3] | /b/c@1[1-5] | /b/c/d@2[1-7]",
        ),
        (
            json!({"tokenizer": {"type": "path_hierarchy", "delimiter": ".", "reverse": true}}),
            "www.example.com",
            "www.example.com@0[0-15] | example.com@1[4-15] | com@2[12-15]",
        ),
        (
            json!({"tokenizer": {"type": "pattern", "pattern": "\\s*;\\s*"}}),
            "red ; green;blue ;",
            "red@0[0-3] | green@1[6-11] | blue@2[12-16]",
        ),
        (
            json!({"tokenizer": {"type": "pattern", "pattern": "\"([^\"]*)\"", "group": 1}}),
            "say \"hello\" and \"good bye\"",
            "hello@0[5-10] | good bye@1[17-25]",
        ),
        (
            json!({"tokenizer": {"type": "simple_pattern", "pattern": "[0-9]{3}"}}),
            "fd-786-335-514-x",
            "786@0[3-6] | 335@1[7-10] | 514@2[11-14]",
        ),
        (
            json!({"tokenizer": {"type": "simple_pattern_split", "pattern": "_+"}}),
            "an__underscored_name",
            "an@0[0-2] | underscored@1[4-15] | name@2[16-20]",
        ),
        (
            json!({"tokenizer": {"type": "char_group", "tokenize_on_chars": ["whitespace", "-", "\\n"]}}),
            "one-two three\nfour",
            "one@0[0-3] | two@1[4-7] | three@2[8-13] | four@3[14-18]",
        ),
    ]);
}

#[test]
fn char_filters() {
    check(vec![
        (
            json!({"tokenizer": "keyword", "char_filter": ["html_strip"]}),
            "<p>Tom &amp; <b>Jerry</b>&rsquo;s <!-- x --> <script>1<2</script>show</p>",
            "\nTom & Jerry’s  \nshow\n@0[0-73]",
        ),
        (
            json!({"tokenizer": "standard", "char_filter": [{"type": "html_strip", "escaped_tags": ["b"]}]}),
            "<i>one</i> <b>two</b> &eacute;t&#233;",
            "one@0[3-10] | b@1[12-13] | two@2[14-17] | b@3[19-20] | été@4[22-37]",
        ),
        (
            json!({"tokenizer": "whitespace", "char_filter": [{"type": "mapping", "mappings": ["ph => f", "½ => 1/2", ":) => \\u263a"]}]}),
            "phone ½ 😀 :) end",
            "fone@0[0-5] | 1/2@1[6-7] | 😀@2[8-10] | ☺@3[11-13] | end@4[14-17]",
        ),
        (
            json!({"tokenizer": "standard", "char_filter": [{"type": "pattern_replace", "pattern": "(\\d+)-(?=\\d)", "replacement": "$1_"}]}),
            "no 123-456-789 here",
            "no@0[0-2] | 123_456_789@1[3-14] | here@2[15-19]",
        ),
        (
            json!({"tokenizer": "keyword", "char_filter": [{"type": "pattern_replace", "pattern": "(?<first>[a-z]+) (\\w+)", "replacement": "$2 ${first}", "flags": "CASE_INSENSITIVE"}]}),
            "Hello World",
            "World Hello@0[0-11]",
        ),
    ]);
}

#[test]
fn filters() {
    check(vec![
        (
            json!({"tokenizer": "standard", "filter": ["lowercase"]}),
            "ΟΔΟΣ İzmir ÀB",
            "οδοσ@0[0-4] | izmir@1[5-10] | àb@2[11-13]",
        ),
        (
            json!({"tokenizer": "standard", "filter": [{"type": "lowercase", "language": "greek"}]}),
            "ΟΔΌΣ Άλφα",
            "οδοσ@0[0-4] | αλφα@1[5-9]",
        ),
        (
            json!({"tokenizer": "standard", "filter": [{"type": "lowercase", "language": "turkish"}]}),
            "DIŞ İZMİR",
            "dış@0[0-3] | izmir@1[4-9]",
        ),
        (
            json!({"tokenizer": "standard", "filter": [{"type": "lowercase", "language": "irish"}]}),
            "nAthair tSráid Eire",
            "n-athair@0[0-7] | tsráid@1[8-14] | eire@2[15-19]",
        ),
        (json!({"tokenizer": "standard", "filter": ["uppercase"]}), "straße ﬁn", "STRAßE@0[0-6] | ﬁN@1[7-9]"),
        (
            json!({"tokenizer": "standard", "filter": ["asciifolding"]}),
            "Çelik æther ½ ﬁn",
            "Celik@0[0-5] | aether@1[6-11] | fin@2[14-16]",
        ),
        (
            json!({"tokenizer": "standard", "filter": [{"type": "asciifolding", "preserve_original": true}]}),
            "café bar",
            "cafe@0[0-4] | café@0[0-4] | bar@1[5-8]",
        ),
        (
            json!({"tokenizer": "standard", "filter": ["stop"]}),
            "the end of a pipe",
            "end@1[4-7] | pipe@4[13-17]",
        ),
        (
            json!({"tokenizer": "standard", "filter": [{"type": "stop", "stopwords": ["the", "for"], "ignore_case": true, "remove_trailing": false}]}),
            "The valve for THE",
            "valve@1[4-9] | THE@3[14-17]",
        ),
        (
            json!({"tokenizer": "standard", "filter": [{"type": "keep", "keep_words": ["one", "three"]}]}),
            "one two three",
            "one@0[0-3] | three@2[8-13]",
        ),
        (
            json!({"tokenizer": "standard", "filter": [{"type": "keep_types", "types": ["<NUM>"], "mode": "exclude"}]}),
            "12 pipes 3",
            "pipes@1[3-8]",
        ),
        (
            json!({"tokenizer": "standard", "filter": [{"type": "length", "min": 2, "max": 3}]}),
            "a bc def ghij",
            "bc@1[2-4] | def@2[5-8]",
        ),
        (
            json!({"tokenizer": "standard", "filter": [{"type": "limit", "max_token_count": 2}]}),
            "one two three",
            "one@0[0-3] | two@1[4-7]",
        ),
        (
            json!({"tokenizer": "whitespace", "filter": [{"type": "truncate", "length": 3}]}),
            "abcdef ab",
            "abc@0[0-6] | ab@1[7-9]",
        ),
        (
            json!({"tokenizer": "whitespace", "filter": ["unique"]}),
            "to be or not to be",
            "to@0[0-2] | be@1[3-5] | or@2[6-8] | not@3[9-12]",
        ),
        (
            json!({"tokenizer": "whitespace", "filter": [{"type": "unique", "only_on_same_position": true}]}),
            "to be to",
            "to@0[0-2] | be@1[3-5] | to@2[6-8]",
        ),
        (json!({"tokenizer": "whitespace", "filter": ["reverse"]}), "abc é1", "cba@0[0-3] | 1é@1[4-6]"),
        (json!({"tokenizer": "keyword", "filter": ["trim"]}), "  pipe  ", "pipe@0[0-8]"),
        (
            json!({"tokenizer": "whitespace", "filter": ["apostrophe"]}),
            "İstanbul'dan O'Neil",
            "İstanbul@0[0-12] | O@1[13-19]",
        ),
        (
            json!({"tokenizer": "whitespace", "filter": [{"type": "elision", "articles": ["l", "qu"], "articles_case": true}]}),
            "L'eau qu'il d'or",
            "eau@0[0-5] | il@1[6-11] | d'or@2[12-16]",
        ),
        (json!({"tokenizer": "standard", "filter": ["decimal_digit"]}), "١٢٣ ४५", "123@0[0-3] | 45@1[4-6]"),
        (
            json!({"tokenizer": "standard", "filter": ["cjk_bigram"]}),
            "東京都 ab 京",
            "東京@0[0-2] | 京都@1[1-3] | ab@2[4-6] | 京@3[7-8]",
        ),
        (
            json!({"tokenizer": "standard", "filter": [{"type": "cjk_bigram", "output_unigrams": true, "ignored_scripts": ["hiragana"]}]}),
            "東京都の",
            "東@0[0-1] | 東京@0[0-2]+2 | 京@1[1-2] | 京都@1[1-3]+2 | 都@2[2-3] | の@3[3-4]",
        ),
        (json!({"tokenizer": "keyword", "filter": ["cjk_width"]}), "Ｔｅｓｔ ｶﾞ", "Test ガ@0[0-7]"),
        (
            json!({"tokenizer": "standard", "filter": [{"type": "shingle", "max_shingle_size": 3, "output_unigrams": false, "token_separator": "+"}]}),
            "one two three four",
            "one+two@0[0-7] | one+two+three@0[0-13]+2 | two+three@1[4-13] | two+three+four@1[4-18]+2 | three+four@2[8-18]",
        ),
        (
            json!({"tokenizer": "standard", "filter": [{"type": "stop", "stopwords": ["of"]}, {"type": "shingle", "filler_token": "-"}]}),
            "cup of tea",
            "cup@0[0-3] | cup -@0[0-7]+2 | - tea@1[7-10]+2 | tea@2[7-10]",
        ),
        (
            json!({"tokenizer": "standard", "filter": [{"type": "ngram", "min_gram": 1, "max_gram": 2, "preserve_original": true}]}),
            "abc d",
            "a@0[0-3] | ab@0[0-3] | b@0[0-3] | bc@0[0-3] | c@0[0-3] | abc@0[0-3] | d@1[4-5]",
        ),
        (
            json!({"tokenizer": "standard", "filter": [{"type": "edge_ngram", "min_gram": 2, "max_gram": 3}]}),
            "valve a",
            "va@0[0-5] | val@0[0-5]",
        ),
        (
            json!({"tokenizer": "standard", "filter": [{"type": "edge_ngram", "min_gram": 1, "max_gram": 2, "side": "back"}]}),
            "pipe",
            "e@0[0-4] | pe@0[0-4]",
        ),
        (
            json!({"tokenizer": "standard", "filter": [{"type": "common_grams", "common_words": ["the", "of"]}]}),
            "end of the pipe",
            "end@0[0-3] | end_of@0[0-6]+2 | of@1[4-6] | of_the@1[4-10]+2 | the@2[7-10] | the_pipe@2[7-15]+2 | pipe@3[11-15]",
        ),
        (
            json!({"tokenizer": "standard", "filter": [{"type": "common_grams", "common_words": ["the", "of"], "query_mode": true}]}),
            "end of the pipe",
            "end_of@0[0-6] | of_the@1[4-10] | the_pipe@2[7-15]",
        ),
        (
            json!({"tokenizer": "whitespace", "filter": ["word_delimiter"]}),
            "PowerShot-500 wi-fi's SD42x",
            "Power@0[0-5] | Shot@1[5-9] | 500@2[10-13] | wi@3[14-16] | fi@4[17-19] | SD@5[22-24] | 42@6[24-26] | x@7[26-27]",
        ),
        (
            json!({"tokenizer": "whitespace", "filter": [{"type": "word_delimiter", "catenate_all": true, "preserve_original": true}]}),
            "wi-fi 4-5",
            "wi-fi@0[0-5] | wi@0[0-2] | wifi@0[0-5] | fi@1[3-5] | 4-5@2[6-9] | 4@2[6-7] | 45@2[6-9] | 5@3[8-9]",
        ),
        (
            json!({"tokenizer": "whitespace", "filter": [{"type": "word_delimiter_graph", "catenate_words": true, "preserve_original": true}]}),
            "Super-Duper-XL500 a",
            "Super-Duper-XL500@0[0-17]+4 | SuperDuperXL@0[0-14]+3 | Super@0[0-5] | Duper@1[6-11] | XL@2[12-14] | 500@3[14-17] | a@4[18-19]",
        ),
        (
            json!({"tokenizer": "whitespace", "filter": [{"type": "word_delimiter_graph", "type_table": ["% => DIGIT", "- => ALPHA"], "split_on_numerics": false}]}),
            "50% a-b/c",
            "50%@0[0-3] | a-b@1[4-7] | c@2[8-9]",
        ),
        (
            json!({"tokenizer": "keyword", "filter": [{"type": "pattern_capture", "patterns": ["(\\w+)@", "([a-z]+)\\."]}]}),
            "john@mail.example.com",
            "john@mail.example.com@0[0-21] | john@0[0-21] | mail@0[0-21] | example@0[0-21]",
        ),
        (
            json!({"tokenizer": "whitespace", "filter": [{"type": "pattern_replace", "pattern": "(\\d)", "replacement": "<$1>", "all": false}]}),
            "a12 b",
            "a<1>2@0[0-3] | b@1[4-5]",
        ),
        (
            json!({"tokenizer": "standard", "filter": ["keyword_repeat", {"type": "stemmer", "language": "english"}, "remove_duplicates"]}),
            "jumping fox",
            "jumping@0[0-7] | jump@0[0-7] | fox@1[8-11]",
        ),
        (
            json!({"tokenizer": "whitespace", "filter": [{"type": "keyword_marker", "keywords_pattern": ".*ing"}, "porter_stem"]}),
            "piping pipes",
            "piping@0[0-6] | pipe@1[7-12]",
        ),
        (
            json!({"tokenizer": "whitespace", "filter": [{"type": "stemmer_override", "rules": ["mice, geese => mouse", "ran => run"]}, "porter_stem"]}),
            "mice ran runs",
            "mouse@0[0-4] | run@1[5-8] | run@2[9-13]",
        ),
        (
            json!({"tokenizer": "whitespace", "filter": ["fingerprint"]}),
            "to be or not to be",
            "be not or to@0[0-18]",
        ),
        (
            json!({"tokenizer": "whitespace", "filter": [{"type": "fingerprint", "separator": "+", "max_output_size": 5}]}),
            "to be or not",
            "",
        ),
        // A word that has lost all its letters takes up a place all the same.
        (
            json!({"tokenizer": "whitespace", "filter": [{"type": "pattern_replace", "pattern": "[^a-z]", "replacement": ""}, {"type": "fingerprint", "max_output_size": 5}]}),
            "c 1 b & a",
            "",
        ),
        (
            json!({"tokenizer": "whitespace", "filter": [{"type": "multiplexer", "filters": ["lowercase", "lowercase, porter_stem"]}]}),
            "Pipes END",
            "Pipes@0[0-5] | pipes@0[0-5] | pipe@0[0-5] | END@1[6-9] | end@1[6-9]",
        ),
        (
            json!({"tokenizer": "whitespace", "filter": [{"type": "dictionary_decompounder", "word_list": ["kupfer", "rohr", "ohr"]}]}),
            "Kupferrohr",
            "Kupferrohr@0[0-10] | rohr@0[0-10]",
        ),
        (
            json!({"tokenizer": "whitespace", "filter": ["delimited_payload"]}),
            "pipe|2 end",
            "pipe@0[0-6] | end@1[7-10]",
        ),
        (
            json!({"tokenizer": "whitespace", "filter": [{"type": "synonym", "synonyms": ["faucet, tap", "pvc => plastic pipe"]}]}),
            "pvc tap x",
            "plastic@0[0-3] | tap@1[4-7] | pipe@1[4-7] | faucet@1[4-7] | x@2[8-9]",
        ),
        (
            json!({"tokenizer": "whitespace", "filter": [{"type": "synonym_graph", "synonyms": ["tv, television set"]}]}),
            "old tv stand",
            "old@0[0-3] | television@1[4-6] | tv@1[4-6]+2 | set@2[4-6] | stand@3[7-12]",
        ),
        (
            json!({"tokenizer": "whitespace", "filter": [{"type": "synonym_graph", "synonyms": ["tv, television set"]}, "flatten_graph"]}),
            "old tv stand",
            "old@0[0-3] | television@1[4-6] | tv@1[4-6]+2 | set@2[4-6] | stand@3[7-12]",
        ),
        (json!({"tokenizer": "standard", "filter": ["classic"]}), "it's", "it's@0[0-4]"),
        (json!({"tokenizer": "classic", "filter": ["classic"]}), "it's I.B.M.", "it@0[0-4] | IBM@1[5-11]"),
        (json!({"tokenizer": "keyword", "filter": ["arabic_normalization"]}), "كِتَابٌ", "كتاب@0[0-7]"),
        (json!({"tokenizer": "keyword", "filter": ["persian_normalization"]}), "كتاب هاي", "كتاب هاي@0[0-8]"),
        (
            json!({"tokenizer": "keyword", "filter": ["german_normalization"]}),
            "Größe Fuesse",
            "Grosse Fusse@0[0-12]",
        ),
        (
            json!({"tokenizer": "keyword", "filter": ["scandinavian_normalization"]}),
            "blåbærsyltetöj aa",
            "blåbærsyltetøj å@0[0-17]",
        ),
        (
            json!({"tokenizer": "keyword", "filter": ["scandinavian_folding"]}),
            "räksmörgås ØL",
            "raksmorgas OL@0[0-13]",
        ),
        (
            json!({"tokenizer": "keyword", "filter": ["serbian_normalization"]}),
            "Београд Čačak đak",
            "Бeograd Čacak djak@0[0-17]",
        ),
        (
            json!({"tokenizer": "keyword", "filter": ["indic_normalization", "hindi_normalization"]}),
            "हिन्दी ज़रूर",
            "हिंदि जरुर@0[0-12]",
        ),
        (json!({"tokenizer": "keyword", "filter": ["bengali_normalization"]}), "কারণ", "কারন@0[0-4]"),
        (json!({"tokenizer": "keyword", "filter": ["sorani_normalization"]}), "كوردي", "کوردی@0[0-5]"),
    ]);
}

/// The analyzer of each language on a few words with an ending.
#[test]
fn languages() {
    let registry = Registry::global(SynonymSets::default());
    for (language, text, expected) in [
        ("arabic", "الكتب الجديدة في المكتبة", "كتب جديد مكتب"),
        ("armenian", "գրքերը և տները", "գրքերը տները"),
        ("basque", "etxeak eta liburuak", "etxe liburu"),
        ("bengali", "বইগুলো এবং বাড়ির", "বই এবং বারির"),
        ("brazilian", "as válvulas e tubulações novas", "valvul tubul nov"),
        ("bulgarian", "книгите и къщите", "книг къщи"),
        ("catalan", "l'aigua de les cases noves", "aigu case nov"),
        ("cjk", "東京の水 pipe fitting", "東京 京の の水 pipe fitting"),
        ("czech", "nové trubky a ventily", "trubk ventil"),
        ("danish", "de nye huse og rørene", "nye hus rør"),
        ("dutch", "de nieuwe huizen en kranen", "nieuw huiz kran"),
        ("english", "the plumber's new fittings", "plumber new fit"),
        ("estonian", "uued torud ja majad", "uued toru maja"),
        ("finnish", "uudet talot ja putket", "uude talo putk"),
        ("french", "l'eau des nouvelles maisons", "eau nouvel maison"),
        ("galician", "as novas casas e válvulas", "nov cas valvul"),
        ("german", "die neuen Häuser und Rohre", "neu haus rohr"),
        ("greek", "Οι νέοι σωλήνες", "νε σωλην"),
        ("hindi", "नई किताबें और घरों", "नइ किताब घर"),
        ("hungarian", "az új házak és csövek", "ház csöv"),
        ("indonesian", "rumah dan pipa mereka diperbaiki", "rumah pipa baik"),
        ("irish", "an t-uisce agus na píopaí b'fhearr", "uisce píopaí fearr"),
        ("italian", "l'acqua delle case nuove", "acqua case nuove"),
        ("latvian", "jaunās mājas un caurules", "jaun māj caurul"),
        ("lithuanian", "nauji namai ir vamzdžiai", "nauj nam vamzd"),
        ("norwegian", "de nye husene og rørene", "nye hus rør"),
        ("persian", "کتاب‌ها و خانه‌های نو", "كتاب خانه نو"),
        ("portuguese", "as válvulas e tubulações novas", "valvul tubulaca nova"),
        ("romanian", "casele noi şi ţevile", "cas țev"),
        ("russian", "новые дома и трубы", "нов дом труб"),
        ("serbian", "нове куће и цеви", "nov kuc cev"),
        ("sorani", "کتێبەکان و ماڵەکان", "کتێب ماڵە"),
        ("spanish", "las válvulas y tuberías nuevas", "valvul tuberi nuev"),
        ("swedish", "de nya husen och rören", "nya hus rör"),
        ("turkish", "İstanbul'un yeni evleri ve boruları", "istanbul ye ev boru"),
    ] {
        let stage = registry.analyzer(language).unwrap().analyze(&[text.to_string()], &Limits::default());
        let words: Vec<String> = stage.unwrap().tokens.into_iter().map(|token| token.text).collect();
        assert_eq!(words.join(" "), expected, "{language}");
    }
}

#[test]
fn built_in_analyzers_with_options() {
    for (definition, text, expected) in [
        (
            json!({"type": "standard", "stopwords": "_english_", "max_token_length": 6}),
            "The galvanized pipe",
            "galvan@1[4-10] | ized@2[10-14] | pipe@3[15-19]",
        ),
        (json!({"type": "simple"}), "It's 2 Pipes", "it@0[0-2] | s@1[3-4] | pipes@2[7-12]"),
        (json!({"type": "stop", "stopwords": ["pipe"]}), "A pipe end", "a@0[0-1] | end@2[7-10]"),
        (
            json!({"type": "pattern", "pattern": "\\d+", "lowercase": false}),
            "Ab12Cd",
            "Ab@0[0-2] | Cd@1[4-6]",
        ),
        (json!({"type": "fingerprint"}), "Été pipe and Pipe", "and ete pipe@0[0-17]"),
        (
            json!({"type": "english", "stem_exclusion": ["fittings"]}),
            "fittings and pipes",
            "fittings@0[0-8] | pipe@2[13-18]",
        ),
        (json!({"type": "snowball", "language": "German"}), "die neuen Rohre", "neu@1[4-9] | rohr@2[10-15]"),
    ] {
        let config = serde_json::from_value(json!({ "analyzer": { "a": definition } })).unwrap();
        let analyzer = Registry::strict(&config, Default::default()).unwrap().analyzer("a").unwrap();
        let stage = analyzer.analyze(&[text.to_string()], &Limits::default()).unwrap();
        assert_eq!(show(&stage), expected, "{definition}");
    }
}
