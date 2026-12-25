//! Classes of values that only Elasticsearch has: points, addresses, bytes
//! and vectors.

use std::net::IpAddr;
use std::rc::Rc;

use crate::distance::{EARTH_RADIUS, haversine};
use crate::error::{Result, illegal_argument};
use crate::text::{Out, java_double};
use crate::types::{self, ClassId};
use crate::value::{Object, Value};

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct GeoPoint {
    pub lat: f64,
    pub lon: f64,
}

impl Object for GeoPoint {
    fn class(&self) -> ClassId {
        types::GEO_POINT
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        out.push(&format!("{}, {}", java_double(self.lat), java_double(self.lon)))
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<GeoPoint>().is_some_and(|other| self == other)
    }

    fn hash_code(&self) -> i32 {
        let half = |v: f64| if v == 0.0 { 0 } else { Value::Double(v).hash_code() };
        half(self.lat).wrapping_mul(31).wrapping_add(half(self.lon))
    }
}

impl GeoPoint {
    /// Distance along the surface.
    pub fn arc_distance(self, to: GeoPoint) -> f64 {
        haversine(self.lat, self.lon, to.lat, to.lon)
    }

    /// Distance as if the surface between the points was flat.
    pub fn plane_distance(self, to: GeoPoint) -> f64 {
        let x = (to.lon - self.lon).to_radians() * ((to.lat + self.lat) / 2.0).to_radians().cos();
        let y = (to.lat - self.lat).to_radians();
        (x * x + y * y).sqrt() * EARTH_RADIUS
    }

    /// The corner of the cell a geohash names, as distances use it.
    pub fn from_geohash(hash: &str) -> Result<GeoPoint> {
        const DIGITS: &str = "0123456789bcdefghjkmnpqrstuvwxyz";
        let (mut lat, mut lon) = ((-90.0, 90.0), (-180.0, 180.0));
        let mut even = true;
        for c in hash.chars().take(12) {
            let Some(digit) = DIGITS.find(c.to_ascii_lowercase()) else {
                return Err(illegal_argument(format!("unsupported symbol [{c}] in geohash [{hash}]")));
            };
            for bit in (0..5).rev() {
                let range: &mut (f64, f64) = if even { &mut lon } else { &mut lat };
                let middle = (range.0 + range.1) / 2.0;
                if digit >> bit & 1 == 1 {
                    range.0 = middle
                } else {
                    range.1 = middle
                }
                even = !even;
            }
        }
        Ok(GeoPoint { lat: lat.0, lon: lon.0 })
    }

    /// `'41.1,-71.2'`, or a geohash.
    pub fn read(text: &str) -> Result<GeoPoint> {
        let Some((lat, lon)) = text.split_once(',') else { return Self::from_geohash(text) };
        let number = |part: &str, name: &str| {
            part.trim().parse::<f64>().map_err(|_| illegal_argument(format!("[{name}] must be a number")))
        };
        Ok(GeoPoint { lat: number(lat, "lat")?, lon: number(lon, "lon")? })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct IpAddress(pub IpAddr);

impl Object for IpAddress {
    fn class(&self) -> ClassId {
        types::IP_ADDRESS
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        out.push(&show_ip(self.0))
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<IpAddress>().is_some_and(|other| self == other)
    }
}

/// An address the way Elasticsearch writes it.
pub(crate) fn show_ip(ip: IpAddr) -> String {
    ip.to_canonical().to_string()
}

/// `BytesRef` and what `ByteBuffer` wraps.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Bytes(pub Rc<[u8]>);

impl Object for Bytes {
    fn class(&self) -> ClassId {
        types::BYTES_REF
    }

    fn show(&self, out: &mut Out) -> Result<()> {
        let hex: Vec<String> = self.0.iter().map(|b| format!("{b:x}")).collect();
        out.push(&format!("[{}]", hex.join(" ")))
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<Bytes>().is_some_and(|other| self == other)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Vector {
    pub numbers: Box<[f32]>,
    /// Vectors of bytes are compared by other rules.
    pub bytes: bool,
}

impl Object for Vector {
    fn class(&self) -> ClassId {
        types::DENSE_VECTOR
    }

    fn equals(&self, other: &Value) -> bool {
        other.as_obj::<Vector>().is_some_and(|other| self == other)
    }
}
