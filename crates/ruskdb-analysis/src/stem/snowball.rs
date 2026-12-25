//! The Snowball stemmers, as they were when Lucene last took them over.
//!
//! Snowball changes its rules from time to time. Of the two crates, one has
//! older rules and the other newer ones than Lucene, so each language takes
//! the one that gives Lucene's stems, with a correction where neither does.

use rust_stemmers::Algorithm as Old;

use super::{back, ends, english};

pub(super) enum Snowball {
    New(frostem::Stemmer),
    Old(rust_stemmers::Stemmer),
    /// Newer rules that drop words before or after an apostrophe, which
    /// they must not see.
    Quoted(frostem::Stemmer),
    /// Older rules, with a change before or after them.
    Finnish(rust_stemmers::Stemmer),
    French(rust_stemmers::Stemmer),
    German(rust_stemmers::Stemmer),
    Swedish(rust_stemmers::Stemmer),
    English(fn(&str) -> Option<String>),
    Lithuanian,
}

impl Snowball {
    pub(super) fn named(language: &str) -> Option<Self> {
        use frostem::Algorithm as New;
        let new = |algorithm| Self::New(frostem::Stemmer::new(algorithm));
        let quoted = |algorithm| Self::Quoted(frostem::Stemmer::new(algorithm));
        let old = rust_stemmers::Stemmer::create;
        Some(match language.to_lowercase().as_str() {
            "arabic" => new(New::Arabic),
            "armenian" => new(New::Armenian),
            "basque" => new(New::Basque),
            "catalan" => new(New::Catalan),
            "danish" => Self::Old(old(Old::Danish)),
            "dutch" => Self::Old(old(Old::Dutch)),
            "english" => Self::English(english::porter2),
            "estonian" => quoted(New::Estonian),
            "finnish" => Self::Finnish(old(Old::Finnish)),
            "french" => Self::French(old(Old::French)),
            "german" | "german2" => Self::German(old(Old::German)),
            "greek" => new(New::Greek),
            "hindi" => new(New::Hindi),
            "hungarian" => new(New::Hungarian),
            "indonesian" => new(New::Indonesian),
            "irish" => new(New::Irish),
            "italian" => quoted(New::Italian),
            "lithuanian" => Self::Lithuanian,
            "nepali" => new(New::Nepali),
            "norwegian" => Self::Old(old(Old::Norwegian)),
            "porter" => Self::English(english::porter),
            "portuguese" => new(New::Portuguese),
            "romanian" => new(New::Romanian),
            "russian" => new(New::Russian),
            "serbian" => new(New::Serbian),
            "spanish" => Self::Old(old(Old::Spanish)),
            "swedish" => Self::Swedish(old(Old::Swedish)),
            "tamil" => new(New::Tamil),
            "turkish" => Self::Old(old(Old::Turkish)),
            "yiddish" => new(New::Yiddish),
            _ => return None,
        })
    }

    pub(super) fn stem(&self, word: &str) -> String {
        match self {
            Self::New(stemmer) => stemmer.stem(word).into_owned(),
            Self::Old(stemmer) => stemmer.stem(word).into_owned(),
            Self::Quoted(stemmer) if word.contains('\'') => {
                // Any other character that is not a letter will do.
                stemmer.stem(&word.replace('\'', "\u{1}")).replace('\u{1}', "'")
            }
            Self::Quoted(stemmer) => stemmer.stem(word).into_owned(),
            Self::Finnish(stemmer) => finnish(word, &stemmer.stem(word)),
            Self::French(stemmer) => french(word, stemmer),
            Self::German(stemmer) => german(word, stemmer),
            Self::Swedish(stemmer) => swedish(word, stemmer.stem(word).into_owned()),
            Self::English(stem) => stem(word).unwrap_or_else(|| word.to_string()),
            Self::Lithuanian => lithuanian(word),
        }
    }
}

/// The last vowel is only dropped after a consonant of the language, not
/// after a letter like `ž` or `é`.
fn finnish(word: &str, stem: &str) -> String {
    let foreign = |c: char| !matches!(c, 'a'..='z' | 'ä' | 'ö');
    let mut rest = word.strip_prefix(stem).unwrap_or_default().chars();
    match (rest.next(), rest.next()) {
        (Some(vowel @ ('a' | 'e' | 'ä')), _) | (Some(vowel @ 'i'), None) if stem.ends_with(foreign) => {
            format!("{stem}{vowel}")
        }
        _ => stem.to_string(),
    }
}

/// `ë` and `ï` count as two letters: the vowel is parted from the one before.
fn french(word: &str, stemmer: &rust_stemmers::Stemmer) -> String {
    let parted = |c: char| matches!(c, 'ë' | 'ï' | 'H');
    if !word.contains(parted) {
        return stemmer.stem(word).into_owned();
    }
    let vowel = |c: char| "aeiouyâàëéêèïîôûù".contains(c);
    let mut open = String::with_capacity(word.len() + 4);
    let mut previous = None;
    let mut chars = word.chars().peekable();
    while let Some(c) = chars.next() {
        // Next to vowels these are consonants, for which the stemmer writes
        // capitals. It would not see that `ë` is one.
        let (after, before) = (previous.is_some_and(vowel), chars.peek().copied().is_some_and(vowel));
        let c = match c {
            'u' | 'i' if after && before => c.to_ascii_uppercase(),
            'u' if previous == Some('q') => 'U',
            'y' if after || before => 'Y',
            _ => c,
        };
        match c {
            'ë' => open.push_str("He"),
            'ï' => open.push_str("Hi"),
            _ => open.push(c),
        }
        previous = Some(c);
    }
    let mut stem = stemmer.stem(&open).into_owned();
    if stem.ends_with('H') {
        // What follows is part of the `ï`, and no ending.
        let rest: String = open.chars().skip(stem.chars().count()).collect();
        match rest.as_str() {
            "i" | "is" => stem.push('i'),
            "it" => stem.push_str("it"),
            _ => {}
        }
    }
    stem.replace("He", "ë").replace("Hi", "ï").replace('H', "")
}

fn german(word: &str, stemmer: &rust_stemmers::Stemmer) -> String {
    let word = umlauts(word);
    match word.ends_with("system") {
        // Here `em` is no ending, and with another letter it is not one.
        true => stemmer.stem(&format!("{word}x")).trim_end_matches('x').to_string(),
        false => stemmer.stem(&word).into_owned(),
    }
}

/// `ae`, `oe` and `ue` are other ways to write `ä`, `ö` and `ü`.
fn umlauts(word: &str) -> String {
    if !["ae", "oe", "ue"].iter().any(|pair| word.contains(pair)) {
        return word.to_string();
    }
    let vowel = |c: char| "aeiouyäöü".contains(c);
    let mut out = String::with_capacity(word.len());
    let mut previous = None;
    let mut chars = word.chars().peekable();
    while let Some(c) = chars.next() {
        let before_e = chars.peek() == Some(&'e');
        // Between vowels these are consonants.
        let between = previous.is_some_and(vowel) && chars.peek().copied().is_some_and(vowel);
        let one = match c {
            'a' if before_e => 'ä',
            'o' if before_e => 'ö',
            'u' if before_e && !between && previous != Some('q') => 'ü',
            _ => {
                out.push(c);
                previous = Some(if between && matches!(c, 'u' | 'y') { c.to_ascii_uppercase() } else { c });
                continue;
            }
        };
        out.push(one);
        previous = chars.next();
    }
    out
}

/// More words than those in `-löst` lose the `t` after `ös`.
fn swedish(word: &str, mut stem: String) -> String {
    let Some(before) = stem.strip_suffix("öst") else { return stem };
    let cut_already = word
        .strip_prefix(stem.as_str())
        .is_some_and(|rest| ["lig", "ig", "els"].iter().any(|ending| rest.starts_with(ending)));
    if before.ends_with(|c| "iklnprtuv".contains(c)) && !cut_already {
        let vowel = |c: &char| "aeiouyäåö".contains(*c);
        let chars: Vec<char> = word.chars().collect();
        if first_region(&chars, 0, vowel).max(3) <= before.chars().count() {
            stem.pop();
        }
    }
    stem
}

/// Where endings begin: after the first consonant that follows a vowel.
fn first_region(word: &[char], from: usize, vowel: impl Fn(&char) -> bool) -> usize {
    let found = word[from..].iter().position(&vowel).and_then(|at| {
        let after = from + at + 1;
        word[after..].iter().position(|c| !vowel(c)).map(|at| after + at + 1)
    });
    found.unwrap_or(word.len())
}

/// Endings of Lithuanian nouns, adjectives and verbs.
const ENDINGS: &str = "\
    a ia eria osna iosna uosna iuosna ysna ėsna e ie enie erie oje ioje uje iuje yje enyje eryje ėje \
    ame iame sime ome ėme tumėme ose iose uose iuose yse enyse eryse ėse ate iate ite kite site ote \
    tute ėte tumėte i ai iai eriai ei tumei ki imi erimi umi iumi si asi iasi esi iesi siesi isi \
    aisi eisi tumeisi uisi osi ėjosi uosi iuosi siuosi usi ausi čiausi ąsi ėsi ųsi tųsi ti enti inti \
    oti ioti uoti iuoti auti iauti yti ėti telėti inėti terėti ui iui eniui oj ėj k am iam iem im \
    sim om tum ėm tumėm an on ion un iun ėn o io enio ėjo uo s as ias es ies is ais iais tumeis imis \
    enimis omis iomis umis ėmis enis asis ysis ams iams iems ims enims erims oms ioms ums ėms ens os \
    ios uos iuos ers us aus iaus ius ys enys erys ąs iąs ės amės iamės imės kimės simės omės ėmės \
    tumėmės atės iatės sitės otės ėtės tumėtės įs ūs tųs at iat it sit ot ėt tumėt u au iau čiau iu \
    eniu siu y ą ią ė ę į enį erį ų ių erų";

/// What may stand before those, once or more.
const SUFFIXES: &str = "\
    ing aj iaj iej oj ioj uoj iuoj auj ąj iąj ėj ųj iųj ok iok iuk uliuk učiuk išk iul yl ėl am dam \
    jam zgan ain esn op iop ias ies ais iais os ios uos iuos aus iaus ąs iąs ęs utėait ant iant \
    siant int ot uot iuot yt ėt ykšt iau dav sv šv ykšč ę ėję";

/// Endings that look like others once something has been taken off.
const CONFLICTS: [(&str, &str); 11] = [
    ("okatės", "okatė"),
    ("aitės", "aitė"),
    ("uotės", "uotė"),
    ("asius", "asys"),
    ("ojime", "ojimas"),
    ("ėjime", "ėjimas"),
    ("avime", "avimas"),
    ("okate", "okatė"),
    ("aite", "aitė"),
    ("uote", "uotė"),
    ("esiu", "esys"),
];

fn lithuanian(word: &str) -> String {
    let mut word: Vec<char> = word.chars().collect();
    let prefixed = word.first() == Some(&'a') && word.len() > 6;
    let start = first_region(&word, usize::from(prefixed), |c| "aeiouyąęėįųū".contains(*c));
    if let Some((from, to)) = CONFLICTS.iter().find(|(from, _)| ends(&word, from)) {
        word.truncate(word.len() - from.chars().count());
        word.extend(to.chars());
    }
    // The longest ending that begins in the region, if there is one.
    let longest = |word: &[char], endings: &str| {
        let room = word.len().saturating_sub(start);
        let fitting = endings.split(' ').filter(|ending| ends(word, ending));
        fitting.map(|ending| ending.chars().count()).filter(|length| *length <= room).max()
    };
    if let Some(length) = longest(&word, ENDINGS) {
        word.truncate(word.len() - length);
    }
    soften(&mut word);
    while let Some(length) = longest(&word, SUFFIXES) {
        word.truncate(word.len() - length);
    }
    soften(&mut word);
    if ends(&word, "gd") {
        word.pop();
    }
    word.into_iter().collect()
}

/// `č` and `dž` at the end stand for `t` and `d` before some endings.
fn soften(word: &mut Vec<char>) {
    match back(word, 1) {
        'č' => {
            word.pop();
            word.push('t');
        }
        'ž' if back(word, 2) == 'd' => {
            word.pop();
        }
        _ => {}
    }
}
