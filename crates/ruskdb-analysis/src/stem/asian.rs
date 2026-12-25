//! Arabic, Persian, Kurdish (Sorani), Bengali, Hindi and Indonesian.

use super::{Cut, back, cut, ends};

pub(super) fn arabic(word: &mut Vec<char>) {
    const PREFIXES: &[&str] = &["ال", "وال", "بال", "كال", "فال", "لل", "و"];
    let prefix = PREFIXES.iter().map(|p| (p, p.chars().count())).find(|(prefix, length)| {
        // A single letter only counts as a prefix of a longer word.
        word.len() >= if *length == 1 { 4 } else { length + 2 }
            && prefix.chars().eq(word[..*length].iter().copied())
    });
    if let Some((_, length)) = prefix {
        word.drain(..length);
    }
    each_suffix(word, &["ها", "ان", "ات", "ون", "ين", "يه", "ية", "ه", "ة", "ي"]);
}

pub(super) fn persian(word: &mut Vec<char>) {
    each_suffix(word, &["ات", "ان", "ترين", "تر", "يي", "ي", "ها", "\u{200c}"]);
}

/// Cuts every one of these suffixes the word has, in this order, as long as
/// two characters are left.
fn each_suffix(word: &mut Vec<char>, suffixes: &[&str]) {
    for suffix in suffixes {
        let length = suffix.chars().count();
        if word.len() >= length + 2 && ends(word, suffix) {
            word.truncate(word.len() - length);
        }
    }
}

pub(super) fn sorani(word: &mut Vec<char>) {
    // Postpositions, then possessive pronouns, then one ending of the noun.
    cut(word, &[(5, &["دا"], ""), (4, &["نا"], "ن"), (6, &["ەوە"], "")]);
    cut(word, &[(6, &["مان", "یان", "تان"], "")]);
    cut(
        word,
        &[
            (6, &["ێکی"], ""),
            (7, &["یەکی"], ""),
            (5, &["ێک"], ""),
            (6, &["یەک", "ەکە"], ""),
            (5, &["کە"], ""),
            (7, &["ەکان"], ""),
            (6, &["کان"], ""),
            (7, &["یانی"], ""),
            (6, &["انی", "یان"], ""),
            (5, &["ان"], ""),
            (7, &["یانە"], ""),
            (6, &["انە"], ""),
            (5, &["ایە"], "ا"),
            (5, &["ەیە"], "ە"),
            (4, &["ە", "ی"], ""),
        ],
    );
}

pub(super) fn bengali(word: &mut Vec<char>) {
    cut(word, BENGALI);
}

const BENGALI: &[Cut] = &[
    (9, &["িয়াছিলাম", "িতেছিলাম", "িতেছিলেন", "ইতেছিলেন", "িয়াছিলেন", "ইয়াছিলেন"], ""),
    (8, &["িতেছিলি", "িতেছিলে", "িয়াছিলা", "িয়াছিলে", "িতেছিলা", "িয়াছিলি", "য়েদেরকে"], ""),
    (7, &["িতেছিস", "িতেছেন", "িয়াছিস", "িয়াছেন", "েছিলাম", "েছিলেন", "েদেরকে"], ""),
    (
        6,
        &[
            "িতেছি",
            "িতেছা",
            "িতেছে",
            "ছিলাম",
            "ছিলেন",
            "িয়াছি",
            "িয়াছা",
            "িয়াছে",
            "েছিলে",
            "েছিলা",
            "য়েদের",
            "দেরকে",
        ],
        "",
    ),
    (
        5,
        &[
            "িলাম",
            "িলেন",
            "িতাম",
            "িতেন",
            "িবেন",
            "ছিলি",
            "ছিলে",
            "ছিলা",
            "তেছে",
            "িতেছ",
            "খানা",
            "খানি",
            "গুলো",
            "গুলি",
            "য়েরা",
            "েদের",
        ],
        "",
    ),
    (
        4,
        &[
            "লাম",
            "িলি",
            "ইলি",
            "িলে",
            "ইলে",
            "লেন",
            "িলা",
            "ইলা",
            "তাম",
            "িতি",
            "ইতি",
            "িতে",
            "ইতে",
            "তেন",
            "িতা",
            "িবা",
            "ইবা",
            "িবি",
            "ইবি",
            "বেন",
            "িবে",
            "ইবে",
            "ছেন",
            "য়োন",
            "য়ের",
            "েরা",
            "দের",
        ],
        "",
    ),
    (
        3,
        &[
            "িস", "েন", "লি", "লে", "লা", "তি", "তে", "তা", "বি", "বে", "বা", "ছি", "ছা", "ছে", "ুন", "ুক", "টা",
            "টি", "নি", "ের", "রা", "কে",
        ],
        "",
    ),
    (2, &["ি", "ী", "া", "ো", "ে", "ব", "ত"], ""),
];

pub(super) fn hindi(word: &mut Vec<char>) {
    cut(word, HINDI);
}

const HINDI: &[Cut] = &[
    (6, &["ाएंगी", "ाएंगे", "ाऊंगी", "ाऊंगा", "ाइयाँ", "ाइयों", "ाइयां"], ""),
    (
        5,
        &[
            "ाएगी",
            "ाएगा",
            "ाओगी",
            "ाओगे",
            "एंगी",
            "ेंगी",
            "एंगे",
            "ेंगे",
            "ूंगी",
            "ूंगा",
            "ातीं",
            "नाओं",
            "नाएं",
            "ताओं",
            "ताएं",
            "ियाँ",
            "ियों",
            "ियां",
        ],
        "",
    ),
    (
        4,
        &[
            "ाकर",
            "ाइए",
            "ाईं",
            "ाया",
            "ेगी",
            "ेगा",
            "ोगी",
            "ोगे",
            "ाने",
            "ाना",
            "ाते",
            "ाती",
            "ाता",
            "तीं",
            "ाओं",
            "ाएं",
            "ुओं",
            "ुएं",
            "ुआं",
        ],
        "",
    ),
    (3, &["कर", "ाओ", "िए", "ाई", "ाए", "ने", "नी", "ना", "ते", "ीं", "ती", "ता", "ाँ", "ां", "ों", "ें"], ""),
    (2, &["ो", "े", "ू", "ु", "ी", "ि", "ा"], ""),
];

pub(super) fn indonesian(word: &mut Vec<char>) {
    let mut word = Indonesian { syllables: word.iter().filter(|c| vowel(**c)).count(), word, gone: "" };
    word.suffix(&["kah", "lah", "pun"]);
    word.suffix(&["ku", "mu", "nya"]);
    if word.first_prefix() {
        if word.last_suffix() {
            word.second_prefix();
        }
    } else {
        word.second_prefix();
        word.last_suffix();
    }
}

fn vowel(c: char) -> bool {
    matches!(c, 'a' | 'e' | 'i' | 'o' | 'u')
}

struct Indonesian<'a> {
    word: &'a mut Vec<char>,
    /// Nothing is cut from a word of two syllables.
    syllables: usize,
    /// The prefix that was cut. Which suffix may go depends on it.
    gone: &'static str,
}

impl Indonesian<'_> {
    fn suffix(&mut self, suffixes: &[&str]) -> bool {
        if self.syllables <= 2 {
            return false;
        }
        let Some(suffix) = suffixes.iter().find(|suffix| ends(self.word, suffix)) else { return false };
        self.word.truncate(self.word.len() - suffix.len());
        self.syllables -= 1;
        true
    }

    fn starts(&self, prefix: &str) -> bool {
        self.word.len() >= prefix.len() && prefix.chars().eq(self.word[..prefix.len()].iter().copied())
    }

    fn vowel_at(&self, at: usize) -> bool {
        self.word.get(at).is_some_and(|c| vowel(*c))
    }

    /// Cuts `length` characters from the front, leaving `first` there.
    fn cut(&mut self, length: usize, first: Option<char>, gone: &'static str) -> bool {
        self.word.drain(..length);
        if let Some(first) = first {
            self.word[0] = first;
        }
        self.syllables -= 1;
        self.gone = gone;
        true
    }

    fn first_prefix(&mut self) -> bool {
        if self.syllables <= 2 {
            return false;
        }
        // The prefix swallows the first letter of some words: `menyapu` is
        // from `sapu`, `penulis` from `tulis`.
        if self.starts("meny") && self.vowel_at(4) {
            return self.cut(3, Some('s'), "meng");
        }
        if self.starts("peny") && self.vowel_at(4) {
            return self.cut(3, Some('s'), "peng");
        }
        if self.starts("pen") && self.vowel_at(3) {
            return self.cut(2, Some('t'), "peng");
        }
        const PREFIXES: [(&str, &str); 11] = [
            ("meng", "meng"),
            ("men", "meng"),
            ("mem", "meng"),
            ("me", "meng"),
            ("peng", "peng"),
            ("peny", "peng"),
            ("pen", "peng"),
            ("pem", "peng"),
            ("di", "di"),
            ("ter", "ter"),
            ("ke", "ke"),
        ];
        match PREFIXES.iter().find(|(prefix, _)| self.starts(prefix)) {
            Some((prefix, gone)) => self.cut(prefix.len(), None, gone),
            None => false,
        }
    }

    fn second_prefix(&mut self) -> bool {
        if self.syllables <= 2 {
            return false;
        }
        let whole = |word: &str| self.word.len() == word.len() && self.starts(word);
        if self.starts("ber") || whole("belajar") {
            self.cut(3, None, "ber")
        } else if self.starts("be")
            && !self.vowel_at(2)
            && self.word.len() > 4
            && self.word[3..5] == ['e', 'r']
        {
            self.cut(2, None, "ber")
        } else if self.starts("per") || whole("pelajar") {
            self.cut(3, None, self.gone)
        } else if self.starts("pe") {
            self.cut(2, None, "pe")
        } else {
            false
        }
    }

    fn last_suffix(&mut self) -> bool {
        let gone = self.gone;
        if !matches!(gone, "ke" | "peng" | "pe") && ends(self.word, "kan") {
            return self.suffix(&["kan"]);
        }
        if !matches!(gone, "di" | "meng" | "ter") && ends(self.word, "an") {
            return self.suffix(&["an"]);
        }
        !matches!(gone, "ber" | "ke" | "peng") && back(self.word, 2) != 's' && self.suffix(&["i"])
    }
}
