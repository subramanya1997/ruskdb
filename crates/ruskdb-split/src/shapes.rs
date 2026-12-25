//! What is indexed of shapes.
//!
//! All shapes that a document has in a field make one figure. Two columns of
//! numbers have the corners of what it lies in, and a third one, of bytes,
//! the figure itself, unless it is no more than a place. The cells that it is
//! listed under are for looking it up.

use ruskdb_common::Kind;
use ruskdb_geo::{Budget, Geometry, ShapeKind};
use tantivy::TantivyDocument;

use crate::mapper::MappedField;

/// Steps that looking for edges that cross each other may take for one
/// document.
pub(crate) const MOST_CHECKS: u64 = 100_000_000;

/// The same for a value that is to be shown.
const FEW_CHECKS: u64 = 100_000;

/// Bytes of a figure that are one value of the column. A longer value would
/// be cut off there.
const PIECE: usize = 65_000;

/// So many pieces can be numbered with a byte.
const MOST_PIECES: usize = 1 << 8;

/// Why a document cannot have a shape in a field of this kind.
pub(crate) fn check(kind: Kind, shape: &Geometry, budget: &mut Budget) -> Result<(), String> {
    if shape.any(&|one| one.kind() == ShapeKind::Circle) {
        return Err(match kind {
            Kind::GeoShape => "CIRCLE geometry is not supported".into(),
            _ => "invalid shape type found [Circle] while indexing shape".into(),
        });
    }
    if kind == Kind::Shape && shape.any(&|one| matches!(one, Geometry::Nothing(ShapeKind::Box))) {
        return Err("at least three non-collinear points required".into());
    }
    shape.check(budget)
}

/// Whether a value that a document has been given is left out of its field.
/// Looking for that does not take long. A shape that would need more is
/// taken for one that the index has.
pub(crate) fn is_left_out(kind: Kind, shape: &Geometry) -> Result<(), String> {
    let mut budget = Budget(FEW_CHECKS);
    let checked = check(kind, shape, &mut budget);
    // On a flat map it is shown whatever it is.
    if kind == Kind::GeoShape && budget.0 > 0 { checked } else { Ok(()) }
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
    }
    if let Some(field) = field.cells {
        figure.cells(plane).into_iter().for_each(|cell| doc.add_u64(field, cell));
    }
    Ok(true)
}
