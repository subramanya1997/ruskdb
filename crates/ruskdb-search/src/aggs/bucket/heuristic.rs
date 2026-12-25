//! How much more frequent something is among some documents than among
//! others, as a number to rank it by.

use ruskdb_common::Result;
use ruskdb_script::{Context, Env};

use crate::aggs::answer::Finishing;
use crate::aggs::options::{Options, not_yet, refused};
use crate::aggs::script::Scripted;

/// What terms are ranked by.
pub(super) enum Heuristic {
    Formula(Formula),
    Script(Scripted),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Formula {
    /// How much its share grows, times how many times as large it gets.
    Jlh,
    MutualInformation(Compared),
    ChiSquare(Compared),
    /// How close the thing and the documents are, by a distance made for
    /// numbers of pages a search engine finds.
    Gnd {
        superset: bool,
    },
    /// The share of all documents with it that were found.
    Percentage,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Compared {
    /// Whether what is less frequent than elsewhere counts as well.
    negatives: bool,
    /// Whether the documents found are part of what they are compared with.
    superset: bool,
}

/// Numbers of documents.
#[derive(Debug, Clone, Copy)]
pub(super) struct Counts {
    /// Found, with the thing and in total.
    pub found: u64,
    pub all_found: u64,
    /// The same of what they are compared with.
    pub known: u64,
    pub all_known: u64,
}

const NAMES: [&str; 7] =
    ["jlh", "mutual_information", "chi_square", "gnd", "percentage", "p_value", "script_heuristic"];

impl Heuristic {
    pub fn parse(options: &Options<'_>) -> Result<Self> {
        let mut chosen = None;
        for name in NAMES {
            let Some(own) = options.object(name)? else { continue };
            if chosen.is_some() {
                return Err(refused(format!("[{}] takes only one way to rank terms", options.kind())));
            }
            let superset =
                || Ok::<_, ruskdb_common::Error>(own.flag("background_is_superset")?.unwrap_or(true));
            let compared = || {
                Ok::<_, ruskdb_common::Error>(Compared {
                    negatives: own.flag("include_negatives")?.unwrap_or(false),
                    superset: superset()?,
                })
            };
            chosen = Some(match name {
                "jlh" => Self::Formula(Formula::Jlh),
                "mutual_information" => Self::Formula(Formula::MutualInformation(compared()?)),
                "chi_square" => Self::Formula(Formula::ChiSquare(compared()?)),
                "gnd" => Self::Formula(Formula::Gnd { superset: superset()? }),
                "percentage" => Self::Formula(Formula::Percentage),
                "script_heuristic" => Self::Script(Scripted::parse(&own, Context::ScriptHeuristic)?),
                name => return Err(not_yet(format!("[{name}] in [{}]", options.kind()))),
            });
            own.done()?;
        }
        Ok(chosen.unwrap_or(Self::Formula(Formula::Jlh)))
    }

    pub fn script(&self) -> Option<&Scripted> {
        match self {
            Self::Formula(_) => None,
            Self::Script(script) => Some(script),
        }
    }

    /// What computes the scores of an answer.
    pub fn scores<'a>(&'a self, finishing: &'a Finishing<'_>) -> Result<Box<Scores<'a>>> {
        Ok(match self {
            Self::Formula(formula) => {
                Box::new(|counts| formula.check(counts).map(|()| formula.score(counts)))
            }
            Self::Script(script) => {
                let mut script = script.start(finishing)?;
                Box::new(move |Counts { found, all_found, known, all_known }| {
                    let put = |env: &mut Env| {
                        env.set_count("_subset_freq", found);
                        env.set_count("_subset_size", all_found);
                        env.set_count("_superset_freq", known);
                        env.set_count("_superset_size", all_known);
                    };
                    script.with(put, Env::run_double)
                })
            }
        })
    }
}

type Scores<'a> = dyn FnMut(Counts) -> Result<f64> + 'a;

impl Formula {
    /// Documents that stand for several make more of a thing than there are
    /// documents.
    fn check(self, Counts { found, all_found, known, .. }: Counts) -> Result<()> {
        let (name, within) = match self {
            Self::Jlh => ("JLHScore", false),
            Self::Percentage => ("PercentageScore", false),
            Self::Gnd { superset } => ("GND", superset),
            Self::MutualInformation(compared) => ("MutualInformation", compared.superset),
            Self::ChiSquare(compared) => ("ChiSquare", compared.superset),
        };
        if found > all_found {
            return Err(refused(format!("subsetFreq > subsetSize, in {name}")));
        }
        if within && found > known {
            return Err(refused(
                "subsetFreq > supersetFreq: more was found than there is in what it is compared with. If that is \
                 intended, set \"background_is_superset\": false",
            ));
        }
        Ok(())
    }

    /// Only what is above zero is worth showing.
    pub fn score(self, counts: Counts) -> f64 {
        let Counts { found, all_found, known, all_known } = counts;
        if all_found == 0 || all_known == 0 {
            return 0.0;
        }
        let share = |some: u64, all: u64| some as f64 / all as f64;
        match self {
            Self::Jlh => {
                // Infinitely more frequent is nothing to go by.
                let (own, other) = (share(found, all_found), share(known.max(1), all_known));
                if own > other { (own - other) * (own / other) } else { 0.0 }
            }
            Self::Percentage if known == 0 => 0.0,
            Self::Percentage => share(found, known),
            Self::Gnd { superset } => gnd(counts, superset),
            Self::MutualInformation(compared) => compared.score(counts, |table| {
                let [[both, only_with], [only_found, neither]] = table.cells;
                let part = |n: f64, row: f64, column: f64| match n == 0.0 {
                    true => 0.0,
                    false => n / table.all * (table.all * n / (row * column)).log2(),
                };
                part(both, table.with, table.found)
                    + part(only_with, table.with, table.others)
                    + part(only_found, table.without, table.found)
                    + part(neither, table.without, table.others)
            }),
            Self::ChiSquare(compared) => compared.score(counts, |table| {
                let [[both, only_with], [only_found, neither]] = table.cells;
                let apart = both * neither - only_with * only_found;
                table.all * apart * apart / (table.with * table.without * table.found * table.others)
            }),
        }
    }
}

/// Documents by whether they have the thing (rows) and whether they were
/// found (columns).
struct Table {
    cells: [[f64; 2]; 2],
    with: f64,
    without: f64,
    found: f64,
    others: f64,
    all: f64,
}

impl Compared {
    fn score(self, counts: Counts, score: impl Fn(&Table) -> f64) -> f64 {
        let Counts { found, all_found, known, all_known } = counts;
        let [found, all_found, known, all_known] = [found, all_found, known, all_known].map(|n| n as f64);
        // The others, with the thing and in total.
        let (with, others) = match self.superset {
            true => (known - found, all_known - all_found),
            false => (known, all_known),
        };
        let cells = [[found, with], [all_found - found, others - with]];
        let table = Table {
            with: found + with,
            without: cells[1][0] + cells[1][1],
            found: all_found,
            others,
            all: all_found + others,
            cells,
        };
        let score = score(&table);
        let less = found / all_found < with / others;
        if score.is_finite() && (self.negatives || !less) { score } else { f64::NEG_INFINITY }
    }
}

fn gnd(Counts { found, all_found, known, all_known }: Counts, superset: bool) -> f64 {
    if found == 0 {
        return 0.0;
    }
    let (with, all) = match superset {
        true => (known, all_known),
        false => (known + found, all_known + all_found),
    };
    if with == all_found && with == found {
        // They always come together.
        return 1.0;
    }
    let [both, with, all_found, all] = [found, with, all_found, all].map(|n| (n as f64).ln());
    let distance = (with.max(all_found) - both) / (all - with.min(all_found));
    (-distance).exp()
}
