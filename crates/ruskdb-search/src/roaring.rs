//! Sets of whole numbers as Roaring bitmaps, in the portable format that
//! <https://github.com/RoaringBitmap/RoaringFormatSpec> describes.

/// Of how many bits the numbers of a set are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Width {
    Half,
    Full,
}

const PLAIN: u32 = 12346;
const WITH_RUNS: u16 = 12347;
/// With runs, fewer blocks than this come without their places.
const LEAST_PLACED: usize = 4;
/// Where a bitmap of 8 KB takes less space than a list.
const MOST_LISTED: usize = 4096;
/// Pieces of 16 bits in such a bitmap.
const PIECES: usize = 4096;

/// A set that was read. Nothing is allocated for what a head only says: the
/// bytes have to be there first. So it takes at most about twice the memory
/// they did, also if it has long runs of numbers.
#[derive(PartialEq, Eq)]
pub(crate) struct Roaring {
    /// In ascending order.
    blocks: Vec<Members>,
    /// What the blocks are made of, one after the other.
    pieces: Vec<u16>,
    count: u64,
}

/// Numbers whose bits above the lowest 16 are the same.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Members {
    upper: u64,
    kind: Kind,
    /// Where they begin among the pieces. They end where the next ones begin.
    from: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// The lower bits of each, in ascending order.
    List,
    Bits,
    /// Where each run begins, followed by how many more there are in it.
    Runs,
}

/// Takes numbers off the front of bytes, if there are enough.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (first, rest) = self.0.split_first_chunk::<N>()?;
        self.0 = rest;
        Some(*first)
    }

    fn u16(&mut self) -> Option<u16> {
        self.take().map(u16::from_le_bytes)
    }

    fn u32(&mut self) -> Option<u32> {
        self.take().map(u32::from_le_bytes)
    }

    fn skip(&mut self, bytes: usize) -> Option<&'a [u8]> {
        let (first, rest) = self.0.split_at_checked(bytes)?;
        self.0 = rest;
        Some(first)
    }
}

impl Roaring {
    /// `None` if this is no such set. Bytes after a set of half the width are
    /// passed over.
    pub fn read(bytes: &[u8], width: Width) -> Option<Self> {
        let mut set = Self { blocks: Vec::new(), pieces: Vec::new(), count: 0 };
        let mut from = Reader(bytes);
        if width == Width::Half {
            set.read_half(&mut from, 0)?;
            return Some(set);
        }
        let halves = from.take().map(u64::from_le_bytes)?;
        let mut last = None;
        for _ in 0..halves {
            let upper = from.u32()?;
            if last.replace(upper).is_some_and(|last| last >= upper) {
                return None;
            }
            set.read_half(&mut from, u64::from(upper) << 16)?;
        }
        from.0.is_empty().then_some(set)
    }

    /// Adds the numbers of a set of half the width, with `upper` above them.
    fn read_half(&mut self, from: &mut Reader<'_>, upper: u64) -> Option<()> {
        let cookie = from.u32()?;
        let has_runs = cookie as u16 == WITH_RUNS;
        let count = match has_runs {
            true => (cookie >> 16) as usize + 1,
            false if cookie == PLAIN => from.u32()? as usize,
            false => return None,
        };
        if count > 1 << 16 {
            return None;
        }
        let runs = if has_runs { from.skip(count.div_ceil(8))? } else { &[] };
        let mut heads = Reader(from.skip(4 * count)?);
        if !has_runs || count >= LEAST_PLACED {
            // They follow each other in any case.
            from.skip(4 * count)?;
        }
        let mut last = None;
        for i in 0..count {
            let (key, size) = (heads.u16()?, usize::from(heads.u16()?) + 1);
            if last.replace(key).is_some_and(|last| last >= key) {
                return None;
            }
            let is_run = runs.get(i / 8).is_some_and(|flags| flags >> (i % 8) & 1 == 1);
            let (kind, length) = match is_run {
                true => (Kind::Runs, 2 * usize::from(from.u16()?)),
                false if size <= MOST_LISTED => (Kind::List, size),
                false => (Kind::Bits, PIECES),
            };
            let start = self.pieces.len();
            let bytes = from.skip(2 * length)?;
            self.pieces.extend(bytes.as_chunks().0.iter().map(|two| u16::from_le_bytes(*two)));
            let own = &self.pieces[start..];
            let there = match kind {
                Kind::List => own.is_sorted_by(|a, b| a < b).then_some(own.len() as u64)?,
                Kind::Bits => own.iter().map(|piece| u64::from(piece.count_ones())).sum(),
                Kind::Runs => {
                    let ends = |[first, more]: &[u16; 2]| Some((*first, first.checked_add(*more)?));
                    let ends: Vec<(u16, u16)> = own.as_chunks().0.iter().map(ends).collect::<Option<_>>()?;
                    let in_order = ends.is_sorted_by(|a, b| a.1 < b.0);
                    in_order.then(|| ends.iter().map(|(first, last)| u64::from(last - first) + 1).sum())?
                }
            };
            if there == 0 {
                self.pieces.truncate(start);
                continue;
            }
            let from = u32::try_from(start).ok()?;
            self.blocks.push(Members { upper: upper | u64::from(key), kind, from });
            self.count += there;
        }
        Some(())
    }

    fn pieces_of(&self, at: usize) -> &[u16] {
        let end = self.blocks.get(at + 1).map_or(self.pieces.len(), |next| next.from as usize);
        &self.pieces[self.blocks[at].from as usize..end]
    }

    pub fn len(&self) -> u64 {
        self.count
    }

    pub fn first(&self) -> Option<u64> {
        self.next_from(0)
    }

    pub fn last(&self) -> Option<u64> {
        let block = self.blocks.last()?;
        let own = self.pieces_of(self.blocks.len() - 1);
        let lower = match block.kind {
            Kind::List => *own.last()?,
            Kind::Bits => {
                let (at, piece) = own.iter().enumerate().rfind(|(_, piece)| **piece != 0)?;
                (at * 16) as u16 + (15 - piece.leading_zeros() as u16)
            }
            Kind::Runs => own[own.len() - 2] + own[own.len() - 1],
        };
        Some(block.upper << 16 | u64::from(lower))
    }

    #[inline]
    pub fn contains(&self, number: u64) -> bool {
        let Ok(at) = self.blocks.binary_search_by_key(&(number >> 16), |block| block.upper) else {
            return false;
        };
        let (own, lower) = (self.pieces_of(at), number as u16);
        match self.blocks[at].kind {
            Kind::List => own.binary_search(&lower).is_ok(),
            Kind::Bits => own[usize::from(lower / 16)] >> (lower % 16) & 1 == 1,
            Kind::Runs => {
                let runs = own.as_chunks::<2>().0;
                let after = runs.partition_point(|run| run[0] <= lower);
                after > 0 && lower - runs[after - 1][0] <= runs[after - 1][1]
            }
        }
    }

    /// The least of the numbers that are not less than `number`.
    pub fn next_from(&self, number: u64) -> Option<u64> {
        let first = self.blocks.partition_point(|block| block.upper < number >> 16);
        for (at, block) in self.blocks.iter().enumerate().skip(first) {
            let least = if block.upper == number >> 16 { number as u16 } else { 0 };
            let own = self.pieces_of(at);
            let lower = match block.kind {
                Kind::List => own.get(own.partition_point(|lower| *lower < least)).copied(),
                Kind::Bits => {
                    let at = usize::from(least / 16);
                    let here = own[at] & u16::MAX << (least % 16);
                    let pieces = std::iter::once(here).chain(own[at + 1..].iter().copied());
                    let mut pieces = (at..).zip(pieces);
                    let bit = |(at, piece): (usize, u16)| (at * 16) as u16 + piece.trailing_zeros() as u16;
                    pieces.find(|(_, piece)| *piece != 0).map(bit)
                }
                Kind::Runs => {
                    let runs = own.as_chunks::<2>().0;
                    let at = runs.partition_point(|[first, more]| first + more < least);
                    runs.get(at).map(|run| run[0].max(least))
                }
            };
            if let Some(lower) = lower {
                return Some(block.upper << 16 | u64::from(lower));
            }
        }
        None
    }
}

/// Not all of them, which can be many.
impl std::fmt::Debug for Roaring {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} numbers", self.count)?;
        match (self.first(), self.last()) {
            (Some(first), Some(last)) => write!(f, " from {first} to {last}"),
            _ => Ok(()),
        }
    }
}

/// Writes numbers, which are in ascending order.
pub(crate) fn write(numbers: &[u64], width: Width) -> Vec<u8> {
    let mut out = Vec::new();
    if width == Width::Half {
        write_half(numbers, &mut out);
        return out;
    }
    let halves = || numbers.chunk_by(|a, b| a >> 32 == b >> 32);
    out.extend((halves().count() as u64).to_le_bytes());
    for half in halves() {
        out.extend(((half[0] >> 32) as u32).to_le_bytes());
        write_half(half, &mut out);
    }
    out
}

/// How the numbers with the same upper bits are written.
enum Container<'a> {
    List(&'a [u64]),
    Bits(&'a [u64]),
    /// Where each run begins, and how many more there are in it.
    Runs(Vec<(u16, u16)>),
}

impl<'a> Container<'a> {
    fn of(numbers: &'a [u64]) -> Self {
        let runs = numbers.chunk_by(|a, b| a + 1 == *b);
        let plain = if numbers.len() <= MOST_LISTED { 2 * numbers.len() } else { 8192 };
        if 2 + 4 * runs.clone().count() < plain {
            return Container::Runs(runs.map(|run| (run[0] as u16, (run.len() - 1) as u16)).collect());
        }
        if numbers.len() <= MOST_LISTED { Container::List(numbers) } else { Container::Bits(numbers) }
    }

    fn size(&self) -> usize {
        match self {
            Container::List(numbers) => 2 * numbers.len(),
            Container::Bits(_) => 8192,
            Container::Runs(runs) => 2 + 4 * runs.len(),
        }
    }

    fn write(&self, out: &mut Vec<u8>) {
        match self {
            Container::List(numbers) => out.extend(numbers.iter().flat_map(|n| (*n as u16).to_le_bytes())),
            Container::Bits(numbers) => {
                let start = out.len();
                out.resize(start + 8192, 0);
                for number in *numbers {
                    let bit = *number as u16;
                    out[start + usize::from(bit / 8)] |= 1 << (bit % 8);
                }
            }
            Container::Runs(runs) => {
                out.extend((runs.len() as u16).to_le_bytes());
                out.extend(
                    runs.iter().flat_map(|(first, more)| [first.to_le_bytes(), more.to_le_bytes()]).flatten(),
                );
            }
        }
    }
}

fn write_half(numbers: &[u64], out: &mut Vec<u8>) {
    let begin = out.len();
    let blocks: Vec<(&[u64], Container<'_>)> =
        numbers.chunk_by(|a, b| a >> 16 == b >> 16).map(|block| (block, Container::of(block))).collect();
    let is_run = |(_, container): &(&[u64], Container<'_>)| matches!(container, Container::Runs(_));
    let has_runs = blocks.iter().any(is_run);
    if has_runs {
        out.extend((u32::from(WITH_RUNS) | (blocks.len() as u32 - 1) << 16).to_le_bytes());
        for eight in blocks.chunks(8) {
            out.push(eight.iter().enumerate().map(|(i, block)| u8::from(is_run(block)) << i).sum());
        }
    } else {
        out.extend(PLAIN.to_le_bytes());
        out.extend((blocks.len() as u32).to_le_bytes());
    }
    for (block, _) in &blocks {
        out.extend(((block[0] >> 16) as u16).to_le_bytes());
        out.extend(((block.len() - 1) as u16).to_le_bytes());
    }
    if !has_runs || blocks.len() >= LEAST_PLACED {
        let mut place = out.len() - begin + 4 * blocks.len();
        for (_, container) in &blocks {
            out.extend((place as u32).to_le_bytes());
            place += container.size();
        }
    }
    blocks.iter().for_each(|(_, container)| container.write(out));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sets with blocks of every kind, more than the few without places.
    fn sets() -> Vec<Vec<u64>> {
        let mixed = (0..9u64).flat_map(|block| {
            let step = [1, 3, 100][block as usize % 3];
            (0..30_000).step_by(step).map(move |lower| (block * 3) << 16 | lower)
        });
        vec![
            vec![],
            vec![0],
            vec![65_535, 65_536, i32::MAX as u64],
            (0..70_000).collect(),
            (0..200_000).step_by(2).collect(),
            (7..200_000).step_by(40).collect(),
            mixed.collect(),
        ]
    }

    fn all_of(set: &Roaring) -> Vec<u64> {
        std::iter::successors(set.first(), |number| set.next_from(number + 1)).collect()
    }

    #[test]
    fn what_is_written_can_be_read() {
        let halves = sets();
        let far = halves.iter().zip([0u64, 1, 7, 1 << 20, 5 << 20, (1 << 31) - 2, (1 << 31) - 1]);
        let far = far.flat_map(|(list, upper)| list.iter().map(move |lower| upper << 32 | lower)).collect();
        let sets = halves.into_iter().map(|list| (list, Width::Half)).chain([(far, Width::Full)]);
        for (list, width) in sets {
            let bytes = write(&list, width);
            let set = Roaring::read(&bytes, width).unwrap();
            assert!(all_of(&set) == list);
            assert_eq!((set.len(), set.last()), (list.len() as u64, list.last().copied()));
            for around in list.iter().step_by(97).chain(&[5, 65_535, 1 << 40]) {
                for number in [around.saturating_sub(1), *around, around + 1] {
                    let place = list.partition_point(|known| *known < number);
                    assert_eq!(set.next_from(number), list.get(place).copied());
                    assert_eq!(set.contains(number), list.get(place) == Some(&number), "{number}");
                }
            }
            // Cut off anywhere it is none.
            for end in (0..bytes.len()).step_by(bytes.len() / 50 + 1) {
                assert!(Roaring::read(&bytes[..end], width).is_none(), "{end} of {}", bytes.len());
            }
            let more = [&bytes[..], &[0]].concat();
            assert_eq!(Roaring::read(&more, width).is_some(), width == Width::Half);
        }
    }

    /// Whatever the bytes are, reading them ends, and takes no more room than
    /// they do.
    #[test]
    fn broken_sets_do_no_harm() {
        let mut random = 7u64;
        let mut next = || {
            random = random.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (random >> 33) as usize
        };
        for list in sets().iter().skip(1) {
            for width in [Width::Half, Width::Full] {
                let whole = write(list, width);
                for _ in 0..300 {
                    let mut bytes = whole.clone();
                    for _ in 0..1 + next() % 3 {
                        // Most often in the head.
                        let within = if next() % 4 == 0 { bytes.len() } else { bytes.len().min(80) };
                        bytes[next() % within] = next() as u8;
                    }
                    if let Some(set) = Roaring::read(&bytes, width) {
                        assert!(set.pieces.len() * 2 <= bytes.len());
                        assert!(set.blocks.len() * 10 <= bytes.len());
                        let some: Vec<u64> = all_of_first(&set, 5000);
                        assert!(some.is_sorted_by(|a, b| a < b) && some.iter().all(|n| set.contains(*n)));
                        assert_eq!(set.first(), some.first().copied());
                        assert!(set.last().is_none_or(|last| set.contains(last)));
                    }
                }
            }
        }
        // As many halves or blocks as can be said, and none there.
        assert!(Roaring::read(&u64::MAX.to_le_bytes(), Width::Full).is_none());
        assert!(Roaring::read(&[0x3a, 0x30, 0, 0, 255, 255, 255, 255], Width::Half).is_none());
    }

    fn all_of_first(set: &Roaring, count: usize) -> Vec<u64> {
        let next = |number: &u64| set.next_from(number.checked_add(1)?);
        std::iter::successors(set.first(), next).take(count).collect()
    }

    /// Byte for byte what Elasticsearch 9.6 returns.
    #[test]
    fn as_elasticsearch_writes_it() {
        let hex = |numbers: &[u64], width| -> String {
            write(numbers, width).iter().map(|byte| format!("{byte:02x}")).collect()
        };
        assert_eq!(hex(&[1, 2, 3], Width::Half), "3a300000010000000000020010000000010002000300");
        assert_eq!(hex(&[1, 2, 3, 4], Width::Half), "3b3000000100000300010001000300");
        let run: Vec<u64> = (1000..2000).collect();
        assert_eq!(hex(&run, Width::Full), "0100000000000000000000003b300000010000e7030100e803e703");
        let mixed = [1, 2, 3, 4, 5, 70_000, 70_001, 200_000];
        let wanted = "3b3002000100000400010001000300000001000100040070117111400d";
        assert_eq!(hex(&mixed, Width::Half), wanted);
        assert_eq!(
            (hex(&[], Width::Half), hex(&[], Width::Full)),
            ("3a30000000000000".into(), "0".repeat(16))
        );
    }
}
