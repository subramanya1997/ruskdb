//! What is indexed of shapes.
//!
//! All shapes that a document has in a field make one figure. Two columns of
//! numbers have the corners of what it lies in, and a third one, of bytes,
//! the figure itself, unless it is no more than a place. Of large ones there
//! is a coarse map as well, so that they are read less often. The cells that
//! it is listed under are for looking it up.

use ruskdb_common::Kind;
use ruskdb_geo::{Budget, Geometry, ShapeKind};
use tantivy::TantivyDocument;

use crate::mapper::MappedField;
use crate::values::Reading;

/// Steps that cutting the shapes of one document and looking for edges that
/// cross each other may take.
pub(crate) const MOST_CHECKS: u64 = 100_000_000;

/// The same for looking through a value that is to be shown.
const FEW_CHECKS: u64 = 100_000;

/// Bytes of a figure that are one value of the column. A longer value would
/// be cut off there.
const PIECE: usize = 65_000;

/// So many pieces can be numbered with a byte.
const MOST_PIECES: usize = 1 << 8;

/// A shape as the index has it of what a document was given, or why it cannot
/// have it.
pub(crate) fn settled(reading: &Reading, given: Geometry, budget: &mut Budget) -> Result<Geometry, String> {
    let shape = given.settled(reading.plane(), reading.turns_left, budget)?;
    check(reading, &shape, budget)?;
    Ok(shape)
}

/// The same for a value that is to be shown, which is an error if it was left
/// out. Looking for that does not take long. A shape that would need more is
/// taken for one that the index has.
pub(crate) fn shown(reading: &Reading, given: Geometry) -> Result<Geometry, String> {
    let shape = given.settled(reading.plane(), reading.turns_left, &mut Budget(MOST_CHECKS))?;
    let mut budget = Budget(FEW_CHECKS);
    let checked = check(reading, &shape, &mut budget);
    // On a flat map it is shown whatever it is.
    if reading.kind == Kind::GeoShape && budget.0 > 0 {
        checked?;
    }
    Ok(shape)
}

fn check(reading: &Reading, shape: &Geometry, budget: &mut Budget) -> Result<(), String> {
    if shape.any(&|one| one.kind() == ShapeKind::Circle) {
        return Err(match reading.kind {
            Kind::GeoShape => "CIRCLE geometry is not supported".into(),
            _ => "invalid shape type found [Circle] while indexing shape".into(),
        });
    }
    if reading.kind == Kind::Shape && shape.any(&|one| matches!(one, Geometry::Nothing(ShapeKind::Box))) {
        return Err("at least three non-collinear points required".into());
    }
    shape.check(reading.plane(), budget)
}

/// Adds all shapes that a document has in a field. Tells whether there is a
/// place in any of them, or why they cannot be held.
pub(crate) fn add(
    field: &MappedField,
    shapes: Vec<Geometry>,
    doc: &mut TantivyDocument,
) -> Result<bool, String> {
    let plane = field.reading.plane();
    let figure = Geometry::Collection(shapes).grounded().figure(plane);
    if figure.is_nothing() {
        return Ok(false);
    }
    let [low, high] = [figure.frame().low, figure.frame().high].map(|corner| plane.hold(corner));
    doc.add_i64(field.field, low);
    if let Some(upper) = field.upper {
        doc.add_i64(upper, high);
    }
    if let Some(column) = field.shapes
        && (low != high || figure.places().is_none())
    {
        let bytes = figure.to_bytes(plane);
        if bytes.len() > PIECE * MOST_PIECES {
            let most = (PIECE * MOST_PIECES) >> 20;
            return Err(format!("the shapes of a document must not take more than {most} MiB"));
        }
        for (number, piece) in bytes.chunks(PIECE).enumerate() {
            doc.add_bytes(column, &[&[number as u8], piece].concat());
        }
        if let Some(column) = field.maps {
            figure.sketch(plane, bytes.len()).into_iter().for_each(|word| doc.add_u64(column, word));
        }
    }
    if let Some(field) = field.cells {
        figure.cells(plane).into_iter().for_each(|cell| doc.add_u64(field, cell));
    }
    Ok(true)
}
