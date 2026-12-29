//! Convert stored values to physical units before applying the output scale.
use std::ops::Range;

use anyhow::{Context, Result, bail, ensure};
use netcdf::{
    AttributeValue, NcTypeDescriptor, Variable, VariableMut,
    types::{FloatType, IntType, NcVariableType},
};

use super::{ChunkGrid, Definition, VariablePlan};
use crate::config::{PackedType, Packing};

impl PackedType {
    pub(super) const fn width(self) -> usize {
        match self {
            Self::I16 => 2,
            Self::I32 => 4,
        }
    }
    pub(super) const fn fill(self) -> i32 {
        match self {
            Self::I16 => i16::MIN as i32,
            Self::I32 => i32::MIN,
        }
    }
}

pub(super) fn select<'a>(variables: &mut [Definition<'a>], rules: &'a [Packing]) -> Result<()> {
    for rule in rules {
        let name = &rule.field;
        let definition = variables
            .iter_mut()
            .find(|d| d.variable.name == *name)
            .with_context(|| {
                format!("packing field `{name}` not found; use the NetCDF variable name")
            })?;
        definition.packing = Some(Plan::new(definition.variable, rule)?);
    }
    Ok(())
}

pub(super) fn replaced_attribute(name: &str) -> bool {
    matches!(
        name,
        "_FillValue"
            | "missing_value"
            | "scale_factor"
            | "add_offset"
            | "valid_min"
            | "valid_max"
            | "valid_range"
            | "actual_range"
            | "_Unsigned"
    )
}

// Attributes are shared by all parts with the same schema. Fill mode is file-specific.
pub(super) struct Plan<'a> {
    pub(super) rule: &'a Packing,
    scale: f64,
    offset: f64,
    missing: Option<f64>,
    read_fill: FillReader,
}

type FillReader = fn(&Variable<'_>) -> netcdf::Result<Option<f64>>;

fn read_fill<T: NcTypeDescriptor + Copy + Into<f64>>(
    source: &Variable<'_>,
) -> netcdf::Result<Option<f64>> {
    source.fill_value::<T>().map(|value| value.map(Into::into))
}

impl<'a> Plan<'a> {
    fn new(var: &VariablePlan, rule: &'a Packing) -> Result<Self> {
        let name = &var.name;
        ensure!(
            !var.is_coordinate(),
            "cannot pack coordinate variable `{name}`"
        );
        let read_fill: FillReader = match var.variable_type {
            NcVariableType::Float(FloatType::F32) => read_fill::<f32>,
            NcVariableType::Float(FloatType::F64) => read_fill::<f64>,
            NcVariableType::Int(IntType::I8) => read_fill::<i8>,
            NcVariableType::Int(IntType::U8) => read_fill::<u8>,
            NcVariableType::Int(IntType::I16) => read_fill::<i16>,
            NcVariableType::Int(IntType::U16) => read_fill::<u16>,
            NcVariableType::Int(IntType::I32) => read_fill::<i32>,
            NcVariableType::Int(IntType::U32) => read_fill::<u32>,
            _ => bail!(
                "unsupported packing source type for `{name}`: {:?}",
                var.variable_type
            ),
        };
        let mut plan = Self {
            rule,
            read_fill,
            scale: 1.0,
            offset: 0.0,
            missing: None,
        };
        for (key, value) in &var.attributes {
            let number = || {
                f64::try_from(value.clone()).with_context(|| format!("invalid {key} for `{name}`"))
            };
            match key.as_str() {
                "scale_factor" => plan.scale = number()?,
                "add_offset" => plan.offset = number()?,
                "missing_value" => plan.missing = Some(number()?),
                "_Unsigned" if matches!(value, AttributeValue::Str(v) if v.eq_ignore_ascii_case("true")) =>
                {
                    bail!("cannot pack _Unsigned variable `{name}`")
                }
                _ => {}
            }
        }
        ensure!(
            plan.scale.is_finite() && plan.offset.is_finite(),
            "non-finite source scaling for `{name}`"
        );
        Ok(plan)
    }

    pub(super) fn encoder(&self, source: &Variable<'_>) -> Result<Encoder<'_>> {
        Ok(Encoder {
            plan: self,
            fill: (self.read_fill)(source)?,
        })
    }
}

pub(super) struct Encoder<'a> {
    plan: &'a Plan<'a>,
    fill: Option<f64>,
}

impl Encoder<'_> {
    #[allow(clippy::cast_possible_truncation)]
    fn encode(&self, raw: f64) -> Result<i32> {
        let rule = self.plan.rule;
        let fill = rule.data_type.fill();
        if raw.is_nan() || Some(raw) == self.fill || Some(raw) == self.plan.missing {
            return Ok(fill);
        }
        let value = raw.mul_add(self.plan.scale, self.plan.offset);
        let code = ((value - rule.add_offset) / rule.scale_factor).round();
        // The lowest code is reserved for missing samples.
        let limit = f64::from(-(fill + 1));
        ensure!(
            (-limit..=limit).contains(&code),
            "value {value} of `{}` is outside the configured {:?} range",
            rule.field,
            rule.data_type
        );
        Ok(code as i32)
    }

    fn encode_into<T>(
        &self,
        values: &[f64],
        output: &mut [T],
        convert: impl Fn(i32) -> T,
    ) -> Result<()> {
        ensure!(
            output.len() == values.len(),
            "incorrect packed buffer length"
        );
        for (dst, &raw) in output.iter_mut().zip(values) {
            *dst = convert(self.encode(raw)?);
        }
        Ok(())
    }

    pub(super) fn encode_bytes(&self, values: &[f64], output: &mut [u8]) -> Result<()> {
        ensure!(
            output.len() == values.len() * self.plan.rule.data_type.width(),
            "incorrect packed byte count"
        );
        match self.plan.rule.data_type {
            PackedType::I16 => self.encode_into(values, output.as_chunks_mut::<2>().0, |x| {
                short(x).to_ne_bytes()
            }),
            PackedType::I32 => {
                self.encode_into(values, output.as_chunks_mut::<4>().0, i32::to_ne_bytes)
            }
        }
    }
}

// Both i16 paths call this only after checking the rounded code against the i16 range.
#[allow(clippy::cast_possible_truncation)]
fn short(code: i32) -> i16 {
    code as i16
}

#[derive(Default)]
pub(super) struct Buffer {
    samples: Vec<f64>,
    shorts: Vec<i16>,
    ints: Vec<i32>,
}

impl Buffer {
    pub(super) fn copy(
        &mut self,
        encoder: &Encoder<'_>,
        source: &Variable<'_>,
        dest: &mut VariableMut<'_>,
        ranges: &[Range<usize>],
    ) -> Result<()> {
        let mut grid = ChunkGrid::for_type::<f64>(ranges.iter().map(Range::len).collect());
        while !grid.finished {
            let count = grid.extents().map(|(_, n)| n).product();
            let (src, target) = grid
                .next_extents(ranges)
                .context("missing packing extents")?;
            self.samples.resize(count, 0.0);
            source.get_values_into(&mut self.samples, src)?;
            match encoder.plan.rule.data_type {
                PackedType::I16 => {
                    self.shorts.resize(count, 0);
                    encoder.encode_into(&self.samples, &mut self.shorts, short)?;
                    dest.put_values(&self.shorts, target)?;
                }
                PackedType::I32 => {
                    self.ints.resize(count, 0);
                    encoder.encode_into(&self.samples, &mut self.ints, std::convert::identity)?;
                    dest.put_values(&self.ints, target)?;
                }
            }
        }
        Ok(())
    }
}
