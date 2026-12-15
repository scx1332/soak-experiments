//! Cell values of entities, as the shape describes them. Values come from the
//! block's random stream, except `unique` ones, which derive from the entity
//! number so that nothing about them needs saving.

use std::ops::Range;

use anyhow::{Result, bail};
use golemdb_api::{Budget, CellValue, RecordKey, RecordOp, op};
use rand::Rng;
use rand_distr::Zipf;

use crate::config::{Distribution, EXPIRES_AT, Len, ShapeConfig, ValueType};

pub struct Shape {
    cells: Vec<Cell>,
}

struct Cell {
    name: String,
    attribute: bool,
    ty: ValueType,
    cardinality: u64,
    distribution: Distribution,
    zipf: Option<Zipf<f64>>,
    len: Len,
}

/// An operation and the value bytes it writes.
pub struct Generated<T> {
    pub op: T,
    pub bytes: u64,
}

impl Shape {
    pub fn new(config: &ShapeConfig) -> Result<Self> {
        let attributes = config.attributes.iter().map(|c| (c, true));
        let fields = config.fields.iter().map(|c| (c, false));
        let cells = attributes
            .chain(fields)
            .map(|(spec, attribute)| {
                let zipf = match spec.distribution {
                    Distribution::Zipf => Some(Zipf::new(spec.cardinality as f64, 1.0)?),
                    _ => None,
                };
                Ok(Cell {
                    name: spec.name.clone(),
                    attribute,
                    ty: spec.ty,
                    cardinality: spec.cardinality,
                    distribution: spec.distribution,
                    zipf,
                    len: spec.len.clone(),
                })
            })
            .collect::<Result<_>>()?;
        Ok(Self { cells })
    }

    /// Entity `n` with every cell of the shape and `$expiresAt`.
    pub fn create(
        &self,
        key: RecordKey,
        n: u64,
        expires_at: u64,
        rng: &mut impl Rng,
    ) -> Generated<RecordOp<op::Create>> {
        let mut op = RecordOp::create(key, Budget::Unlimited);
        let mut bytes = 8;
        for cell in &self.cells {
            let (value, len) = cell.value(n, rng);
            bytes += len;
            op = if cell.attribute {
                op.attribute(&cell.name, value)
            } else {
                op.field(&cell.name, value)
            };
        }
        op = op.attribute(EXPIRES_AT, CellValue::from_u64(expires_at));
        Generated { op, bytes }
    }

    /// New values for every cell except `unique` ones and `$expiresAt`.
    pub fn update(&self, key: RecordKey, rng: &mut impl Rng) -> Generated<RecordOp<op::Patch>> {
        let mut op = RecordOp::patch(key, Budget::Unlimited);
        let mut bytes = 0;
        for cell in self
            .cells
            .iter()
            .filter(|c| c.distribution != Distribution::Unique)
        {
            let (value, len) = cell.value(0, rng);
            bytes += len;
            op = if cell.attribute {
                op.attribute(&cell.name, value)
            } else {
                op.field(&cell.name, value)
            };
        }
        Generated { op, bytes }
    }

    /// The value of rank `n` of an attribute: for `uniform` and `zipf`, the
    /// n-th value (zipf's 0 is the most common); for `unique`, entity `n − 1`'s.
    pub fn value_at(&self, name: &str, n: u64) -> Result<CellValue> {
        let cell = self.attribute(name)?;
        let Len::Fixed(len) = cell.len else {
            bail!("`{name}`: queries need a fixed `len`");
        };
        Ok(encode(cell.ty, n, len))
    }

    /// A rank drawn as entities draw their values; for `unique`, the rank of
    /// an entity numbered in `entities`, which may since have gone.
    pub fn random_rank(&self, name: &str, entities: Range<u64>, rng: &mut impl Rng) -> Result<u64> {
        let cell = self.attribute(name)?;
        Ok(match cell.distribution {
            Distribution::Unique if entities.is_empty() => 1,
            Distribution::Unique => rng.random_range(entities) + 1,
            _ => cell.rank(rng),
        })
    }

    /// The `unique` attributes and the values entity `n` holds in them.
    pub fn unique_values(&self, n: u64) -> impl Iterator<Item = (&str, CellValue)> {
        self.cells
            .iter()
            .filter(|c| c.attribute && c.distribution == Distribution::Unique)
            .filter_map(move |c| match c.len {
                Len::Fixed(len) => Some((c.name.as_str(), encode(c.ty, n + 1, len))),
                Len::Ranges(_) => None,
            })
    }

    fn attribute(&self, name: &str) -> Result<&Cell> {
        match self.cells.iter().find(|c| c.attribute && c.name == name) {
            Some(cell) => Ok(cell),
            None => bail!("`{name}` is not an attribute of the shape"),
        }
    }
}

impl Cell {
    /// A value for entity `n` and its length in bytes.
    fn value(&self, n: u64, rng: &mut impl Rng) -> (CellValue, u64) {
        let len = match &self.len {
            Len::Fixed(len) => *len,
            Len::Ranges(ranges) => {
                let mut roll = rng.random_range(0..ranges.iter().map(|r| r.weight).sum());
                let range = ranges
                    .iter()
                    .find(|r| {
                        let hit = roll < r.weight;
                        roll = roll.saturating_sub(r.weight);
                        hit
                    })
                    .expect("roll < total weight");
                rng.random_range(range.min..=range.max)
            }
        };
        let value = match (self.ty, self.distribution) {
            (ValueType::Bytes, _) => {
                let mut bytes = vec![0u8; len];
                rng.fill(&mut bytes[..]);
                CellValue::from_bytes(&bytes)
            }
            (ty, Distribution::Unique) => encode(ty, n + 1, len),
            (ty, _) => encode(ty, self.rank(rng), len),
        };
        let size = if self.ty == ValueType::U64 { 8 } else { len };
        (value, size as u64)
    }

    fn rank(&self, rng: &mut impl Rng) -> u64 {
        match &self.zipf {
            Some(zipf) => rng.sample(zipf) as u64 - 1,
            None => rng.random_range(0..self.cardinality),
        }
    }
}

/// Value `n` of a `u64` or `str` cell of `len` bytes.
fn encode(ty: ValueType, n: u64, len: usize) -> CellValue {
    match ty {
        ValueType::U64 => CellValue::from_u64(n),
        _ => CellValue::from_str(&format!("{n:0>len$x}")),
    }
}

#[cfg(test)]
mod tests {
    use rand::SeedableRng;
    use rand_chacha::ChaCha8Rng;

    use super::*;
    use crate::config::{DEFAULT_SHAPE, ShapeConfig};

    fn shape() -> Shape {
        Shape::new(&toml::from_str::<ShapeConfig>(DEFAULT_SHAPE).unwrap()).unwrap()
    }

    #[test]
    fn a_create_holds_every_cell_and_the_expiry() {
        let mut rng = ChaCha8Rng::seed_from_u64(1);
        let created = shape().create(RecordKey([1; 32]), 41, 900, &mut rng);
        let names: Vec<String> = (created.op.entries().iter())
            .map(|e| e.name.to_string())
            .collect();
        assert_eq!(names.len(), 9);
        assert!(names.contains(&"payload".to_owned()));
        let last = created.op.entries().last().unwrap();
        assert_eq!(last.value, CellValue::from_u64(900));
        let id = created
            .op
            .entries()
            .iter()
            .find(|e| e.name.as_bytes() == b"id")
            .unwrap();
        assert_eq!(id.value, CellValue::from_str(&format!("{:0>36x}", 42)));
        assert!(created.bytes > 1024);
    }

    #[test]
    fn an_update_skips_unique_cells_and_the_expiry() {
        let mut rng = ChaCha8Rng::seed_from_u64(2);
        let update = shape().update(RecordKey([1; 32]), &mut rng);
        let names: Vec<&[u8]> = update
            .op
            .entries()
            .iter()
            .map(|e| e.name.as_bytes())
            .collect();
        assert_eq!(names.len(), 6);
        for skipped in [b"id".as_slice(), b"created", EXPIRES_AT.as_bytes()] {
            assert!(!names.contains(&skipped));
        }
    }

    #[test]
    fn ranks_name_values() {
        let shape = shape();
        assert_eq!(
            shape.value_at("status", 3).unwrap(),
            CellValue::from_str("00000003")
        );
        assert!(shape.value_at("payload", 0).is_err());
        let mut rng = ChaCha8Rng::seed_from_u64(3);
        for _ in 0..100 {
            assert!(shape.random_rank("project", 0..0, &mut rng).unwrap() < 50);
            let id = shape.random_rank("id", 10..20, &mut rng).unwrap();
            assert!((11..=20).contains(&id));
        }
        let unique: Vec<_> = shape.unique_values(9).collect();
        assert_eq!(
            unique[0],
            ("id", CellValue::from_str(&format!("{:0>36x}", 10)))
        );
        assert_eq!(unique[1], ("created", CellValue::from_u64(10)));
    }
}
