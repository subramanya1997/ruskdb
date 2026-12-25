//! `ip_prefix`: a bucket for each network that addresses are in.

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};

use ruskdb_common::Result;
use ruskdb_split::ip_text;

use super::tally::{Codes, Tally};
use crate::aggs::answer::{Answer, Bucket, Finishing, object};
use crate::aggs::block::{Block, Collector, NOWHERE, Subs};
use crate::aggs::column::{Column, Fetched};
use crate::aggs::options::{Options, refused};
use crate::aggs::partial::{Group, Keyed, Partial, join_keyed};
use crate::aggs::source::{Accepts, Binding, Shape, Source, Values};
use crate::aggs::tree::{Agg, Aggregation, Bound, Level, Segment};
use crate::aggs::value::Key;

pub(crate) struct Prefixes {
    source: Source,
    network: Network,
    length: u32,
    least: u64,
    appended: bool,
    keyed: bool,
}

/// What addresses of a network have in common.
#[derive(Debug, Clone, Copy)]
struct Network {
    /// Whether all of an address counts, or its last four bytes.
    wide: bool,
    mask: u128,
}

impl Network {
    fn new(wide: bool, length: u32) -> Self {
        let bits = if wide { u128::BITS } else { u32::BITS };
        let ones = u128::MAX.checked_shl(bits - length).unwrap_or(0);
        Self { wide, mask: if wide { ones } else { ones & u128::from(u32::MAX) } }
    }

    fn of(self, address: u128) -> u128 {
        address & self.mask
    }

    fn text(self, network: u128) -> String {
        match self.wide {
            true => ip_text(Ipv6Addr::from(network)),
            false => Ipv4Addr::from(network as u32).to_string(),
        }
    }
}

impl Prefixes {
    pub fn parse(options: &Options<'_>) -> Result<Self> {
        let wide = options.flag("is_ipv6")?.unwrap_or(false);
        let most = if wide { 128 } else { 32 };
        let asked = options.whole("prefix_length")?;
        let length = asked.unwrap_or(-1);
        let length = u32::try_from(length).ok().filter(|length| *length <= most).ok_or_else(|| {
            let reason = format!("[prefix_length] must be in range [0, {most}] while value is [{length}]");
            match asked {
                Some(..0) => options.failed("prefix_length", refused(reason)),
                _ => refused(reason),
            }
        })?;
        let least = options.whole("min_doc_count")?.unwrap_or(1);
        if !(1..=i64::from(i32::MAX)).contains(&least) {
            let reason =
                format!("[min_doc_count] must be in range [1, {}] while value is [{least}]", i32::MAX);
            return Err(options.failed("min_doc_count", refused(reason)));
        }
        let Some(field) = options.text("field")? else {
            return Err(refused("Required one of fields [field], but none were specified."));
        };
        Ok(Self {
            source: Source { missing: options.get("missing").cloned(), ..Source::of_field(field) },
            network: Network::new(wide, length),
            length,
            least: least as u64,
            appended: options.flag("append_prefix_length")?.unwrap_or(false),
            keyed: options.flag("keyed")?.unwrap_or(false),
        })
    }
}

impl Aggregation for Prefixes {
    fn has_buckets(&self) -> bool {
        true
    }

    fn bind(&self, binding: &Binding<'_>, _: &Agg) -> Result<Box<dyn Bound>> {
        let values = self.source.bind(binding, Accepts::Addresses, "ip_prefix")?;
        Ok(Box::new(BoundPrefixes { values, network: self.network }))
    }

    fn merge(&self, parts: Vec<Partial>, subs: &Level) -> Result<Partial> {
        Ok(Partial::Keyed(Box::new(join_keyed(parts, subs)?)))
    }

    fn finish(&self, part: Partial, agg: &Agg, finishing: &Finishing<'_>) -> Result<Answer> {
        let mut buckets = if let Partial::Keyed(keyed) = part { keyed.buckets } else { Vec::new() };
        buckets.retain(|(_, group)| group.count >= self.least);
        finishing.add_buckets(buckets.len())?;
        let mut list = Vec::with_capacity(buckets.len());
        for (key, group) in buckets {
            let network = if let Key::Address(network) = key { network } else { 0 };
            let mut name = self.network.text(network);
            if self.appended {
                name = format!("{name}/{}", self.length);
            }
            let mut bucket = Bucket::new(key, group.count, agg.subs.finish(group.subs, finishing)?);
            bucket.json =
                object([("is_ipv6", self.network.wide.into()), ("prefix_length", self.length.into())]);
            if !self.network.wide {
                bucket.json.insert("netmask".into(), self.network.text(self.network.mask).into());
            }
            match self.keyed {
                true => bucket.name = Some(name),
                false => {
                    bucket.json.insert("key".into(), name.into());
                }
            }
            list.push(bucket);
        }
        Ok(Answer::buckets("ip_prefix", list, self.keyed))
    }
}

struct BoundPrefixes {
    values: Values,
    network: Network,
}

impl Bound for BoundPrefixes {
    fn shape(&self) -> Shape {
        self.values.shape()
    }

    fn collector(&self, segment: &Segment<'_>, subs: Subs) -> Result<Box<dyn Collector>> {
        let column = self.values.open(segment.reader)?;
        // There are no more networks than addresses.
        let codes = column.codes().unwrap_or(0);
        Ok(Box::new(PrefixCollector {
            tally: Tally::new(codes.max(1), subs, segment.budget),
            networks: Vec::new(),
            numbers: HashMap::new(),
            known: vec![NOWHERE; codes.min(LISTED) as usize],
            network: self.network,
            column,
            fetched: Fetched::default(),
        }))
    }
}

/// Addresses of a segment up to which their networks are listed.
const LISTED: u64 = 1 << 22;

struct PrefixCollector {
    column: Column,
    network: Network,
    /// Counts by the number of the network.
    tally: Tally,
    networks: Vec<u128>,
    numbers: HashMap<u128, u32>,
    /// The number of the network of each address, by its code, once it has
    /// come up.
    known: Vec<u32>,
    fetched: Fetched,
}

impl PrefixCollector {
    fn number(&mut self, raw: u64) -> Result<u32> {
        if let Some(&number) = self.known.get(raw as usize)
            && number != NOWHERE
        {
            return Ok(number);
        }
        let address = match self.column.keys(&[raw])?.pop() {
            Some(Key::Address(address)) => address,
            _ => 0,
        };
        let network = self.network.of(address);
        let networks = &mut self.networks;
        let number = *self.numbers.entry(network).or_insert_with(|| {
            networks.push(network);
            networks.len() as u32 - 1
        });
        if let Some(known) = self.known.get_mut(raw as usize) {
            *known = number;
        }
        Ok(number)
    }
}

impl Collector for PrefixCollector {
    fn collect(&mut self, block: &Block<'_>) -> Result<()> {
        if self.column.is_empty() {
            return Ok(());
        }
        let mut fetched = std::mem::take(&mut self.fetched);
        fetched.only_values = !self.tally.needs_places(block);
        self.column.fetch(block.docs, &mut fetched);
        for raw in &mut fetched.raws {
            *raw = u64::from(self.number(*raw)?);
        }
        if self.column.is_multivalued() {
            fetched.sort_each(true);
        }
        let result = self.tally.collect(block, &fetched, Codes::All, Some);
        self.fetched = fetched;
        result
    }

    fn finish(&mut self, owners: &[u32]) -> Result<Vec<Partial>> {
        let mut wanted = self.tally.counted(owners);
        let network = |code: u64| self.networks[code as usize];
        wanted.iter_mut().for_each(|buckets| buckets.sort_unstable_by_key(|bucket| network(bucket.code)));
        let groups = self.tally.groups(&wanted)?;
        let part = |(buckets, groups): (Vec<super::tally::Counted>, Vec<Group>)| {
            if buckets.is_empty() {
                return Partial::Nothing;
            }
            let keys = buckets.iter().map(|bucket| Key::Address(network(bucket.code)));
            Partial::Keyed(Box::new(Keyed { buckets: keys.zip(groups).collect(), ..Keyed::default() }))
        };
        Ok(wanted.into_iter().zip(groups).map(part).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn networks_are_what_is_left_of_addresses() {
        let of = |wide, length, address: &str| {
            let address: Ipv6Addr = address.parse().unwrap();
            let network = Network::new(wide, length);
            network.text(network.of(address.into()))
        };
        for (wide, length, address, text) in [
            (false, 24, "::ffff:192.168.7.9", "192.168.7.0"),
            (false, 32, "::ffff:192.168.7.9", "192.168.7.9"),
            (false, 0, "::ffff:192.168.7.9", "0.0.0.0"),
            (false, 16, "2001:db8::12:7f10", "0.18.0.0"),
            (true, 64, "2001:db8:a:b:c:d:e:f", "2001:db8:a:b::"),
            (true, 0, "2001:db8::1", "::"),
            (true, 128, "2001:db8::1", "2001:db8::1"),
            (true, 24, "::ffff:192.168.7.9", "::"),
        ] {
            assert_eq!(of(wide, length, address), text, "{address}/{length}");
        }
    }
}
