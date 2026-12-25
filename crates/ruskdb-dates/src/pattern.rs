//! Custom date patterns: the letters of Java's `DateTimeFormatter`, turned
//! into a list of items that both parsing and printing follow.

use crate::named;

/// What a part of a date says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Field {
    Era,
    YearOfEra,
    Year,
    Quarter,
    Month,
    Day,
    DayOfYear,
    /// Days since 1858-11-17.
    JulianDay,
    /// The nth seven days of a month, whatever day the month starts with.
    AlignedWeek,
    WeekYear,
    Week,
    WeekOfMonth,
    /// Monday is 1.
    Weekday,
    /// 1 for the day a week starts with.
    LocalWeekday,
    HalfDay,
    /// 0 to 11.
    HalfDayHour,
    /// 1 to 12.
    HalfDayClockHour,
    Hour,
    /// 1 to 24.
    ClockHour,
    Minute,
    Second,
    Nano,
    MilliOfDay,
    NanoOfDay,
    Offset,
}

impl Field {
    pub const COUNT: usize = Field::Offset as usize + 1;
}

/// Which signs a number may have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Sign {
    Never,
    /// A minus sign for negative numbers.
    Minus,
    /// The same, and a plus sign when there are more digits than the least
    /// number, which is then required.
    PlusIfLong,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Width {
    Short,
    Full,
    Narrow,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Item {
    Literal(Box<str>),
    Number {
        field: Field,
        min: usize,
        max: usize,
        sign: Sign,
        /// Digits that belong to the numbers that follow without anything
        /// in between, as in `yyyyMMdd`.
        reserved: usize,
    },
    /// The last two digits of a year from 2000 to 2099.
    ShortYear {
        field: Field,
        reserved: usize,
    },
    Fraction {
        min: usize,
        max: usize,
        /// What stands before the digits, as part of the fraction.
        point: Option<char>,
    },
    Text {
        field: Field,
        width: Width,
    },
    /// `noon`, `in the evening`.
    DayPeriod(Width),
    Offset {
        minutes: Minutes,
        seconds: bool,
        colon: bool,
        /// How no offset at all is written.
        zero: &'static str,
    },
    /// `GMT+1`, or `GMT+01:00` in full.
    LocalOffset {
        full: bool,
    },
    ZoneId,
    ZoneName {
        full: bool,
        /// Without saying whether daylight saving time applies.
        generic: bool,
    },
    Optional(Vec<Item>),
    /// The first of two that fits.
    Either(Box<[Item; 2]>),
    /// Filled up with spaces on the left.
    Padded {
        width: usize,
        item: Box<Item>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Minutes {
    Always,
    IfAny,
}

/// More brackets inside each other than this are refused, as following
/// them takes stack space.
const MAX_DEPTH: usize = 64;

/// The items a pattern stands for, or what is wrong with it. Only the
/// pattern of a `named` format may have parts in braces.
pub(crate) fn compile(pattern: &str, named: bool) -> Result<Vec<Item>, String> {
    let mut builder = Builder::default();
    let chars: Vec<char> = pattern.chars().collect();
    let mut at = 0;
    while at < chars.len() {
        let c = chars[at];
        match c {
            'a'..='z' | 'A'..='Z' => {
                let count = run(&chars, at);
                at += count;
                let (letter, count) = if c == 'p' {
                    let letter =
                        chars.get(at).copied().filter(char::is_ascii_alphabetic).ok_or_else(|| {
                            format!("Pad letter 'p' must be followed by valid pad pattern: {pattern}")
                        })?;
                    builder.pad = Some(count);
                    let count = run(&chars, at);
                    at += count;
                    (letter, count)
                } else {
                    (c, count)
                };
                builder.letters(letter, count)?;
            }
            '\'' => {
                let (text, next) = quoted(&chars, at)
                    .ok_or_else(|| format!("Pattern ends with an incomplete string literal: {pattern}"))?;
                builder.literal(&text);
                at = next;
            }
            '[' => {
                builder.open()?;
                at += 1;
            }
            ']' => {
                builder.close().ok_or("Pattern invalid as it contains ] without previous [")?;
                at += 1;
            }
            '{' if named => {
                let name: String = chars[at + 1..].iter().take_while(|&&c| c != '}').collect();
                at += name.len() + 2;
                let item = named::part(&name).ok_or_else(|| format!("Unknown part: {name}"))?;
                builder.part(item);
            }
            '{' | '}' | '#' => return Err(format!("Pattern includes reserved character: '{c}'")),
            c => {
                builder.literal(c.encode_utf8(&mut [0; 4]));
                at += 1;
            }
        }
    }
    Ok(builder.finish())
}

/// How often the letter at `at` is repeated.
fn run(chars: &[char], at: usize) -> usize {
    chars[at..].iter().take_while(|&&c| c == chars[at]).count()
}

/// The text of a quoted literal, in which two quotes stand for one, and
/// where the pattern goes on. A literal without text is a quote.
fn quoted(chars: &[char], start: usize) -> Option<(String, usize)> {
    let mut text = String::new();
    let mut at = start + 1;
    loop {
        match (chars.get(at)?, chars.get(at + 1)) {
            ('\'', Some('\'')) => {
                text.push('\'');
                at += 2;
            }
            ('\'', _) => break,
            (&c, _) => {
                text.push(c);
                at += 1;
            }
        }
    }
    Some((if text.is_empty() { "'".to_owned() } else { text }, at + 1))
}

/// Collects items, and gives numbers without anything in between their
/// share of the digits.
#[derive(Default)]
struct Builder {
    items: Vec<Item>,
    /// The items around the optional sections that are open.
    outer: Vec<Vec<Item>>,
    /// The number of `items` that takes the digits which the numbers after
    /// it leave.
    first_number: Option<usize>,
    pad: Option<usize>,
}

impl Builder {
    fn push(&mut self, item: Item) {
        self.first_number = None;
        self.add(item);
    }

    fn add(&mut self, item: Item) {
        self.items.push(match self.pad.take() {
            Some(width) => Item::Padded { width, item: Box::new(item) },
            None => item,
        });
    }

    fn literal(&mut self, text: &str) {
        self.push(Item::Literal(text.into()));
    }

    /// `width` is the number of digits, if it is fixed.
    fn number(&mut self, item: Item, width: Option<usize>) {
        let first = self.first_number.and_then(|i| self.items.get_mut(i));
        if let (Some(width), Some(Item::Number { reserved, .. } | Item::ShortYear { reserved, .. })) =
            (width, first)
        {
            *reserved += width;
            return self.add(item);
        }
        self.add(item);
        self.first_number = Some(self.items.len() - 1);
    }

    fn part(&mut self, item: Item) {
        match item {
            Item::Number { min, max, sign, .. } => {
                self.number(item, (min == max && sign == Sign::Never).then_some(min));
            }
            item => self.push(item),
        }
    }

    fn open(&mut self) -> Result<(), String> {
        if self.outer.len() == MAX_DEPTH {
            return Err(format!("Pattern has more than {MAX_DEPTH} optional sections inside each other"));
        }
        self.first_number = None;
        self.outer.push(std::mem::take(&mut self.items));
        Ok(())
    }

    fn close(&mut self) -> Option<()> {
        let outer = self.outer.pop()?;
        let section = std::mem::replace(&mut self.items, outer);
        self.first_number = None;
        if !section.is_empty() {
            self.items.push(Item::Optional(section));
        }
        Some(())
    }

    fn finish(mut self) -> Vec<Item> {
        while self.close().is_some() {}
        self.items
    }

    fn letters(&mut self, letter: char, count: usize) -> Result<(), String> {
        use Field::*;
        let too_many = || Err(format!("Too many pattern letters: {letter}"));
        match (letter, count) {
            ('u' | 'y' | 'Y', _) => {
                let field = match letter {
                    'u' => Year,
                    'y' => YearOfEra,
                    _ => WeekYear,
                };
                if count == 2 {
                    self.number(Item::ShortYear { field, reserved: 0 }, Some(2));
                    return Ok(());
                }
                let sign = if count < 4 { Sign::Minus } else { Sign::PlusIfLong };
                self.at_least(field, count, sign, letter != 'Y')
            }
            ('M' | 'L', 1..=2) => self.plain(Month, count),
            ('Q' | 'q', 1..=2) => self.plain(Quarter, count),
            ('M' | 'L', 3..=5) => self.text(Month, count),
            ('Q' | 'q', 3..=5) => self.text(Quarter, count),
            ('E', 1..=5) => self.text(Weekday, count.max(3)),
            ('c', 2) => Err("Invalid pattern \"cc\"".to_owned()),
            ('e' | 'c', 1..=2) => self.fixed(LocalWeekday, count),
            ('e' | 'c', 3..=5) => self.text(Weekday, count),
            ('w', 1..=2) => {
                self.number(number(Week, count, 2, Sign::Never), (count == 2).then_some(2));
                Ok(())
            }
            ('W', 1) => self.fixed(WeekOfMonth, 1),
            ('G', 1..=5) => self.text(Era, count.max(3)),
            ('a', 1) => self.text(HalfDay, 3),
            ('B', 1 | 4 | 5) => {
                self.push(Item::DayPeriod(width(count)));
                Ok(())
            }
            ('B', _) | ('v', 2 | 3 | 5..) => Err(format!("Wrong number of pattern letters: {letter}")),
            ('D', 1) => self.plain(DayOfYear, 1),
            ('D', 2..=3) => {
                let width = (count == 3).then_some(3);
                self.number(number(DayOfYear, count, 3, Sign::Never), width);
                Ok(())
            }
            ('d', 1..=2) => self.plain(Day, count),
            ('F', 1) => self.plain(AlignedWeek, 1),
            ('h', 1..=2) => self.plain(HalfDayClockHour, count),
            ('H', 1..=2) => self.plain(Hour, count),
            ('k', 1..=2) => self.plain(ClockHour, count),
            ('K', 1..=2) => self.plain(HalfDayHour, count),
            ('m', 1..=2) => self.plain(Minute, count),
            ('s', 1..=2) => self.plain(Second, count),
            ('S', 1..=9) => {
                self.number(Item::Fraction { min: count, max: count, point: None }, Some(count));
                Ok(())
            }
            ('S', _) => Err(format!("Minimum width must be from 0 to 9 inclusive but was {count}")),
            ('n', _) => self.at_least(Nano, count, Sign::Never, true),
            ('A', _) => self.at_least(MilliOfDay, count, Sign::Never, true),
            ('N', _) => self.at_least(NanoOfDay, count, Sign::Never, true),
            ('g', _) => self.at_least(JulianDay, count, Sign::Minus, true),
            ('V', 2) => {
                self.push(Item::ZoneId);
                Ok(())
            }
            ('V', _) => Err("Pattern letter count must be 2: V".to_owned()),
            ('z', 1..=4) | ('v', 1 | 4) => {
                self.push(Item::ZoneName { full: count == 4, generic: letter == 'v' });
                Ok(())
            }
            ('O', 1 | 4) | ('Z', 4) => {
                self.push(Item::LocalOffset { full: count == 4 });
                Ok(())
            }
            ('O', _) => Err("Pattern letter count must be 1 or 4: O".to_owned()),
            ('Z', 1..=3) => self.offset(2, "+0000"),
            ('Z', 5) => self.offset(5, "Z"),
            ('X', 1..=5) => self.offset(count, "Z"),
            ('x', 1..=5) => self.offset(count, ["+00", "+0000", "+00:00", "+0000", "+00:00"][count - 1]),
            _ if "MLQqEecwWGaDdFhHkKmszZXx".contains(letter) => too_many(),
            _ => Err(format!("Unknown pattern letter: {letter}")),
        }
    }

    /// One letter for a number of any length, two for exactly two digits.
    fn plain(&mut self, field: Field, count: usize) -> Result<(), String> {
        if count == 2 {
            return self.fixed(field, 2);
        }
        self.number(number(field, 1, 19, Sign::Minus), None);
        Ok(())
    }

    fn fixed(&mut self, field: Field, width: usize) -> Result<(), String> {
        self.number(number(field, width, width, Sign::Never), Some(width));
        Ok(())
    }

    fn at_least(&mut self, field: Field, min: usize, sign: Sign, limited: bool) -> Result<(), String> {
        if limited && min > 19 {
            return Err(format!("The minimum width must be from 1 to 19 inclusive but was {min}"));
        }
        self.number(number(field, min, 19, sign), None);
        Ok(())
    }

    fn text(&mut self, field: Field, count: usize) -> Result<(), String> {
        self.push(Item::Text { field, width: width(count) });
        Ok(())
    }

    fn offset(&mut self, count: usize, zero: &'static str) -> Result<(), String> {
        self.push(Item::Offset {
            minutes: if count == 1 { Minutes::IfAny } else { Minutes::Always },
            seconds: count > 3,
            colon: count == 3 || count == 5,
            zero,
        });
        Ok(())
    }
}

fn number(field: Field, min: usize, max: usize, sign: Sign) -> Item {
    Item::Number { field, min, max, sign, reserved: 0 }
}

fn width(count: usize) -> Width {
    match count {
        4 => Width::Full,
        5 => Width::Narrow,
        _ => Width::Short,
    }
}
