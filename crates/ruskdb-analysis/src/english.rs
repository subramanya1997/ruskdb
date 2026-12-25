//! The English stemmers Elasticsearch offers, giving the same stems.
//!
//! They differ in how much they cut. `light_english` (KStem) only undoes an
//! ending when what is left is a word it knows: `couplings` becomes
//! `coupling` and stays there. The Porter stemmer behind `english` cuts by
//! rule alone and gives `coupl`. Standing one in for the other is not
//! harmless: words that are not stemmed, such as the synonyms of a query,
//! then no longer meet the ones that are.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::LazyLock;

/// Words longer than this are left alone by KStem.
const KSTEM_MAX_WORD: usize = 50;

/// The words KStem knows, one per line: the word, `!` when an ending
/// removed on the way to it should be looked at again, and after a space
/// its stem when that is another word. See `data/kstem-LICENSE.txt`.
static KSTEM_WORDS: LazyLock<HashMap<&'static [u8], Entry, BuildHasherDefault<WordHasher>>> =
    LazyLock::new(|| {
        let lines = include_str!("../data/kstem.txt").lines();
        lines
            .map(|line| {
                let (word, root) = match line.split_once(' ') {
                    Some((word, root)) => (word, Some(root)),
                    None => (line, None),
                };
                let (word, exception) = match word.strip_suffix('!') {
                    Some(word) => (word, true),
                    None => (word, false),
                };
                (word.as_bytes(), Entry { exception, root })
            })
            .collect()
    });

/// FNV-1a: the words are short and come from a fixed list, so nobody can
/// choose them to collide.
#[derive(Default)]
struct WordHasher(u64);

impl Hasher for WordHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        let mut hash = if self.0 == 0 { 0xcbf2_9ce4_8422_2325 } else { self.0 };
        for byte in bytes {
            hash = (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
        self.0 = hash;
    }
}

#[derive(Clone, Copy)]
struct Entry {
    exception: bool,
    root: Option<&'static str>,
}

/// The `light_english` stemmer, also called KStem. Expects lowercase.
pub(crate) fn kstem(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    // A longer text may still be a short word of wide letters, which has
    // letters outside a-z and is left alone too.
    if bytes.len() <= 2 || bytes.len() >= KSTEM_MAX_WORD {
        return None;
    }
    if let Some(entry) = KSTEM_WORDS.get(bytes) {
        return entry.root.map(str::to_owned);
    }
    if !bytes.iter().all(u8::is_ascii_lowercase) {
        return None;
    }
    let mut word = KStem { word: bytes.to_vec(), j: 0, found: None };
    word.stem();
    match word.found.and_then(|entry| entry.root) {
        Some(root) => Some(root.to_owned()),
        None => String::from_utf8(word.word).ok(),
    }
}

/// A word losing its endings. Follows Bob Krovetz's algorithm as Lucene has
/// it, step by step, because the order of the attempts decides the stem.
struct KStem {
    word: Vec<u8>,
    /// Length of what precedes the ending matched last.
    j: usize,
    /// The word as it stands, when it is a known one.
    found: Option<Entry>,
}

impl KStem {
    fn stem(&mut self) {
        let steps: [fn(&mut Self); 17] = [
            Self::plural,
            Self::past_tense,
            Self::aspect,
            Self::ity,
            Self::ness,
            Self::ion,
            Self::er_and_or,
            Self::ly,
            Self::al,
            Self::ive,
            Self::ize,
            Self::ment,
            Self::ble,
            Self::ism,
            Self::ic,
            Self::ncy,
            Self::nce,
        ];
        for (i, step) in steps.into_iter().enumerate() {
            if i == 9 {
                // An ending taken off without checking may have left a word.
                self.lookup_unless_exception();
            }
            step(self);
            if self.found.is_some() {
                return;
            }
        }
    }

    /// Whether the word ends this way, with at least one letter before it.
    fn ends(&mut self, ending: &str) -> bool {
        let matches = self.word.len() > ending.len() && self.word.ends_with(ending.as_bytes());
        if matches {
            self.j = self.word.len() - ending.len();
        }
        matches
    }

    /// Replaces everything from `at` on, and tells whether that is a word.
    fn try_with(&mut self, at: usize, ending: &str) -> bool {
        self.set(at, ending);
        self.lookup()
    }

    fn set(&mut self, at: usize, ending: &str) {
        self.word.truncate(at);
        self.word.extend_from_slice(ending.as_bytes());
    }

    fn lookup(&mut self) -> bool {
        self.found = KSTEM_WORDS.get(self.word.as_slice()).copied();
        self.found.is_some()
    }

    /// Like `lookup`, but a word marked as an exception is not accepted
    /// while a shorter form may still turn out to be one.
    fn lookup_unless_exception(&mut self) -> bool {
        self.lookup();
        if self.found.is_some_and(|entry| entry.exception) {
            self.found = None;
        }
        self.found.is_some()
    }

    fn consonant(&self, i: usize) -> bool {
        match self.word[i] {
            b'a' | b'e' | b'i' | b'o' | b'u' => false,
            b'y' => i == 0 || !self.consonant(i - 1),
            _ => true,
        }
    }

    /// Whether the first `length` letters end in a doubled consonant.
    fn doubled(&self, length: usize) -> bool {
        length >= 2 && self.word[length - 1] == self.word[length - 2] && self.consonant(length - 1)
    }

    fn vowel_in_stem(&self) -> bool {
        (0..self.j).any(|i| !self.consonant(i))
    }

    /// Whether the letters before the ending end this way.
    fn stem_ends(&self, ending: &str) -> bool {
        self.word[..self.j].ends_with(ending.as_bytes())
    }

    /// `calories` to `calorie`, `flies` to `fly`, `boxes` to `box`.
    fn plural(&mut self) {
        if self.word.last() != Some(&b's') {
            return;
        }
        if self.ends("ies") {
            if !self.try_with(self.j, "ie") {
                self.try_with(self.j, "y");
            }
        } else if self.ends("es") {
            // Not after a double s: `crosses` is not from `crosse`.
            let keep_e = self.j > 1 && !self.stem_ends("ss");
            if (keep_e && self.try_with(self.j, "e")) || self.try_with(self.j, "") {
                return;
            }
            self.set(self.j, "e");
            if !keep_e {
                self.lookup();
            }
        } else if self.word.len() > 3 && self.word[self.word.len() - 2] != b's' && !self.ends("ous") {
            self.word.pop();
            self.lookup();
        }
    }

    /// `-ed`, and `-ied` to `-y`.
    fn past_tense(&mut self) {
        if self.word.len() <= 4 {
            return;
        }
        if self.ends("ied") {
            if !self.try_with(self.j, "ie") {
                self.try_with(self.j, "y");
            }
            return;
        }
        if self.ends("ed") && self.vowel_in_stem() {
            self.set(self.j, "e");
            if self.lookup_unless_exception() || self.try_with(self.j, "") {
                return;
            }
            if self.doubled(self.j) {
                self.undouble();
                return;
            }
            // `un-` words are left alone.
            if self.word.starts_with(b"un") {
                self.set(self.j, "ed");
                return;
            }
            self.set(self.j, "e");
        }
    }

    /// `-ing`.
    fn aspect(&mut self) {
        if self.word.len() <= 5 {
            return;
        }
        if self.ends("ing") && self.vowel_in_stem() {
            self.set(self.j, "e");
            if self.lookup_unless_exception() || self.try_with(self.j, "") {
                return;
            }
            if self.doubled(self.j) {
                self.undouble();
                return;
            }
            // Two consonants would hardly be followed by an e.
            if self.j > 1 && self.consonant(self.j - 1) && self.consonant(self.j - 2) {
                return;
            }
            self.set(self.j, "e");
        }
    }

    /// Drops one of two equal consonants if that gives a word.
    fn undouble(&mut self) {
        let last = self.word[self.j - 1];
        self.word.truncate(self.j - 1);
        if !self.lookup() {
            self.word.push(last);
            self.lookup();
        }
    }

    /// `-ity`, and `-ability`, `-ivity` and `-ality`, which are taken off
    /// whether or not that leaves a known word.
    fn ity(&mut self) {
        if !self.ends("ity") || self.try_with(self.j, "") || self.try_with(self.j, "e") {
            return;
        }
        let j = self.j;
        if j > 1 && self.stem_ends("il") {
            self.try_with(j - 2, "le");
        } else if j > 1 && self.stem_ends("iv") {
            self.try_with(j, "e");
        } else if j > 1 && self.stem_ends("al") {
            self.try_with(j, "");
        } else if !self.try_with(j, "ity") {
            self.set(j, "");
        }
    }

    fn nce(&mut self) {
        if !self.ends("nce") {
            return;
        }
        let vowel = self.word[self.j - 1];
        if !matches!(vowel, b'e' | b'a') {
            return;
        }
        let whole = self.word.clone();
        if self.try_with(self.j - 1, "e") || self.try_with(self.j - 1, "") {
            return;
        }
        self.word = whole;
    }

    fn ness(&mut self) {
        if self.ends("ness") {
            self.word.truncate(self.j);
            if self.word[self.j - 1] == b'i' {
                self.word[self.j - 1] = b'y';
            }
            self.lookup();
        }
    }

    fn ism(&mut self) {
        if self.ends("ism") {
            self.try_with(self.j, "");
        }
    }

    fn ment(&mut self) {
        if self.ends("ment") && !self.try_with(self.j, "") {
            self.set(self.j, "ment");
        }
    }

    fn ize(&mut self) {
        if !self.ends("ize") || self.try_with(self.j, "") {
            return;
        }
        if self.doubled(self.j) {
            let last = self.word[self.j - 1];
            self.word.truncate(self.j - 1);
            if self.lookup() {
                return;
            }
            self.word.push(last);
        }
        if !self.try_with(self.j, "e") {
            self.set(self.j, "ize");
        }
    }

    /// `-ency` and `-ancy` to `-ent` and `-ant`, else to `-ence` and `-ance`.
    fn ncy(&mut self) {
        if self.ends("ncy") && matches!(self.word[self.j - 1], b'e' | b'a') && !self.try_with(self.j, "nt") {
            self.try_with(self.j, "nce");
        }
    }

    fn ble(&mut self) {
        if !self.ends("ble") || !matches!(self.word[self.j - 1], b'a' | b'i') {
            return;
        }
        let whole = self.word.clone();
        let stem = self.j - 1;
        if self.try_with(stem, "") {
            return;
        }
        if self.doubled(stem) {
            let last = self.word[stem - 1];
            self.word.truncate(stem - 1);
            if self.lookup() {
                return;
            }
            self.word.push(last);
        }
        if self.try_with(stem, "e") || self.try_with(stem, "ate") {
            return;
        }
        self.word = whole;
    }

    /// `-ic`, the one ending that is also made longer: `canonic` is from
    /// `canonical`.
    fn ic(&mut self) {
        if self.ends("ic")
            && !self.try_with(self.j, "ical")
            && !self.try_with(self.j, "y")
            && !self.try_with(self.j, "e")
            && !self.try_with(self.j, "")
        {
            self.set(self.j, "ic");
        }
    }

    /// `-ion` and what it is built on. `-ization` always becomes `-ize`.
    fn ion(&mut self) {
        if !self.ends("ion") {
            return;
        }
        if self.ends("ization") {
            self.try_with(self.j, "ize");
            return;
        }
        if self.ends("ition") {
            if self.try_with(self.j, "e") {
                return;
            }
            self.set(self.j, "ition");
        } else if self.ends("ation") {
            if self.try_with(self.j, "ate") || self.try_with(self.j, "e") || self.try_with(self.j, "") {
                return;
            }
            self.set(self.j, "ation");
        }
        if self.ends("ication") {
            if self.try_with(self.j, "y") {
                return;
            }
            self.set(self.j, "ication");
        }
        self.j = self.word.len() - 3;
        if self.try_with(self.j, "e") || self.try_with(self.j, "") {
            return;
        }
        self.set(self.j, "ion");
    }

    /// `-er`, `-or`, `-ier` and `-eer`. `-izer` always becomes `-ize`.
    fn er_and_or(&mut self) {
        if self.word.last() != Some(&b'r') {
            return;
        }
        if self.ends("izer") {
            self.try_with(self.j, "ize");
            return;
        }
        if !self.ends("er") && !self.ends("or") {
            return;
        }
        let j = self.j;
        let whole = self.word.clone();
        let mut attempts: Vec<(usize, &str)> = Vec::with_capacity(6);
        if self.doubled(j) {
            attempts.push((j - 1, ""));
        }
        match whole[j - 1] {
            b'i' => attempts.push((j - 1, "y")),
            b'e' => attempts.push((j - 1, "")),
            _ => {}
        }
        for (at, ending) in attempts {
            if self.try_with(at, ending) {
                return;
            }
            self.word.clone_from(&whole);
        }
        self.word.truncate(j + 1);
        if self.lookup() || self.try_with(j, "") || self.try_with(j, "e") {
            return;
        }
        self.word = whole;
    }

    /// `-ly`. `-ally` always becomes `-al`, which may leave no word until
    /// the next step takes the `-al` off, and `-ably` always `-able`.
    fn ly(&mut self) {
        if !self.ends("ly") || self.try_with(self.j, "le") || self.try_with(self.j, "") {
            return;
        }
        let j = self.j;
        if j > 1 && self.stem_ends("al") {
            return;
        }
        if j > 1 && self.stem_ends("ab") {
            self.set(j, "le");
            return;
        }
        if self.stem_ends("i") {
            if self.try_with(j - 1, "y") {
                return;
            }
            self.set(j - 1, "i");
        }
    }

    /// `-al`, `-ial` and `-ical`.
    fn al(&mut self) {
        if self.word.len() < 4 || !self.ends("al") || self.try_with(self.j, "") {
            return;
        }
        let j = self.j;
        if self.doubled(j) {
            let last = self.word[j - 1];
            self.word.truncate(j - 1);
            if self.lookup() {
                return;
            }
            self.word.push(last);
        }
        if self.try_with(j, "e") || self.try_with(j, "um") {
            return;
        }
        self.set(j, "al");
        if j > 1 && self.stem_ends("ic") {
            if !self.try_with(j - 2, "") && !self.try_with(j - 2, "y") {
                self.try_with(j - 2, "ic");
            }
        } else if self.stem_ends("i") && !self.try_with(j - 1, "") {
            self.try_with(j - 1, "ial");
        }
    }

    /// `-ive`, some `-ative`, and `-ive` to `-ion`.
    fn ive(&mut self) {
        if !self.ends("ive") || self.try_with(self.j, "") || self.try_with(self.j, "e") {
            return;
        }
        let j = self.j;
        if j > 1 && self.stem_ends("at") {
            if self.try_with(j - 2, "e") || self.try_with(j - 2, "") {
                return;
            }
            self.set(j - 2, "at");
        }
        if !self.try_with(j, "ion") {
            self.set(j, "ive");
        }
    }
}

/// The `minimal_english` stemmer: plurals only.
pub(crate) fn minimal(text: &str) -> Option<String> {
    let last: Vec<char> = text.chars().rev().take(4).collect();
    if last.len() < 3 || last[0] != 's' {
        return None;
    }
    match (last[1], last[2], last.get(3)) {
        ('u' | 's', _, _) => None,
        ('e', 'i', Some(earlier)) if !matches!(earlier, 'a' | 'e') => {
            Some(format!("{}y", &text[..text.len() - 3]))
        }
        ('e', 'i' | 'a' | 'o' | 'e', _) => None,
        _ => Some(text[..text.len() - 1].to_owned()),
    }
}

/// Takes off a trailing `'s`.
pub(crate) fn possessive(text: &str) -> Option<String> {
    let rest = text.strip_suffix(['s', 'S'])?;
    rest.strip_suffix(['\'', '\u{2019}', '\u{ff07}']).map(str::to_owned)
}

/// The Porter stemmer: `english`, `porter`, and the default.
pub(crate) fn porter(text: &str) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= 2 {
        return None;
    }
    let mut porter = Porter { word: chars, j: 0 };
    porter.stem();
    Some(porter.word.into_iter().collect())
}

/// The second edition of the Porter stemmer, called `porter2`.
pub(crate) fn porter2(text: &str) -> Option<String> {
    // Newer than the library: `added` is from `add`, not from `ad`.
    for ending in ["ed", "edly", "ing", "ingly"] {
        if let Some(stem) = text.strip_suffix(ending)
            && let &[b'a' | b'e' | b'o', a, b] = stem.as_bytes()
            && a == b
            && matches!(a, b'b' | b'd' | b'f' | b'g' | b'm' | b'n' | b'p' | b'r' | b't')
        {
            return Some(stem.to_owned());
        }
    }
    let stemmer = rust_stemmers::Stemmer::create(rust_stemmers::Algorithm::English);
    Some(stemmer.stem(text).into_owned())
}

struct Porter {
    word: Vec<char>,
    /// Length of what precedes the ending matched last.
    j: usize,
}

impl Porter {
    fn stem(&mut self) {
        self.step1();
        self.step1c();
        self.first_match(&[
            ("ational", "ate"),
            ("tional", "tion"),
            ("enci", "ence"),
            ("anci", "ance"),
            ("izer", "ize"),
            ("bli", "ble"),
            ("alli", "al"),
            ("entli", "ent"),
            ("eli", "e"),
            ("ousli", "ous"),
            ("ization", "ize"),
            ("ation", "ate"),
            ("ator", "ate"),
            ("alism", "al"),
            ("iveness", "ive"),
            ("fulness", "ful"),
            ("ousness", "ous"),
            ("aliti", "al"),
            ("iviti", "ive"),
            ("biliti", "ble"),
            ("logi", "log"),
        ]);
        self.first_match(&[
            ("icate", "ic"),
            ("ative", ""),
            ("alize", "al"),
            ("iciti", "ic"),
            ("ical", "ic"),
            ("ful", ""),
            ("ness", ""),
        ]);
        self.step5();
        self.step6();
    }

    fn consonant(&self, i: usize) -> bool {
        match self.word[i] {
            'a' | 'e' | 'i' | 'o' | 'u' => false,
            'y' => i == 0 || !self.consonant(i - 1),
            _ => true,
        }
    }

    /// How many times a vowel is followed by a consonant before the ending.
    fn measure(&self) -> usize {
        (1..self.j).filter(|&i| self.consonant(i) && !self.consonant(i - 1)).count()
    }

    fn vowel_in_stem(&self) -> bool {
        (0..self.j).any(|i| !self.consonant(i))
    }

    fn doubled(&self, length: usize) -> bool {
        length >= 2 && self.word[length - 1] == self.word[length - 2] && self.consonant(length - 1)
    }

    /// Whether the first `length` letters end consonant, vowel, consonant,
    /// the last not being w, x or y: `hop` as in `hoping`.
    fn short(&self, length: usize) -> bool {
        length >= 3
            && self.consonant(length - 1)
            && !self.consonant(length - 2)
            && self.consonant(length - 3)
            && !matches!(self.word[length - 1], 'w' | 'x' | 'y')
    }

    fn ends(&mut self, ending: &str) -> bool {
        let length = ending.len();
        let matches = self.word.len() >= length
            && self.word[self.word.len() - length..].iter().copied().eq(ending.chars());
        if matches {
            self.j = self.word.len() - length;
        }
        matches
    }

    fn set(&mut self, ending: &str) {
        self.word.truncate(self.j);
        self.word.extend(ending.chars());
    }

    /// Replaces the first ending that matches, if enough precedes it.
    fn first_match(&mut self, rules: &[(&str, &str)]) {
        for (ending, replacement) in rules {
            if self.ends(ending) {
                if self.measure() > 0 {
                    self.set(replacement);
                }
                return;
            }
        }
    }

    /// Plurals, `-ed` and `-ing`.
    fn step1(&mut self) {
        if self.word.last() == Some(&'s') {
            if self.ends("sses") {
                self.word.truncate(self.word.len() - 2);
            } else if self.ends("ies") {
                self.set("i");
            } else if self.word[self.word.len() - 2] != 's' {
                self.word.pop();
            }
        }
        if self.ends("eed") {
            if self.measure() > 0 {
                self.word.pop();
            }
        } else if (self.ends("ed") || self.ends("ing")) && self.vowel_in_stem() {
            self.word.truncate(self.j);
            if self.ends("at") {
                self.set("ate");
            } else if self.ends("bl") {
                self.set("ble");
            } else if self.ends("iz") {
                self.set("ize");
            } else if self.doubled(self.word.len()) {
                if !matches!(self.word.last(), Some('l' | 's' | 'z')) {
                    self.word.pop();
                }
            } else {
                self.j = self.word.len();
                if self.measure() == 1 && self.short(self.j) {
                    self.set("e");
                }
            }
        }
    }

    fn step1c(&mut self) {
        if self.ends("y") && self.vowel_in_stem() {
            let last = self.word.len() - 1;
            self.word[last] = 'i';
        }
    }

    fn step5(&mut self) {
        const ENDINGS: &[&str] = &[
            "al", "ance", "ence", "er", "ic", "able", "ible", "ant", "ement", "ment", "ent", "ion", "ou",
            "ism", "ate", "iti", "ous", "ive", "ize",
        ];
        for ending in ENDINGS {
            if self.ends(ending) {
                if *ending == "ion" && !(self.j > 0 && matches!(self.word[self.j - 1], 's' | 't')) {
                    continue;
                }
                if self.measure() > 1 {
                    self.word.truncate(self.j);
                }
                return;
            }
        }
    }

    /// A final `-e`, and one of two final l's.
    fn step6(&mut self) {
        self.j = self.word.len();
        if self.word.last() == Some(&'e') {
            let measure = self.measure();
            if measure > 1 || (measure == 1 && !self.short(self.j - 1)) {
                self.word.pop();
                self.j -= 1;
            }
        }
        if self.word.last() == Some(&'l') && self.doubled(self.word.len()) && self.measure() > 1 {
            self.word.pop();
        }
    }
}
