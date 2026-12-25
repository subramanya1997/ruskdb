//! German, Norwegian and Swedish.

use super::{back, cut, ends, replace};
use crate::unicode::is_letter;

pub(super) fn german_light(word: &mut Vec<char>) {
    replace(word, &[('a', "àáâä"), ('o', "òóôö"), ('i', "ìíîï"), ('u', "ùúûü")]);
    if !cut(word, &[(5, &["ern"], ""), (4, &["em", "en", "er", "es"], ""), (3, &["e"], "")])
        && word.len() > 3
        && ends(word, "s")
        && before_st(back(word, 2))
    {
        word.pop();
    }
    if !cut(word, &[(5, &["est"], ""), (4, &["er", "en"], "")])
        && word.len() > 4
        && ends(word, "st")
        && before_st(back(word, 3))
    {
        word.truncate(word.len() - 2);
    }
}

/// Letters an ending `s` or `st` can follow.
fn before_st(c: char) -> bool {
    "bdfghklmnt".contains(c)
}

pub(super) fn german_minimal(word: &mut Vec<char>) {
    if word.len() < 5 {
        return;
    }
    replace(word, &[('a', "ä"), ('o', "ö"), ('u', "ü")]);
    cut(word, &[(6, &["nen"], ""), (5, &["en", "se", "es", "er"], ""), (0, &["e", "n", "r", "s"], "")]);
}

/// Letter groups the older German stemmer counts as one letter while it
/// cuts, and what it writes for them.
const GROUPS: [(&str, char); 6] =
    [("sch", '$'), ("ch", '§'), ("ei", '%'), ("ie", '&'), ("ig", '#'), ("st", '!')];

pub(super) fn german(word: &mut Vec<char>) {
    *word = word.iter().collect::<String>().to_lowercase().chars().collect();
    if !word.iter().all(|c| is_letter(*c)) {
        return;
    }
    let saved = fold_groups(word);
    strip(word, saved);
    if word.len() > 5 && ends(word, "erin*") {
        word.pop();
        strip(word, saved);
    }
    if let Some(last) = word.last_mut().filter(|c| **c == 'z') {
        *last = 'x';
    }
    unfold_groups(word);
    // The participle's prefix, where it follows another `ge`.
    if word.len() > 4
        && let Some(at) = word.windows(4).position(|w| w == ['g', 'e', 'g', 'e'])
    {
        word.drain(at..at + 2);
    }
}

/// Gives the number of letters saved.
fn fold_groups(word: &mut Vec<char>) -> usize {
    let mut saved = 0;
    let mut at = 0;
    while at < word.len() {
        match word[at] {
            c if at > 0 && c == word[at - 1] => word[at] = '*',
            'ä' => word[at] = 'a',
            'ö' => word[at] = 'o',
            'ü' => word[at] = 'u',
            'ß' => {
                word[at] = 's';
                word.insert(at + 1, 's');
                saved += 1;
            }
            _ => {}
        }
        let rest = &word[at..];
        let group = GROUPS.iter().find(|(letters, _)| {
            rest.len() >= letters.len() && letters.chars().eq(rest[..letters.len()].iter().copied())
        });
        if let Some((letters, sign)) = group {
            word[at] = *sign;
            word.drain(at + 1..at + letters.len());
            saved += letters.len() - 1;
        }
        at += 1;
    }
    saved
}

fn unfold_groups(word: &mut Vec<char>) {
    let folded = std::mem::take(word);
    for c in folded {
        match GROUPS.iter().find(|(_, sign)| *sign == c) {
            Some((letters, _)) => word.extend(letters.chars()),
            None if c == '*' => word.extend(word.last().copied()),
            None => word.push(c),
        }
    }
}

/// Cuts endings until none is left.
fn strip(word: &mut Vec<char>, saved: usize) {
    while word.len() > 3 {
        let length = word.len() + saved;
        if length > 5 && ends(word, "nd") || length > 4 && (ends(word, "em") || ends(word, "er")) {
            word.truncate(word.len() - 2);
        } else if "esnt".contains(back(word, 1)) {
            word.pop();
        } else {
            return;
        }
    }
}

/// The two written forms of Norwegian share most endings.
#[derive(Clone, Copy, PartialEq)]
enum Written {
    Bokmal,
    Nynorsk,
}

pub(super) fn norwegian_light(word: &mut Vec<char>) {
    norwegian(word, Written::Bokmal);
}

pub(super) fn nynorsk_light(word: &mut Vec<char>) {
    norwegian(word, Written::Nynorsk);
}

fn norwegian(word: &mut Vec<char>, written: Written) {
    drop_genitive(word);
    let _ = match written {
        Written::Bokmal => cut(
            word,
            &[
                (7, &["heter", "heten"], ""),
                (5, &["dom", "het"], ""),
                (7, &["elser", "elsen"], ""),
                (6, &["ende", "else", "este", "eren"], ""),
                (5, &["ere", "est", "ene"], ""),
                (4, &["er", "en", "et", "st", "te"], ""),
                (3, &["a", "e", "n"], ""),
            ],
        ),
        Written::Nynorsk => cut(
            word,
            &[
                (7, &["heita"], ""),
                (8, &["heiter", "leiken", "leikar"], ""),
                (5, &["dom"], ""),
                (6, &["heit", "semd", "leik"], ""),
                (7, &["elser", "elsen"], ""),
                (6, &["ande", "else", "aste", "aren"], ""),
                (5, &["are", "ast", "ene", "ane"], ""),
                (4, &["er", "en", "et", "ar", "te"], ""),
                (3, &["a", "e", "n"], ""),
            ],
        ),
    };
}

pub(super) fn norwegian_minimal(word: &mut Vec<char>) {
    drop_genitive(word);
    cut(word, &[(5, &["ene"], ""), (4, &["er", "en", "et"], ""), (3, &["a", "e"], "")]);
}

pub(super) fn nynorsk_minimal(word: &mut Vec<char>) {
    drop_genitive(word);
    cut(word, &[(5, &["ene", "ane"], ""), (4, &["er", "en", "et", "ar"], ""), (3, &["a", "e"], "")]);
}

pub(super) fn swedish_light(word: &mut Vec<char>) {
    drop_genitive(word);
    cut(
        word,
        &[
            (7, &["elser", "heten"], ""),
            (6, &["arne", "erna", "ande", "else", "aste", "orna", "aren"], ""),
            (5, &["are", "ast", "het"], ""),
            (4, &["ar", "er", "or", "en", "at", "te", "et"], ""),
            (3, &["a", "e", "n", "t"], ""),
        ],
    );
}

fn drop_genitive(word: &mut Vec<char>) {
    cut(word, &[(4, &["s"], "")]);
}
