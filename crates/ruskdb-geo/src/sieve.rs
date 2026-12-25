//! A coarse map of an area, for looking at very many points.

use std::sync::Arc;

use crate::Area;
use crate::area::{Block, Lies, steps};
use crate::shape::{Stopped, Toll};

/// Fields of a map from south to north, and from west to east. With more of
/// them fewer points are close to the edge, but each takes time to draw.
const FIELDS: u32 = 64;

/// Knows of most points at a glance whether they are in an area.
#[derive(Debug, Clone)]
pub struct Sieve {
    area: Arc<Area>,
    /// One for each block of the area.
    maps: Vec<Map>,
}

/// Fields of 2^`high` times 2^`wide` steps, and one more row and column for
/// all that is beyond them.
#[derive(Debug, Clone)]
struct Map {
    high: u32,
    wide: u32,
    south: u32,
    west: u32,
    rows: u32,
    columns: u32,
    fields: Vec<Lies>,
}

impl Sieve {
    /// Takes as long as looking at some thousand points one by one.
    pub fn new<T: Toll>(area: Arc<Area>, toll: &mut T) -> Result<Self, Stopped> {
        // For blocks a look at the point itself is as fast.
        let blocks = if area.is_blocks() { &[] } else { area.blocks() };
        let maps = blocks.iter().map(|block| Map::new(block, &area, toll)).collect::<Result<_, _>>()?;
        Ok(Self { area, maps })
    }

    /// How all places between two corners lie to the area, each of them given
    /// as an index holds it.
    pub fn lies<T: Toll>(&self, low: i64, high: i64, toll: &mut T) -> Result<Lies, Stopped> {
        let block = Block::between(low, high);
        match self.maps.iter().find_map(|map| map.lies(&block)) {
            None | Some(Lies::Across) => self.area.lies_to(&block, toll),
            Some(lies) => Ok(lies),
        }
    }

    /// Adds those of the `rows` whose points, which are `held`, are in the
    /// area.
    pub fn sift<T: Toll>(
        &self,
        rows: impl Iterator<Item = u32>,
        held: &[i64],
        out: &mut Vec<u32>,
        toll: &mut T,
    ) -> Result<(), Stopped> {
        let mut end = Ok(());
        match &self.maps[..] {
            [] => {
                let blocks = self.area.blocks();
                keep(rows, held, out, |lat, lon, _| blocks.iter().fold(false, |is, b| is | b.has(lat, lon)));
            }
            maps => keep(rows, held, out, |lat, lon, held| {
                let lies = maps.iter().fold(Lies::Outside, |lies, map| lies.max(map.at(lat, lon)));
                match lies {
                    Lies::Across if end.is_ok() => self.area.look(held, toll).unwrap_or_else(|stopped| {
                        end = Err(stopped);
                        false
                    }),
                    lies => lies == Lies::Inside,
                }
            }),
        }
        end
    }
}

/// Every row is written, and stays by being counted. Points are in no order,
/// and to guess at each of them would take longer.
#[inline]
fn keep(
    rows: impl Iterator<Item = u32>,
    held: &[i64],
    out: &mut Vec<u32>,
    mut has: impl FnMut(u32, u32, i64) -> bool,
) {
    let mut count = out.len();
    out.resize(count + held.len(), 0);
    for (row, held) in rows.zip(held) {
        let (lat, lon) = steps(*held);
        out[count] = row;
        count += usize::from(has(lat, lon, *held));
    }
    out.truncate(count);
}

impl Map {
    fn new<T: Toll>(block: &Block, area: &Area, toll: &mut T) -> Result<Self, Stopped> {
        // The smallest fields of which there are not too many.
        let shift = |from: u32, to: u32| (0..32).find(|shift| (to >> shift) - (from >> shift) < FIELDS);
        let high = shift(block.south, block.north).unwrap_or(31);
        let wide = shift(block.west, block.east).unwrap_or(31);
        let (south, west) = (block.south >> high, block.west >> wide);
        let (rows, columns) = ((block.north >> high) - south + 1, (block.east >> wide) - west + 1);
        let ends = |field: u32, shift: u32| (field << shift, field << shift | ((1 << shift) - 1));
        let mut field = |row: u32, column: u32| {
            if row == rows || column == columns {
                return Ok(Lies::Outside);
            }
            let ((south, north), (west, east)) = (ends(south + row, high), ends(west + column, wide));
            area.lies_to(&Block { south, north, west, east }, toll)
        };
        let fields = (0..=rows).flat_map(|row| (0..=columns).map(move |column| (row, column)));
        let fields = fields.map(|(row, column)| field(row, column)).collect::<Result<_, _>>()?;
        Ok(Self { high, wide, south, west, rows, columns, fields })
    }

    /// `None` for what is not in a single field: that two of them are inside
    /// does not mean that both together are.
    fn lies(&self, block: &Block) -> Option<Lies> {
        let field = |lat: u32, lon: u32| {
            let row = (lat >> self.high).wrapping_sub(self.south);
            let column = (lon >> self.wide).wrapping_sub(self.west);
            (row < self.rows && column < self.columns).then_some((row, column))
        };
        let (row, column) = field(block.south, block.west)?;
        (field(block.north, block.east)? == (row, column))
            .then(|| self.fields[(row * (self.columns + 1) + column) as usize])
    }

    #[inline]
    fn at(&self, lat: u32, lon: u32) -> Lies {
        let row = (lat >> self.high).wrapping_sub(self.south).min(self.rows);
        let column = (lon >> self.wide).wrapping_sub(self.west).min(self.columns);
        self.fields[(row * (self.columns + 1) + column) as usize]
    }
}
