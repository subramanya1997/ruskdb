//! A coarse map of an area, for looking at very many points.

use std::sync::Arc;

use crate::Area;
use crate::area::{Block, Lies, steps};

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

/// Fields of 2^`high` times 2^`wide` steps.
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
    pub fn new(area: Arc<Area>) -> Self {
        // For blocks a look at the point itself is as fast.
        let blocks = if area.is_blocks() { &[] } else { area.blocks() };
        let maps = blocks.iter().map(|block| Map::new(block, &area)).collect();
        Self { area, maps }
    }

    /// The same as [`Area::has`].
    #[inline]
    pub fn has(&self, held: i64) -> bool {
        if self.maps.is_empty() {
            return self.area.has(held);
        }
        let (lat, lon) = steps(held);
        match self.maps.iter().find_map(|map| map.at(lat, lon)) {
            None | Some(Lies::Outside) => false,
            Some(Lies::Inside) => true,
            Some(Lies::Across) => self.area.has(held),
        }
    }
}

impl Map {
    fn new(block: &Block, area: &Area) -> Self {
        // The smallest fields of which there are not too many.
        let shift = |from: u32, to: u32| (0..32).find(|shift| (to >> shift) - (from >> shift) < FIELDS);
        let high = shift(block.south, block.north).unwrap_or(31);
        let wide = shift(block.west, block.east).unwrap_or(31);
        let (south, west) = (block.south >> high, block.west >> wide);
        let (rows, columns) = ((block.north >> high) - south + 1, (block.east >> wide) - west + 1);
        let ends = |field: u32, shift: u32| (field << shift, field << shift | ((1 << shift) - 1));
        let field = |row: u32, column: u32| {
            let ((south, north), (west, east)) = (ends(south + row, high), ends(west + column, wide));
            area.lies_to(&Block { south, north, west, east })
        };
        let fields = (0..rows).flat_map(|row| (0..columns).map(move |column| (row, column)));
        let fields = fields.map(|(row, column)| field(row, column)).collect();
        Self { high, wide, south, west, rows, columns, fields }
    }

    #[inline]
    fn at(&self, lat: u32, lon: u32) -> Option<Lies> {
        let row = (lat >> self.high).wrapping_sub(self.south);
        let column = (lon >> self.wide).wrapping_sub(self.west);
        (row < self.rows && column < self.columns)
            .then(|| self.fields[(row * self.columns + column) as usize])
    }
}
