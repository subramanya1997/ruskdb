//! English names of time zones, for the letters `z` and `v`.
//!
//! The short ones are the abbreviations of the time zone database. Those of
//! regions that have only an offset there, such as `-03`, are written as
//! `GMT-03:00`, also where a long name is asked for.

use crate::Locale;
use crate::zone::{TimeZone, two_digits};

/// Which words a long name has besides `Time`, in winter and in summer.
#[derive(Clone, Copy)]
enum Words {
    Daylight,
    Summer,
    /// `Standard`, and no other time in summer.
    Standard,
    None,
}
use Words::{Daylight, Standard, Summer};

struct Names {
    /// The abbreviations in winter, in summer, and for both.
    short: [&'static str; 3],
    long: &'static str,
    words: Words,
    /// Minutes ahead of UTC in winter, which tells the three `CST` apart.
    offset: i32,
    /// The region that is meant where a text has one of the names.
    region: &'static str,
}

const fn names(
    short: [&'static str; 3],
    long: &'static str,
    words: Words,
    offset: i32,
    region: &'static str,
) -> Names {
    Names { short, long, words, offset, region }
}

/// If several have a name, a text means the first one.
const NAMES: [Names; 43] = [
    names(["UTC", "", "UTC"], "Coordinated Universal", Words::None, 0, "UTC"),
    // Java reads the summer times of Britain and Ireland as GMT.
    names(["GMT", "BST", "GMT"], "Greenwich Mean", Words::None, 0, "GMT"),
    names(["GMT", "IST", "GMT"], "Greenwich Mean", Words::None, 0, "GMT"),
    names(["EST", "EDT", "ET"], "Eastern", Daylight, -300, "America/New_York"),
    names(["CST", "CDT", "CT"], "Central", Daylight, -360, "America/Chicago"),
    names(["MST", "MDT", "MT"], "Mountain", Daylight, -420, "America/Denver"),
    names(["PST", "PDT", "PT"], "Pacific", Daylight, -480, "America/Los_Angeles"),
    names(["AKST", "AKDT", "AKT"], "Alaska", Daylight, -540, "America/Juneau"),
    names(["HAST", "HADT", "HAT"], "Hawaii-Aleutian", Daylight, -600, "America/Adak"),
    names(["HST", "", "HST"], "Hawaii-Aleutian", Standard, -600, "Pacific/Honolulu"),
    names(["AST", "ADT", "AT"], "Atlantic", Daylight, -240, "America/Halifax"),
    names(["NST", "NDT", "NT"], "Newfoundland", Daylight, -210, "America/St_Johns"),
    names(["CST", "CDT", "CT"], "Cuba", Daylight, -300, "America/Havana"),
    names(["WET", "WEST", "WET"], "Western European", Summer, 0, "Atlantic/Canary"),
    names(["CET", "CEST", "CET"], "Central European", Summer, 60, "Europe/Paris"),
    names(["EET", "EEST", "EET"], "Eastern European", Summer, 120, "Europe/Bucharest"),
    names(["MSK", "", "MSK"], "Moscow", Standard, 180, "Europe/Moscow"),
    names(["IST", "IDT", "IT"], "Israel", Daylight, 120, "Asia/Jerusalem"),
    names(["WAT", "", "WAT"], "West Africa", Words::None, 60, "Africa/Lagos"),
    names(["CAT", "", "CAT"], "Central Africa", Words::None, 120, "Africa/Maputo"),
    names(["EAT", "", "EAT"], "East Africa", Words::None, 180, "Africa/Nairobi"),
    names(["SAST", "", "SAST"], "South Africa", Standard, 120, "Africa/Johannesburg"),
    names(["PKT", "", "PKT"], "Pakistan", Standard, 300, "Asia/Karachi"),
    names(["IST", "", "IST"], "India", Standard, 330, "Asia/Kolkata"),
    names(["WIB", "", "WIB"], "Western Indonesia", Words::None, 420, "Asia/Jakarta"),
    names(["WITA", "", "WITA"], "Central Indonesia", Words::None, 480, "Asia/Makassar"),
    names(["WIT", "", "WIT"], "Eastern Indonesia", Words::None, 540, "Asia/Jayapura"),
    names(["CST", "", "CT"], "China", Standard, 480, "Asia/Shanghai"),
    names(["CST", "", "CT"], "Taiwan", Standard, 480, "Asia/Taipei"),
    names(["HKT", "", "HKT"], "Hong Kong", Standard, 480, "Asia/Hong_Kong"),
    names(["PST", "", "PT"], "Philippine", Standard, 480, "Asia/Manila"),
    names(["JST", "", "JT"], "Japan", Standard, 540, "Asia/Tokyo"),
    names(["KST", "", "KT"], "Korean", Standard, 540, "Asia/Seoul"),
    names(["AWST", "", "AWT"], "Australian Western", Standard, 480, "Australia/Perth"),
    names(["ACST", "ACDT", "ACT"], "Australian Central", Daylight, 570, "Australia/Adelaide"),
    names(["AEST", "AEDT", "AET"], "Australian Eastern", Daylight, 600, "Australia/Sydney"),
    names(["NZST", "NZDT", "NZT"], "New Zealand", Daylight, 720, "Pacific/Auckland"),
    names(["ChST", "", "ChST"], "Chamorro", Standard, 600, "Pacific/Guam"),
    names(["SST", "", "SST"], "American Samoa", Standard, -660, "Pacific/Pago_Pago"),
    // The database has only offsets for these.
    names(["WET", "WEST", "WET"], "Western European", Summer, 0, "Africa/Casablanca"),
    names(["WET", "WEST", "WET"], "Western European", Summer, 0, "Africa/El_Aaiun"),
    names(["MSK", "", "MSK"], "Moscow", Standard, 180, "Europe/Minsk"),
    names(["IST", "", "IST"], "India", Standard, 330, "Asia/Colombo"),
];

/// Those of `NAMES` that are known outside of English too.
const ROOT: [&str; 4] = ["EST", "EDT", "ET", "EEST"];

impl Names {
    /// In winter, in summer, and for both.
    fn long(&self) -> [String; 3] {
        let (winter, summer) = match self.words {
            Words::Daylight => ("Standard ", "Daylight "),
            Words::Summer => ("Standard ", "Summer "),
            Words::Standard => ("Standard ", "Standard "),
            Words::None => ("", ""),
        };
        let summer = match self.short[1] {
            "BST" => "British Summer Time".to_owned(),
            "IST" => "Irish Standard Time".to_owned(),
            _ => format!("{} {summer}Time", self.long),
        };
        [format!("{} {winter}Time", self.long), summer, format!("{} Time", self.long)]
    }
}

/// The name of a zone at a moment, or with `generic` one that does not
/// depend on it. Outside of English it is the offset.
pub(crate) fn name(zone: &TimeZone, seconds: i64, full: bool, generic: bool, locale: Locale) -> String {
    let Some(region) = zone.region() else { return zone.to_string() };
    let (abbreviation, offset, summer) = region.abbreviation_at(seconds);
    let by_offset = || {
        let offset = if generic { region.standard_offset } else { offset };
        TimeZone::fixed("GMT", offset).to_string()
    };
    if locale == Locale::Root {
        return if region.abbreviation == "UTC" { "UTC".to_owned() } else { by_offset() };
    }
    let find = |abbreviation: &str, offset: i32, summer: bool| {
        let winter_offset = if summer { offset - 3600 } else { offset };
        NAMES.iter().find(|names| {
            names.short[usize::from(summer)] == abbreviation && names.offset * 60 == winter_offset
        })
    };
    // The names of the past, like `LMT`, are not used even for the past.
    let names = NAMES
        .iter()
        .find(|names| names.region == region.id)
        .or_else(|| find(&abbreviation, offset, summer))
        .or_else(|| find(&region.abbreviation, region.standard_offset, false));
    let which = if generic { 2 } else { usize::from(summer) };
    match names.filter(|names| !names.short[which].is_empty()) {
        Some(names) if full => names.long()[which].clone(),
        Some(names) => names.short[which].to_owned(),
        None => by_offset(),
    }
}

/// The longest name that `text` starts with: its zone and its length.
pub(crate) fn prefix(text: &[u8], full: bool, locale: Locale) -> Option<(TimeZone, usize)> {
    let mut best: Option<(&Names, usize)> = None;
    let mut consider = |names: &'static Names, name: &str| {
        let longer = best.is_none_or(|(_, length)| name.len() > length);
        if !name.is_empty() && longer && text.starts_with(name.as_bytes()) {
            best = Some((names, name.len()));
        }
    };
    for names in &NAMES {
        if full && locale == Locale::English {
            names.long().iter().for_each(|name| consider(names, name));
        } else if !full {
            let known = |name: &&&str| locale == Locale::English || ROOT.contains(name);
            names.short.iter().filter(known).for_each(|name| consider(names, name));
        }
    }
    let (names, length) = best?;
    // `GMT+01:00` is an offset, and no name with something after it.
    let offset = matches!(text.get(length), Some(b'+' | b'-')) && two_digits(text, length + 1).is_some();
    if offset && names.offset == 0 {
        return None;
    }
    Some((TimeZone::parse(names.region).ok()?, length))
}
