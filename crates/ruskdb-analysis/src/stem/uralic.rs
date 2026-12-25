//! Finnish and Hungarian.

use super::{back, cut, ends, ends_in_any, replace};

fn vowel(c: char) -> bool {
    "aeiouy".contains(c)
}

pub(super) fn finnish(word: &mut Vec<char>) {
    if word.len() < 4 {
        return;
    }
    replace(word, &[('a', "äå"), ('o', "ö")]);
    while cut(word, &[(8, &["kin", "ko"], "")]) {}
    cut(word, &[(11, &["dellinen", "dellisuus"], "")]);
    cut(word, &[(5, &["lla", "tse", "sti"], ""), (5, &["ni"], ""), (5, &["aa"], "a")]);
    finnish_case(word);
    cut(word, &[(5, &["hde"], "ksi")]);
    if !cut(word, &[(4, &["ei", "at"], "")]) {
        cut(word, &[(3, &["t", "s", "j", "e", "a", "i"], "")]);
    }
    if word.len() > 8 && "eou".contains(back(word, 1)) {
        word.pop();
    }
    if word.len() > 4 && ends(word, "i") {
        word.pop();
    }
    if word.len() > 4 {
        word.dedup_by(|a, b| a == b && "kpt".contains(*a));
    }
}

fn finnish_case(word: &mut Vec<char>) {
    if cut(
        word,
        &[
            (8, &["nnen"], "s"),
            (8, &["ntena"], "s"),
            (8, &["tten", "eiden"], ""),
            (6, &["neen", "niin", "seen", "teen", "inen"], ""),
        ],
    ) {
        return;
    }
    if word.len() > 6 && back(word, 3) == 'h' && vowel(back(word, 2)) && back(word, 1) == 'n' {
        word.truncate(word.len() - 3);
        return;
    }
    if cut(
        word,
        &[
            (6, &["den"], "s"),
            (6, &["ksen"], "s"),
            (6, &["ssa", "sta", "lla", "lta", "tta", "ksi", "lle"], ""),
            (5, &["na", "ne", "nei"], ""),
            (4, &["ja", "ta"], ""),
            (4, &["a"], ""),
        ],
    ) {
        return;
    }
    if word.len() > 4 && ends(word, "n") {
        word.pop();
        if vowel(back(word, 1)) {
            word.pop();
        }
    }
}

pub(super) fn hungarian(word: &mut Vec<char>) {
    replace(word, &[('a', "á"), ('e', "éë"), ('i', "í"), ('o', "óõöő"), ('u', "úûüũű")]);
    hungarian_case(word);
    hungarian_possessive(word);
    cut(word, &[(4, &["ak", "ek", "ok"], ""), (3, &["k"], "")]);
    cut(word, &[(3, &["a", "e", "i", "o"], "")]);
}

fn hungarian_case(word: &mut Vec<char>) {
    // An ending that doubles the consonant before it takes one along.
    let doubled = |word: &[char], n: usize| !vowel(back(word, n)) && back(word, n) == back(word, n + 1);
    if cut(word, &[(6, &["kent"], "")]) {
        return;
    }
    const THREE: &[&str] =
        &["nak", "nek", "val", "vel", "ert", "rol", "ban", "ben", "bol", "nal", "nel", "hoz", "hez", "tol"];
    if cut(word, &[(5, THREE, "")]) {
        return;
    }
    if word.len() > 5 && ends_in_any(word, &["al", "el"]) && doubled(word, 3) {
        word.truncate(word.len() - 3);
        return;
    }
    if word.len() <= 4
        || cut(word, &[(4, &["at", "et", "ot", "va", "ve", "ra", "re", "ba", "be", "ul", "ig"], "")])
    {
        return;
    }
    if ends_in_any(word, &["on", "en"]) && !vowel(back(word, 3))
        || "ae".contains(back(word, 1)) && doubled(word, 2)
    {
        word.truncate(word.len() - 2);
    } else if "nt".contains(back(word, 1)) {
        word.pop();
    }
}

fn hungarian_possessive(word: &mut Vec<char>) {
    // Which ending is possible depends on whether a vowel stands before it.
    let long = word.len();
    let after_vowel = |n: usize| vowel(back(word, n));
    let length = if long > 6
        && (!after_vowel(5) && ends_in_any(word, &["atok", "otok", "etek"])
            || ends_in_any(word, &["itek", "itok"]))
    {
        4
    } else if long > 5
        && (!after_vowel(4) && ends_in_any(word, &["unk", "tok", "tek"])
            || after_vowel(4) && ends(word, "juk")
            || ends(word, "ink"))
    {
        3
    } else if long > 4
        && (!after_vowel(3) && ends_in_any(word, &["am", "em", "om", "ad", "ed", "od", "uk"])
            || after_vowel(3) && ends_in_any(word, &["nk", "ja", "je"])
            || ends_in_any(word, &["im", "id", "ik"]))
    {
        2
    } else if long > 3 {
        let fits = match back(word, 1) {
            'a' | 'e' => !after_vowel(2),
            'd' | 'm' => after_vowel(2),
            last => last == 'i',
        };
        usize::from(fits)
    } else {
        0
    };
    word.truncate(long - length);
}
