use std::{
    collections::HashMap,
    ops::Range,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use netcdf::{
    AttributeValue, Extent, NcTypeDescriptor, Variable, VariableMut,
    types::{FloatType, IntType, NcVariableType},
};

use crate::config::Encoding;

mod chunks;
mod packing;
mod schema;
mod zstd;

#[derive(Debug, PartialEq, Eq, Hash)]
enum CoordinateValue {
    U8(u8),

    I8(i8),

    U16(u16),

    U32(u32),

    U64(u64),

    I16(i16),

    I32(i32),

    I64(i64),

    F32(u32),

    F64(u64),

    Char(i8),

    String(String),
}

#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct NcChar(i8);

// SAFETY: `NcChar` has the exact one-byte representation required by NC_CHAR.
unsafe impl NcTypeDescriptor for NcChar {
    fn type_descriptor() -> NcVariableType {
        NcVariableType::Char
    }
}

struct ChunkGrid {
    shape: Vec<usize>,

    starts: Vec<usize>,

    finished: bool,

    chunk_shape: Vec<usize>,
}

impl ChunkGrid {
    const MAX_BUFFER_BYTES: usize = 8 * 1024 * 1024;

    fn for_type<T>(shape: Vec<usize>) -> Self {
        let mut chunk_shape = shape.clone();
        Self::limit_shape(&mut chunk_shape, Self::MAX_BUFFER_BYTES / size_of::<T>());
        let finished = shape.contains(&0);
        let starts = vec![0; shape.len()];
        Self {
            shape,
            starts,
            finished,
            chunk_shape,
        }
    }

    // A clipped edge stays contiguous because all following axes fit in full.
    fn limit_shape(shape: &mut [usize], mut capacity: usize) {
        for length in shape.iter_mut().rev() {
            *length = (*length).clamp(1, capacity);
            capacity /= *length;
        }
    }

    fn extents(&self) -> impl Iterator<Item = (usize, usize)> + Clone {
        self.starts
            .iter()
            .zip(&self.shape)
            .zip(&self.chunk_shape)
            .map(|((&start, &length), &chunk)| (start, chunk.min(length - start)))
    }

    fn next_extents(
        &mut self,
        destination_ranges: &[Range<usize>],
    ) -> Option<(Vec<Extent>, Vec<Extent>)> {
        if self.finished {
            return None;
        }
        let chunks = self.extents();
        let source = chunks
            .clone()
            .map(|(start, count)| Extent::from(start..start + count))
            .collect();
        let destination = chunks
            .zip(destination_ranges)
            .map(|((start, count), destination)| {
                let start = destination.start + start;
                Extent::from(start..start + count)
            })
            .collect();

        self.advance();
        Some((source, destination))
    }

    fn advance(&mut self) {
        let Some(dimension) = (0..self.starts.len()).rev().find(|&dimension| {
            self.chunk_shape[dimension] < self.shape[dimension] - self.starts[dimension]
        }) else {
            self.finished = true;
            return;
        };
        self.starts[dimension] += self.chunk_shape[dimension];
        self.starts[dimension + 1..].fill(0);
    }
}

#[derive(Debug)]
struct VariablePlan {
    name: String,

    dimensions: Vec<String>,

    attributes: Vec<(String, AttributeValue)>,

    variable_type: NcVariableType,
}

impl VariablePlan {
    fn is_coordinate(&self) -> bool {
        self.dimensions.as_slice() == [self.name.as_str()]
    }
}

#[derive(Debug)]
struct DimensionPlan {
    len: usize,

    name: String,

    ranges: Vec<Option<Range<usize>>>,
}

#[derive(Debug)]
struct DimensionMetadata {
    len: usize,

    name: String,

    coordinate: Option<CoordinateMetadata>,
}

#[derive(Debug)]
struct NetcdfPartMetadata {
    variables: Vec<VariablePlan>,

    attributes: Vec<(String, AttributeValue)>,

    dimensions: Vec<DimensionMetadata>,
}

#[derive(Debug)]
struct CoordinateMetadata {
    values: Vec<CoordinateValue>,

    attributes: Vec<(String, AttributeValue)>,

    variable_type: NcVariableType,
}

#[derive(Default)]
struct CombinedCoordinates<'a> {
    values: Vec<&'a CoordinateValue>,

    positions: HashMap<&'a CoordinateValue, usize>,
}

impl<'a> CombinedCoordinates<'a> {
    fn insert(&mut self, name: &str, values: &'a [CoordinateValue]) -> Result<Range<usize>> {
        let Some(first) = values.first() else {
            return Ok(0..0);
        };
        if let Some(&start) = self.positions.get(first) {
            let end = start + values.len();
            ensure!(
                self.values
                    .get(start..end)
                    .is_some_and(|existing| existing.iter().copied().eq(values)),
                "coordinate `{name}` overlaps existing values non-contiguously"
            );
            return Ok(start..end);
        }

        ensure!(
            values
                .iter()
                .all(|value| !self.positions.contains_key(value)),
            "coordinate `{name}` overlaps existing values non-contiguously"
        );
        let start = self.values.len();
        for (offset, value) in values.iter().enumerate() {
            ensure!(
                self.positions.insert(value, start + offset).is_none(),
                "coordinate `{name}` contains duplicate values"
            );
        }
        self.values.extend(values);
        Ok(start..self.values.len())
    }
}

fn copy_typed<T: NcTypeDescriptor + Copy>(
    source: &Variable<'_>,
    destination: &mut VariableMut<'_>,
    destination_ranges: &[Range<usize>],
    shape: Vec<usize>,
) -> Result<()> {
    let mut chunks = ChunkGrid::for_type::<T>(shape);
    while let Some((source_extents, destination_extents)) = chunks.next_extents(destination_ranges)
    {
        let values = source.get_values::<T, _>(source_extents)?;
        destination.put_values(&values, destination_extents)?;
    }
    Ok(())
}

fn copy_strings(
    source: &Variable<'_>,
    destination: &mut VariableMut<'_>,
    destination_ranges: &[Range<usize>],
    shape: &[usize],
) -> Result<()> {
    visit_indices(shape, destination_ranges, |indices, destination_indices| {
        let value = source.get_string(indices)?;
        destination.put_string(&value, destination_indices)?;
        Ok(true)
    })?;
    Ok(())
}

fn copy_variable(
    source: &Variable<'_>,
    destination: &mut VariableMut<'_>,
    destination_ranges: &[Range<usize>],
) -> Result<()> {
    let shape = source
        .dimensions()
        .iter()
        .map(netcdf::Dimension::len)
        .collect::<Vec<_>>();
    ensure!(
        shape.len() == destination_ranges.len(),
        "NetCDF variable `{}` has an invalid destination rank",
        source.name()
    );
    macro_rules! copy_values {
        ($type:ty) => {{
            copy_typed::<$type>(source, destination, destination_ranges, shape)?;
        }};
    }
    match source.vartype() {
        NcVariableType::Int(IntType::U8) => copy_values!(u8),
        NcVariableType::Int(IntType::U16) => copy_values!(u16),
        NcVariableType::Int(IntType::U32) => copy_values!(u32),
        NcVariableType::Int(IntType::U64) => copy_values!(u64),
        NcVariableType::Int(IntType::I8) => copy_values!(i8),
        NcVariableType::Int(IntType::I16) => copy_values!(i16),
        NcVariableType::Int(IntType::I32) => copy_values!(i32),
        NcVariableType::Int(IntType::I64) => copy_values!(i64),
        NcVariableType::Float(FloatType::F32) => copy_values!(f32),
        NcVariableType::Float(FloatType::F64) => copy_values!(f64),
        NcVariableType::Char => copy_values!(NcChar),
        NcVariableType::String => copy_strings(source, destination, destination_ranges, &shape)?,
        other => bail!(
            "NetCDF variable `{}` uses an unsupported type {other:?}",
            source.name()
        ),
    }
    Ok(())
}

pub(super) fn merge_netcdf(parts: &[PathBuf], path: &Path, encoding: &Encoding) -> Result<()> {
    zstd::register()?;
    let files = parts
        .iter()
        .map(|path| {
            netcdf::open(path)
                .with_context(|| format!("failed to open NetCDF part {}", path.display()))
        })
        .collect::<Result<Vec<_>>>()?;
    let part_plans = files
        .iter()
        .zip(parts)
        .map(|(file, path)| read_netcdf_metadata(file, path))
        .collect::<Result<Vec<_>>>()?;

    let dimensions = plan_dimensions(&part_plans)?;
    let mut variables = plan_variables(&part_plans, parts)?;
    packing::select(&mut variables, &encoding.packing)?;
    let mut output = netcdf::create(path).context("failed to create assembled NetCDF file")?;

    if let Some(first) = part_plans.first() {
        for (name, value) in &first.attributes {
            output.add_attribute(name, value.clone())?;
        }
    }
    for dimension in &dimensions {
        output.add_dimension(&dimension.name, dimension.len)?;
    }
    let mut writer = if encoding.enabled() {
        let compression = encoding.compression;
        output.close()?;
        let layouts = schema::define(path, &variables, &dimensions, compression)?;
        output = netcdf::append(path)?;
        chunks::Writer::new(path, compression, layouts)?
    } else {
        for Definition { variable, .. } in &variables {
            let names = variable
                .dimensions
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>();
            let mut destination =
                output.add_variable_with_type(&variable.name, &names, &variable.variable_type)?;
            for (name, value) in &variable.attributes {
                destination.put_attribute(name, value.clone())?;
            }
        }

        None
    };
    copy_parts(
        &files,
        &dimensions,
        &mut output,
        writer.as_mut(),
        &variables,
    )?;
    drop(writer);
    output.close()?;
    Ok(())
}

fn copy_parts(
    files: &[netcdf::File],
    dimensions: &[DimensionPlan],
    output: &mut netcdf::FileMut,
    mut writer: Option<&mut chunks::Writer<'_>>,
    variables: &[Definition<'_>],
) -> Result<()> {
    struct Region {
        file: usize,
        ranges: Vec<Range<usize>>,
    }
    let mut fields = variables
        .iter()
        .map(|d| {
            (
                d.variable.name.as_str(),
                (d.packing.as_ref(), Vec::<Region>::new()),
            )
        })
        .collect::<HashMap<_, _>>();
    let mut buffer = packing::Buffer::default();
    for (file_index, file) in files.iter().enumerate() {
        for source in file.variables() {
            let name = source.name();
            let ranges = source
                .dimensions()
                .iter()
                .map(|dimension| {
                    let name = dimension.name();
                    let range = dimensions
                        .iter()
                        .find(|candidate| candidate.name == name)
                        .and_then(|candidate| candidate.ranges[file_index].clone())
                        .with_context(|| format!("dimension `{name}` has no assembly range"))?;
                    Ok(range)
                })
                .collect::<Result<Vec<_>>>()?;

            let (packing, previous) = fields
                .get_mut(name.as_str())
                .with_context(|| format!("missing definition for `{name}`"))?;
            if let Some(existing) = previous
                .iter()
                .find(|existing| ranges_overlap(&existing.ranges, &ranges))
            {
                ensure!(
                    existing.ranges == ranges,
                    "NetCDF variable `{name}` has partially overlapping output regions"
                );
                // Compare original samples before quantization can hide conflicting values.
                let original = files[existing.file]
                    .variable(&name)
                    .context("missing original variable")?;
                let local = ranges.iter().map(|r| 0..r.len()).collect::<Vec<_>>();
                ensure!(
                    variables_equal(&source, &original, &local)?,
                    "NetCDF variable `{name}` has conflicting values in an overlapping region"
                );
                continue;
            }
            let encoder = packing.map(|plan| plan.encoder(&source)).transpose()?;
            let written = match writer.as_deref_mut() {
                Some(writer) => writer
                    .write(&name, &source, &ranges, encoder.as_ref())
                    .with_context(|| format!("failed to compress NetCDF variable `{name}`"))?,
                None => false,
            };
            if !written {
                let mut destination = output
                    .variable_mut(&name)
                    .with_context(|| format!("assembled NetCDF variable `{name}` is missing"))?;
                if let Some(encoder) = encoder {
                    buffer.copy(&encoder, &source, &mut destination, &ranges)?;
                } else {
                    copy_variable(&source, &mut destination, &ranges)?;
                }
            }
            previous.push(Region {
                file: file_index,
                ranges,
            });
        }
    }
    Ok(())
}

fn ranges_overlap(left: &[Range<usize>], right: &[Range<usize>]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| left.start < right.end && right.start < left.end)
}

fn plan_dimension(parts: &[NetcdfPartMetadata], name: String) -> Result<DimensionPlan> {
    let occurrences = parts
        .iter()
        .enumerate()
        .filter_map(|(index, part)| {
            part.dimensions
                .iter()
                .find(|dimension| dimension.name == name)
                .map(|dimension| (index, dimension))
        })
        .collect::<Vec<_>>();
    let first_coordinate = occurrences[0].1.coordinate.as_ref();
    ensure!(
        occurrences
            .iter()
            .all(|(_, dimension)| { dimension.coordinate.is_some() == first_coordinate.is_some() }),
        "dimension `{name}` has a coordinate variable in only some NetCDF parts"
    );

    let mut ranges = vec![None; parts.len()];
    let Some(first_coordinate) = first_coordinate else {
        let len = occurrences[0].1.len;
        ensure!(
            occurrences
                .iter()
                .all(|(_, candidate)| candidate.len == len),
            "dimension `{name}` changes size but has no coordinate variable"
        );
        for (index, _) in occurrences {
            ranges[index] = Some(0..len);
        }
        return Ok(DimensionPlan { len, name, ranges });
    };

    let expected_type = &first_coordinate.variable_type;
    let expected_attributes = &first_coordinate.attributes;
    let mut combined = CombinedCoordinates::default();
    for (index, dimension) in occurrences {
        let coordinate = dimension
            .coordinate
            .as_ref()
            .expect("coordinate variable exists");
        ensure!(
            &coordinate.variable_type == expected_type,
            "coordinate variable `{name}` has an incompatible schema"
        );
        ensure!(
            attributes_equal(&coordinate.attributes, expected_attributes),
            "coordinate variable `{name}` has incompatible metadata across parts"
        );
        ensure!(
            coordinate.values.len() == dimension.len,
            "coordinate variable `{name}` has an invalid length"
        );
        ranges[index] = Some(combined.insert(&name, &coordinate.values)?);
    }
    Ok(DimensionPlan {
        name,
        len: combined.values.len(),
        ranges,
    })
}

struct Definition<'a> {
    path: &'a Path,
    variable: &'a VariablePlan,
    packing: Option<packing::Plan<'a>>,
}

fn plan_variables<'a>(
    parts: &'a [NetcdfPartMetadata],
    paths: &'a [PathBuf],
) -> Result<Vec<Definition<'a>>> {
    let mut plans: Vec<Definition<'_>> = Vec::new();
    for (part, path) in parts.iter().zip(paths) {
        for variable in &part.variables {
            if let Some(existing) = plans
                .iter()
                .map(|plan| plan.variable)
                .find(|plan| plan.name == variable.name)
            {
                ensure!(
                    existing.dimensions == variable.dimensions
                        && existing.variable_type == variable.variable_type
                        && attributes_equal(&existing.attributes, &variable.attributes),
                    "NetCDF variable `{}` has an incompatible schema across parts",
                    variable.name
                );
                continue;
            }
            plans.push(Definition {
                path,
                variable,
                packing: None,
            });
        }
    }
    Ok(plans)
}

fn plan_dimensions(parts: &[NetcdfPartMetadata]) -> Result<Vec<DimensionPlan>> {
    let mut names = Vec::new();
    for part in parts {
        for dimension in &part.dimensions {
            if !names.contains(&dimension.name) {
                names.push(dimension.name.clone());
            }
        }
    }

    names
        .into_iter()
        .map(|name| plan_dimension(parts, name))
        .collect()
}

fn variables_equal(
    source: &Variable<'_>,
    destination: &Variable<'_>,
    destination_ranges: &[Range<usize>],
) -> Result<bool> {
    let shape = source
        .dimensions()
        .iter()
        .map(netcdf::Dimension::len)
        .collect::<Vec<_>>();
    ensure!(
        shape.len() == destination_ranges.len(),
        "invalid comparison rank"
    );
    macro_rules! compare_values {
        ($type:ty) => {
            variable_values_equal::<$type>(
                source,
                destination,
                destination_ranges,
                shape,
                PartialEq::eq,
            )
        };
    }
    match source.vartype() {
        NcVariableType::Int(IntType::U8) => compare_values!(u8),
        NcVariableType::Int(IntType::U16) => compare_values!(u16),
        NcVariableType::Int(IntType::U32) => compare_values!(u32),
        NcVariableType::Int(IntType::U64) => compare_values!(u64),
        NcVariableType::Int(IntType::I8) => compare_values!(i8),
        NcVariableType::Int(IntType::I16) => compare_values!(i16),
        NcVariableType::Int(IntType::I32) => compare_values!(i32),
        NcVariableType::Int(IntType::I64) => compare_values!(i64),
        NcVariableType::Float(FloatType::F32) => variable_values_equal::<f32>(
            source,
            destination,
            destination_ranges,
            shape,
            |left, right| left.to_bits() == right.to_bits(),
        ),
        NcVariableType::Float(FloatType::F64) => variable_values_equal::<f64>(
            source,
            destination,
            destination_ranges,
            shape,
            |left, right| left.to_bits() == right.to_bits(),
        ),
        NcVariableType::Char => compare_values!(NcChar),
        NcVariableType::String => {
            string_values_equal(source, destination, destination_ranges, &shape)
        }
        other => bail!(
            "NetCDF variable `{}` uses an unsupported type {other:?}",
            source.name()
        ),
    }
}

fn visit_indices(
    shape: &[usize],
    destination_ranges: &[Range<usize>],
    mut visit: impl FnMut(&[usize], &[usize]) -> Result<bool>,
) -> Result<bool> {
    if shape.contains(&0) {
        return Ok(true);
    }
    let mut indices = vec![0; shape.len()];
    let mut destination_indices = vec![0; shape.len()];
    loop {
        for ((destination, &index), range) in destination_indices
            .iter_mut()
            .zip(&indices)
            .zip(destination_ranges)
        {
            *destination = range.start + index;
        }
        if !visit(&indices, &destination_indices)? {
            return Ok(false);
        }
        if !advance_indices(&mut indices, shape) {
            return Ok(true);
        }
    }
}

fn advance_indices(indices: &mut [usize], shape: &[usize]) -> bool {
    let Some(dimension) = (0..indices.len())
        .rev()
        .find(|&dimension| indices[dimension] + 1 < shape[dimension])
    else {
        return false;
    };
    indices[dimension] += 1;
    indices[dimension + 1..].fill(0);
    true
}

fn attributes_equal(left: &[(String, AttributeValue)], right: &[(String, AttributeValue)]) -> bool {
    left.len() == right.len()
        && left.iter().all(|(name, value)| {
            right.iter().any(|(candidate_name, candidate_value)| {
                name == candidate_name && attribute_values_equal(value, candidate_value)
            })
        })
}

fn coordinate_values(variable: &Variable<'_>) -> Result<Vec<CoordinateValue>> {
    macro_rules! values {
        ($type:ty, $convert:expr) => {
            variable
                .get_values::<$type, _>(..)?
                .into_iter()
                .map($convert)
                .collect()
        };
    }
    let values = match variable.vartype() {
        NcVariableType::Int(IntType::U8) => values!(u8, CoordinateValue::U8),
        NcVariableType::Int(IntType::U16) => values!(u16, CoordinateValue::U16),
        NcVariableType::Int(IntType::U32) => values!(u32, CoordinateValue::U32),
        NcVariableType::Int(IntType::U64) => values!(u64, CoordinateValue::U64),
        NcVariableType::Int(IntType::I8) => values!(i8, CoordinateValue::I8),
        NcVariableType::Int(IntType::I16) => values!(i16, CoordinateValue::I16),
        NcVariableType::Int(IntType::I32) => values!(i32, CoordinateValue::I32),
        NcVariableType::Int(IntType::I64) => values!(i64, CoordinateValue::I64),
        NcVariableType::Float(FloatType::F32) => {
            values!(f32, |value: f32| CoordinateValue::F32(value.to_bits()))
        }
        NcVariableType::Float(FloatType::F64) => {
            values!(f64, |value: f64| CoordinateValue::F64(value.to_bits()))
        }
        NcVariableType::Char => values!(NcChar, |value: NcChar| CoordinateValue::Char(value.0)),
        NcVariableType::String => (0..variable.len())
            .map(|index| variable.get_string(index).map(CoordinateValue::String))
            .collect::<netcdf::Result<Vec<_>>>()?,
        other => bail!(
            "coordinate variable `{}` uses an unsupported type {other:?}",
            variable.name()
        ),
    };
    Ok(values)
}

fn string_values_equal(
    source: &Variable<'_>,
    destination: &Variable<'_>,
    destination_ranges: &[Range<usize>],
    shape: &[usize],
) -> Result<bool> {
    visit_indices(shape, destination_ranges, |indices, destination_indices| {
        Ok(source.get_string(indices)? == destination.get_string(destination_indices)?)
    })
}

fn read_netcdf_metadata(file: &netcdf::File, path: &Path) -> Result<NetcdfPartMetadata> {
    ensure!(
        file.groups()?.next().is_none(),
        "NetCDF groups are not supported while assembling {}",
        path.display()
    );
    let attributes = read_attributes(file.attributes())?;
    let dimensions = file
        .dimensions()
        .map(|dimension| {
            let name = dimension.name();
            let coordinate = file
                .variable(&name)
                .map(|variable| -> Result<CoordinateMetadata> {
                    let coordinate_dimensions = variable
                        .dimensions()
                        .iter()
                        .map(netcdf::Dimension::name)
                        .collect::<Vec<_>>();
                    ensure!(
                        coordinate_dimensions.as_slice() == [name.as_str()],
                        "coordinate variable `{name}` has an incompatible schema"
                    );
                    Ok(CoordinateMetadata {
                        variable_type: variable.vartype(),
                        attributes: read_attributes(variable.attributes())?,
                        values: coordinate_values(&variable)?,
                    })
                })
                .transpose()?;
            Ok(DimensionMetadata {
                name,
                len: dimension.len(),
                coordinate,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let variables = file
        .variables()
        .map(|variable| {
            let variable_type = variable.vartype();
            ensure!(
                matches!(
                    variable_type,
                    NcVariableType::Int(_)
                        | NcVariableType::Float(_)
                        | NcVariableType::Char
                        | NcVariableType::String
                ),
                "NetCDF variable `{}` uses an unsupported type {variable_type:?}",
                variable.name()
            );
            Ok(VariablePlan {
                name: variable.name(),
                dimensions: variable
                    .dimensions()
                    .iter()
                    .map(netcdf::Dimension::name)
                    .collect(),
                variable_type,
                attributes: read_attributes(variable.attributes())?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(NetcdfPartMetadata {
        variables,
        attributes,
        dimensions,
    })
}

fn read_attributes<'a>(
    attributes: impl Iterator<Item = netcdf::Attribute<'a>>,
) -> Result<Vec<(String, AttributeValue)>> {
    attributes
        .map(|attribute| Ok((attribute.name().to_owned(), attribute.value()?)))
        .collect()
}

fn variable_values_equal<T: NcTypeDescriptor + Copy>(
    source: &Variable<'_>,
    destination: &Variable<'_>,
    destination_ranges: &[Range<usize>],
    shape: Vec<usize>,
    equal: impl Fn(&T, &T) -> bool,
) -> Result<bool> {
    let mut chunks = ChunkGrid::for_type::<T>(shape);
    while let Some((source_extents, destination_extents)) = chunks.next_extents(destination_ranges)
    {
        let left = source.get_values::<T, _>(source_extents)?;
        let right = destination.get_values::<T, _>(destination_extents)?;
        if !left
            .iter()
            .zip(&right)
            .all(|(left, right)| equal(left, right))
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn attribute_values_equal(left: &AttributeValue, right: &AttributeValue) -> bool {
    match (left, right) {
        (AttributeValue::Float(left), AttributeValue::Float(right)) => {
            left.to_bits() == right.to_bits()
        }
        (AttributeValue::Double(left), AttributeValue::Double(right)) => {
            left.to_bits() == right.to_bits()
        }
        (AttributeValue::Floats(left), AttributeValue::Floats(right)) => left
            .iter()
            .map(|value| value.to_bits())
            .eq(right.iter().map(|value| value.to_bits())),
        (AttributeValue::Doubles(left), AttributeValue::Doubles(right)) => left
            .iter()
            .map(|value| value.to_bits())
            .eq(right.iter().map(|value| value.to_bits())),
        _ => left == right,
    }
}

#[cfg(test)]
mod tests;
