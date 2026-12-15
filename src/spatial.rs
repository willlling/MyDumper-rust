//! MySQL internal geometry: little-endian SRID followed by 2D little-endian WKB.
//! Keep the original bytes, including longitude first in EPSG:4326 storage.
const TYPES: [&str; 8] = [
    "geometry",
    "point",
    "linestring",
    "polygon",
    "multipoint",
    "multilinestring",
    "multipolygon",
    "geomcollection",
];

#[derive(Clone, Copy, Debug)]
pub struct Spatial {
    kind: u32,
    srid: Option<u32>,
    nullable: bool,
}

impl Spatial {
    pub fn recognized(ty: &str) -> bool {
        TYPES.contains(&ty)
    }

    // Only canonical SHOW CREATE declarations. DDL remains trusted.
    pub fn parse(spec: &str) -> Option<Self> {
        let spec = spec.trim_end_matches(',').split(" COMMENT ").next()?;
        let (ty, options) = spec.split_once(' ').unwrap_or((spec, ""));
        let kind = TYPES.iter().position(|&v| v == ty)? as u32;
        let nullable = !options.starts_with("NOT NULL");
        let options = options
            .strip_prefix("NOT NULL")
            .unwrap_or(options)
            .trim_start();
        let options = if nullable {
            options
                .strip_suffix("DEFAULT NULL")
                .unwrap_or(options)
                .trim_end()
        } else {
            options
        };
        let srid = match options {
            "" => None,
            "/*!80003 SRID 0 */" => Some(0),
            "/*!80003 SRID 4326 */" => Some(4326),
            _ => return None,
        };
        Some(Self {
            kind,
            srid,
            nullable,
        })
    }

    pub fn accepts(self, token: &str) -> bool {
        if token == "NULL" {
            return self.nullable;
        }
        token
            .strip_prefix("X'")
            .and_then(|v| v.strip_suffix('\''))
            .and_then(|h| hex::decode(h).ok())
            .is_some_and(|v| self.valid(&v))
    }

    pub fn valid(self, bytes: &[u8]) -> bool {
        let mut reader = Reader {
            bytes,
            geographic: false,
        };
        let Some(srid @ (0 | 4326)) = reader.word() else {
            return false;
        };
        reader.geographic = srid == 4326;
        self.srid.is_none_or(|s| s == srid)
            && reader.geometry(self.kind, 0).is_some()
            && reader.bytes.is_empty()
    }
}

// All loops consume input or fail immediately. Never allocate from a WKB count.
struct Reader<'a> {
    bytes: &'a [u8],
    geographic: bool,
}

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (value, tail) = self.bytes.split_first_chunk::<N>()?;
        self.bytes = tail;
        Some(*value)
    }

    fn word(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take()?))
    }

    fn point(&mut self) -> Option<(f64, f64)> {
        let x = f64::from_le_bytes(self.take()?);
        let y = f64::from_le_bytes(self.take()?);
        (x.is_finite()
            && y.is_finite()
            && (!self.geographic || (x > -180. && x <= 180. && y.abs() <= 90.)))
            .then_some((x, y))
    }

    fn path(&mut self, ring: bool) -> Option<()> {
        let count = self.word()?;
        if count < if ring { 4 } else { 2 } {
            return None;
        }
        let first = self.point()?;
        for _ in 2..count {
            self.point()?;
        }
        let last = self.point()?;
        (!ring || first == last).then_some(())
    }

    fn geometry(&mut self, expected: u32, depth: usize) -> Option<()> {
        if depth > 32 || self.take()? != [1] {
            return None;
        }
        let kind = self.word()?;
        if expected != 0 && kind != expected {
            return None;
        }
        match kind {
            1 => {
                self.point()?;
            }
            2 => self.path(false)?,
            3..=7 => {
                let count = self.word()?;
                if count == 0 && kind != 7 {
                    return None;
                }
                for _ in 0..count {
                    match kind {
                        3 => self.path(true)?,
                        7 => self.geometry(0, depth + 1)?,
                        _ => self.geometry(kind - 3, depth + 1)?,
                    }
                }
            }
            _ => return None,
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(x: f64, y: f64) -> Vec<u8> {
        let mut v = vec![0xe6, 0x10, 0, 0, 1, 1, 0, 0, 0];
        v.extend(x.to_le_bytes());
        v.extend(y.to_le_bytes());
        v
    }

    #[test]
    fn declared_srid_and_longitude_first_storage() {
        let field = Spatial::parse("point NOT NULL /*!80003 SRID 4326 */,").unwrap();
        let p = point(132.25, -37.5);
        assert!(field.accepts(&format!("X'{}'", hex::encode(&p))));
        for (x, y) in [
            (-37.5, 132.25),
            (-180., 0.),
            (181., 0.),
            (0., -91.),
            (f64::NAN, 0.),
            (0., f64::INFINITY),
        ] {
            assert!(!field.valid(&point(x, y)));
        }
        assert!(field.valid(&point(180., -90.)));
        let zero = Spatial::parse("geometry /*!80003 SRID 0 */ DEFAULT NULL").unwrap();
        assert!(zero.accepts("NULL"));
        assert!(!zero.valid(&p));
        let mut cartesian = p.clone();
        cartesian[..4].fill(0);
        assert!(zero.valid(&cartesian));
        assert!(!field.valid(&cartesian));
        assert!(Spatial::parse("point /*!80003 SRID 3857 */ DEFAULT NULL").is_none());
        for token in [
            "NULL",
            "0x01",
            "ST_Point(1,2)",
            "X'00'+1",
            "X'00'; SELECT 1",
        ] {
            assert!(!field.accepts(token));
        }
    }

    #[test]
    fn reject_incomplete_oversized_and_mistyped_wkb() {
        let field = Spatial::parse("geometry DEFAULT NULL").unwrap();
        let mut p = point(3., 4.);
        for n in 0..p.len() {
            assert!(!field.valid(&p[..n]));
        }
        p.push(0);
        assert!(!field.valid(&p));
        for bad in [
            "000000000102000000ffffffff",
            "00000000010300000000000000",
            "00000000010400000001000000010700000000000000",
            "00000000010100008000000000000000000000000000000000",
        ] {
            assert!(!field.valid(&hex::decode(bad).unwrap()));
        }
        let mut nested = vec![0; 4];
        for _ in 0..33 {
            nested.extend([1, 7, 0, 0, 0, 1, 0, 0, 0]);
        }
        nested.extend(&p[4..25]);
        assert!(!field.valid(&nested));
        nested.drain(4..13);
        assert!(field.valid(&nested));
    }
}
