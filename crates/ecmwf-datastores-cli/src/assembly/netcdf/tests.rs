use crate::assembly::assemble_blocking;
use crate::config::CompressionLevel;

use super::*;

#[test]
fn empty_netcdf_dimensions_produce_no_chunks() {
    for shape in [vec![0], vec![0, 2], vec![2, 0], vec![2, 0, 3]] {
        let ranges = shape.iter().map(|&length| 0..length).collect::<Vec<_>>();
        let mut chunks = ChunkGrid::for_type::<f32>(shape);
        assert!(chunks.next_extents(&ranges).is_none());
    }
}

#[test]
fn scalar_netcdf_variable_produces_one_chunk() {
    let mut chunks = ChunkGrid::for_type::<f32>(vec![]);
    let (source, destination) = chunks.next_extents(&[]).unwrap();
    assert!(source.is_empty());
    assert!(destination.is_empty());
    assert!(chunks.next_extents(&[]).is_none());
}

#[test]
fn chunks_cover_uneven_dimensions_with_bounded_buffers_and_offsets() {
    let shape = vec![2, 1025, 1025];
    let offsets = [3..5, 7..1032, 11..1036];
    let mut chunks = ChunkGrid::for_type::<u64>(shape.clone());
    let mut total = 0;
    let mut chunk_count = 0;
    while let Some((source, destination)) = chunks.next_extents(&offsets) {
        let mut volume = 1;
        for (((source, destination), offset), &length) in
            source.iter().zip(&destination).zip(&offsets).zip(&shape)
        {
            let Extent::SliceEnd { start, end, stride } = source else {
                panic!("chunk source must be a contiguous range");
            };
            let Extent::SliceEnd {
                start: target_start,
                end: target_end,
                stride: target_stride,
            } = destination
            else {
                panic!("chunk destination must be a contiguous range");
            };
            assert_eq!((*stride, *target_stride), (1, 1));
            assert!(*start < *end && *end <= length);
            assert_eq!(
                (*target_start, *target_end),
                (start + offset.start, end + offset.start)
            );
            volume *= end - start;
        }
        assert!(volume * size_of::<u64>() <= ChunkGrid::MAX_BUFFER_BYTES);
        total += volume;
        chunk_count += 1;
    }
    assert_eq!(total, shape.iter().product::<usize>());
    assert_eq!(chunk_count, 4);
}

#[test]
fn string_coordinates_preserve_order_and_require_contiguous_overlap() {
    let first = ["a", "b", "c"].map(|value| CoordinateValue::String(value.into()));
    let overlap = ["b", "c"].map(|value| CoordinateValue::String(value.into()));
    let noncontiguous = ["b", "a"].map(|value| CoordinateValue::String(value.into()));
    let duplicate = ["d", "d"].map(|value| CoordinateValue::String(value.into()));
    let mut combined = CombinedCoordinates::default();
    assert_eq!(combined.insert("station", &first).unwrap(), 0..3);
    assert_eq!(combined.insert("station", &overlap).unwrap(), 1..3);
    assert!(combined.insert("station", &noncontiguous).is_err());
    assert!(combined.insert("station", &duplicate).is_err());
}

#[test]
fn merges_multidimensional_strings_and_checks_overlapping_values() {
    for conflicting in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let parts = (0..3)
            .map(|index| {
                let path = directory.path().join(format!("part-{index}.nc"));
                let mut file = netcdf::create(&path).unwrap();
                file.add_dimension("time", 1).unwrap();
                file.add_dimension("station", 2).unwrap();
                file.add_variable::<i32>("time", &["time"])
                    .unwrap()
                    .put_value(i32::from(index > 0), 0)
                    .unwrap();
                let mut labels = file
                    .add_variable_with_type("labels", &["time", "station"], &NcVariableType::String)
                    .unwrap();
                labels.put_string("first", [0, 0]).unwrap();
                labels
                    .put_string(
                        if conflicting && index == 2 {
                            "conflict"
                        } else {
                            "second"
                        },
                        [0, 1],
                    )
                    .unwrap();
                file.close().unwrap();
                path
            })
            .collect::<Vec<_>>();
        let target = directory.path().join("assembled.nc");
        let result = assemble_blocking(&parts, &target, false, &Encoding::default());
        if conflicting {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("conflicting values")
            );
            assert!(parts.iter().all(|path| path.exists()));
            assert!(!target.exists());
        } else {
            result.unwrap();
            let output = netcdf::open(target).unwrap();
            let labels = output.variable("labels").unwrap();
            for time in 0..2 {
                assert_eq!(labels.get_string([time, 0]).unwrap(), "first");
                assert_eq!(labels.get_string([time, 1]).unwrap(), "second");
            }
        }
    }
}

#[test]
fn merges_netcdf_parts_by_coordinate() {
    let directory = tempfile::tempdir().unwrap();
    let first = directory.path().join(".result.part-1.nc");
    let second = directory.path().join(".result.part-2.nc");
    let target = directory.path().join("result.nc");
    write_netcdf_part(&first, &[0, 1], "temperature", &[10.0, 11.0, 12.0, 13.0]);
    write_netcdf_part(&second, &[2, 3], "temperature", &[20.0, 21.0, 22.0, 23.0]);

    assemble_blocking(&[first, second], &target, false, &Encoding::default()).unwrap();

    let output = netcdf::open(target).unwrap();
    assert_eq!(output.dimension_len("time"), Some(4));
    assert_eq!(
        output
            .variable("time")
            .unwrap()
            .get_values::<i32, _>(..)
            .unwrap(),
        [0, 1, 2, 3]
    );
    assert_eq!(
        output
            .variable("temperature")
            .unwrap()
            .get_values::<f32, _>(..)
            .unwrap(),
        [10.0, 11.0, 12.0, 13.0, 20.0, 21.0, 22.0, 23.0]
    );
    assert_eq!(
        output
            .variable("temperature")
            .unwrap()
            .attribute_value("_FillValue")
            .unwrap()
            .unwrap(),
        AttributeValue::Float(-9999.0)
    );
    assert_eq!(
        output
            .variable("origin")
            .unwrap()
            .get_values::<NcChar, _>(..)
            .unwrap()
            .into_iter()
            .map(|value| value.0.cast_unsigned())
            .collect::<Vec<_>>(),
        b"CDS"
    );
    assert_eq!(
        output
            .variable("experiment")
            .unwrap()
            .get_string(())
            .unwrap(),
        "reanalysis"
    );
}

#[test]
fn merges_disjoint_netcdf_variables() {
    let directory = tempfile::tempdir().unwrap();
    let first = directory.path().join(".result.part-1.nc");
    let second = directory.path().join(".result.part-2.nc");
    let target = directory.path().join("result.nc");
    write_netcdf_part(&first, &[0], "temperature", &[10.0, 11.0]);
    write_netcdf_part(&second, &[0], "precipitation", &[1.0, 2.0]);

    assemble_blocking(&[first, second], &target, false, &Encoding::default()).unwrap();

    let output = netcdf::open(target).unwrap();
    assert_eq!(
        output
            .variable("temperature")
            .unwrap()
            .get_values::<f32, _>(..)
            .unwrap(),
        [10.0, 11.0]
    );
    assert_eq!(
        output
            .variable("precipitation")
            .unwrap()
            .get_values::<f32, _>(..)
            .unwrap(),
        [1.0, 2.0]
    );
}

#[test]
fn conflicting_overlapping_netcdf_values_preserve_parts() {
    let directory = tempfile::tempdir().unwrap();
    let first = directory.path().join(".result.part-1.nc");
    let second = directory.path().join(".result.part-2.nc");
    let target = directory.path().join("result.nc");
    write_overlapping_netcdf_part(&first, 0, &[10.0, 11.0]);
    write_overlapping_netcdf_part(&second, 1, &[20.0, 21.0]);

    let error = assemble_blocking(
        &[first.clone(), second.clone()],
        &target,
        false,
        &Encoding::default(),
    )
    .unwrap_err();

    assert!(error.to_string().contains("conflicting values"));
    assert!(!target.exists());
    assert!(first.exists());
    assert!(second.exists());
}

fn write_overlapping_netcdf_part(path: &Path, valid_time: i64, values: &[f32]) {
    let mut file = netcdf::create(path).unwrap();
    file.add_dimension("latitude", 2).unwrap();
    file.add_variable::<f32>("latitude", &["latitude"])
        .unwrap()
        .put_values(&[50.0, 40.0], ..)
        .unwrap();
    file.add_variable::<i64>("valid_time", &[])
        .unwrap()
        .put_value(valid_time, ())
        .unwrap();
    file.add_variable::<f32>("temperature", &["latitude"])
        .unwrap()
        .put_values(values, ..)
        .unwrap();
    file.close().unwrap();
}

fn write_netcdf_part(path: &Path, times: &[i32], name: &str, values: &[f32]) {
    let mut file = netcdf::create(path).unwrap();
    file.add_dimension("time", times.len()).unwrap();
    file.add_dimension("latitude", 2).unwrap();
    file.add_dimension("name_strlen", 3).unwrap();
    file.add_variable::<i32>("time", &["time"])
        .unwrap()
        .put_values(times, ..)
        .unwrap();
    file.add_variable::<f32>("latitude", &["latitude"])
        .unwrap()
        .put_values(&[50.0, 40.0], ..)
        .unwrap();
    let mut temperature = file
        .add_variable::<f32>(name, &["time", "latitude"])
        .unwrap();
    temperature
        .put_attribute("_FillValue", -9999.0_f32)
        .unwrap();
    temperature.put_values(values, ..).unwrap();
    file.add_variable::<NcChar>("origin", &["name_strlen"])
        .unwrap()
        .put_values(
            &[
                NcChar(b'C'.cast_signed()),
                NcChar(b'D'.cast_signed()),
                NcChar(b'S'.cast_signed()),
            ],
            ..,
        )
        .unwrap();
    file.add_variable_with_type("experiment", &[], &NcVariableType::String)
        .unwrap()
        .put_string("reanalysis", ())
        .unwrap();
    file.close().unwrap();
}

#[test]
fn zstd_merges_shared_chunks_and_preserves_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.nc");
    let b = dir.path().join("b.nc");
    let target = dir.path().join("out.nc");
    write_netcdf_part(&a, &[1], "temperature", &[-9999.0, 2.0]);
    write_netcdf_part(&b, &[2], "temperature", &[3.0, 4.0]);
    assemble_blocking(
        &[a, b],
        &target,
        false,
        &CompressionLevel::try_from(22).unwrap().into(),
    )
    .unwrap();
    schema::check_filters(&target).unwrap();
    let file = netcdf::open(target).unwrap();
    let field = file.variable("temperature").unwrap();
    assert_eq!(field.chunking().unwrap(), Some(vec![2, 2]));
    assert_eq!(
        field.get_values::<f32, _>(..).unwrap(),
        [-9999.0, 2.0, 3.0, 4.0]
    );
    assert_eq!(
        field.attribute_value("_FillValue").unwrap().unwrap(),
        AttributeValue::Float(-9999.0)
    );
    assert_eq!(
        file.variable("experiment").unwrap().get_string(()).unwrap(),
        "reanalysis"
    );
}

#[tokio::test]
async fn zstd_round_trips_partial_edge_chunks_and_float_bits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.nc");
    let target = dir.path().join("out.nc");
    let mut file = netcdf::create(&path).unwrap();
    for (name, len) in [("time", 2), ("lat", 513), ("lon", 512)] {
        file.add_dimension(name, len).unwrap();
    }
    let values = (0..2 * 513 * 512)
        .map(|i| f32::from_bits(0x7fc0_0000 + i % 127))
        .collect::<Vec<_>>();
    file.add_variable::<f32>("t", &["time", "lat", "lon"])
        .unwrap()
        .put_values(&values, ..)
        .unwrap();
    file.close().unwrap();
    crate::assembly::compress_netcdf(
        path.clone(),
        target.clone(),
        false,
        CompressionLevel::try_from(3).unwrap(),
    )
    .await
    .unwrap();
    assert!(path.exists());
    assert!(target.metadata().unwrap().len() < 100_000);
    let output = netcdf::open(target).unwrap();
    let field = output.variable("t").unwrap();
    assert_eq!(field.chunking().unwrap(), Some(vec![1, 512, 512]));
    let decoded = field.get_values::<f32, _>(..).unwrap();
    assert!(
        decoded
            .iter()
            .map(|n| n.to_bits())
            .eq(values.into_iter().map(f32::to_bits))
    );
}

#[tokio::test]
async fn compressed_parts_write_at_coordinate_offsets_and_commit_atomically() {
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("combined.nc");
    let mut parts = Vec::new();
    for start in [0_i16, 2] {
        let path = directory.path().join(format!("{start}.nc"));
        let mut file = netcdf::create(&path).unwrap();
        for name in ["time", "lat", "lon"] {
            file.add_dimension(name, 2).unwrap();
        }
        file.add_variable::<i16>("time", &["time"])
            .unwrap()
            .put_values(&[start, start + 1], ..)
            .unwrap();
        let data = (start * 4..start * 4 + 8).collect::<Vec<_>>();
        file.add_variable::<i16>("wind", &["time", "lat", "lon"])
            .unwrap()
            .put_values(&data, ..)
            .unwrap();
        file.close().unwrap();
        parts.push(path);
    }
    let level = CompressionLevel::try_from(1).unwrap();
    std::fs::write(&target, b"previous").unwrap();
    assert!(
        crate::assembly::assemble_with_compression(parts.clone(), target.clone(), false, level)
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"previous");
    assert!(parts.iter().all(|p| p.exists()));
    crate::assembly::assemble_with_compression(parts.clone(), target.clone(), true, level)
        .await
        .unwrap();
    assert!(parts.iter().all(|p| !p.exists()));
    let output = netcdf::open(target).unwrap();
    let data = output
        .variable("wind")
        .unwrap()
        .get_values::<i16, _>(..)
        .unwrap();
    assert!(data.into_iter().eq(0..16));
}

#[test]
fn byte_fields_round_trip_without_reordering() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.nc");
    let target = dir.path().join("output.nc");
    let mut file = netcdf::create(&path).unwrap();
    for (name, len) in [("time", 3), ("lat", 2), ("lon", 4)] {
        file.add_dimension(name, len).unwrap();
    }
    let values = std::array::from_fn::<_, 24, _>(|i| u8::try_from(i).unwrap().wrapping_mul(37));
    file.add_variable::<u8>("mask", &["time", "lat", "lon"])
        .unwrap()
        .put_values(&values, ..)
        .unwrap();
    file.close().unwrap();
    assemble_blocking(
        &[path],
        &target,
        false,
        &CompressionLevel::try_from(3).unwrap().into(),
    )
    .unwrap();
    let result = netcdf::open(target).unwrap();
    let mask = result.variable("mask").unwrap();
    assert_eq!(mask.chunking().unwrap(), Some(vec![1, 2, 4]));
    assert_eq!(mask.get_values::<u8, _>(..).unwrap(), values);
}

fn encoded(level: u8, rule: &str) -> Encoding {
    Encoding::new(level.try_into().unwrap(), vec![rule.parse().unwrap()]).unwrap()
}

#[test]
fn packs_temperature_with_and_without_zstd_and_recodes_existing_integers() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("input.nc");
    let mut file = netcdf::create(&source).unwrap();
    for (name, len) in [("time", 2), ("lat", 1), ("lon", 4)] {
        file.add_dimension(name, len).unwrap();
    }
    file.add_variable::<i32>("time", &["time"])
        .unwrap()
        .put_values(&[1, 2], ..)
        .unwrap();
    let mut field = file
        .add_variable::<f64>("t2m", &["time", "lat", "lon"])
        .unwrap();
    field.put_attribute("units", "K").unwrap();
    field.put_attribute("_FillValue", -9999.0_f64).unwrap();
    field.put_attribute("missing_value", -8888.0_f64).unwrap();
    field
        .put_values(
            &[
                273.15,
                273.164,
                273.134,
                270.,
                f64::NAN,
                -9999.,
                -8888.,
                300.,
            ],
            ..,
        )
        .unwrap();
    file.close().unwrap();
    for level in [0, 3] {
        let target = dir.path().join(format!("packed-{level}.nc"));
        assemble_blocking(
            std::slice::from_ref(&source),
            &target,
            false,
            &encoded(level, "t2m:0.01:273.15"),
        )
        .unwrap();
        let file = netcdf::open(&target).unwrap();
        let field = file.variable("t2m").unwrap();
        assert_eq!(field.vartype(), NcVariableType::Int(IntType::I16));
        assert_eq!(field.fill_value::<i16>().unwrap(), Some(i16::MIN));
        assert_eq!(
            field.get_values::<i16, _>(..).unwrap(),
            [0, 1, -2, -315, i16::MIN, i16::MIN, i16::MIN, 2685]
        );
        for (key, expected) in [
            ("units", AttributeValue::Str("K".into())),
            ("scale_factor", AttributeValue::Double(0.01)),
            ("add_offset", AttributeValue::Double(273.15)),
        ] {
            assert_eq!(field.attribute_value(key).unwrap().unwrap(), expected);
        }
        assert!(field.attribute("missing_value").is_none());
        assert_eq!(
            file.variable("time")
                .unwrap()
                .get_values::<i32, _>(..)
                .unwrap(),
            [1, 2]
        );
        file.close().unwrap();
        let other = dir.path().join(format!("repacked-{level}.nc"));
        assemble_blocking(&[target], &other, false, &encoded(level, "t2m:0.001:0:i32")).unwrap();
        let file = netcdf::open(other).unwrap();
        let field = file.variable("t2m").unwrap();
        assert_eq!(field.vartype(), NcVariableType::Int(IntType::I32));
        assert_eq!(
            field.get_values::<i32, _>(..).unwrap(),
            [
                273_150,
                273_160,
                273_130,
                270_000,
                i32::MIN,
                i32::MIN,
                i32::MIN,
                300_000
            ]
        );
    }
}

#[tokio::test]
async fn failed_packing_preserves_inputs_and_target() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("input.nc");
    let target = dir.path().join("output.nc");
    write_netcdf_part(&input, &[0], "t2m", &[-32768., 10.]);
    std::fs::write(&target, b"previous").unwrap();
    for rule in [
        "t2m:1:0",
        "t2m:0.001:0",
        "unknown:1:0",
        "time:1:0",
        "origin:1:0",
    ] {
        assert!(
            crate::assembly::assemble_with_encoding(
                vec![input.clone()],
                target.clone(),
                true,
                encoded(0, rule)
            )
            .await
            .is_err()
        );
        assert!(input.exists());
        assert_eq!(std::fs::read(&target).unwrap(), b"previous");
    }
}

#[test]
fn packing_checks_overlaps_before_rounding() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("first.nc");
    let b = dir.path().join("second.nc");
    let target = dir.path().join("out.nc");
    write_netcdf_part(&a, &[1], "t2m", &[273.151, 275.]);
    write_netcdf_part(&b, &[1], "t2m", &[273.152, 275.]);
    let error =
        assemble_blocking(&[a, b], &target, false, &encoded(3, "t2m:0.01:273.15")).unwrap_err();
    assert!(error.to_string().contains("conflicting values"));
}

#[test]
fn mixed_integer_widths_preserve_extreme_codes_and_round_half_steps() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("input.nc");
    let mut file = netcdf::create(&source).unwrap();
    for (name, len) in [("time", 2), ("lat", 1), ("lon", 3)] {
        file.add_dimension(name, len).unwrap();
    }
    for (name, limit) in [("a", f64::from(i16::MAX)), ("b", f64::from(i32::MAX))] {
        let mut var = file
            .add_variable::<f64>(name, &["time", "lat", "lon"])
            .unwrap();
        var.put_values(&[-limit, limit, -0.5, 0.5, 0., f64::NAN], ..)
            .unwrap();
    }
    file.close().unwrap();
    for level in [0, 3] {
        let target = dir.path().join(format!("output-{level}.nc"));
        let encoding = Encoding::new(
            level.try_into().unwrap(),
            vec!["a:1:0".parse().unwrap(), "b:1:0:i32".parse().unwrap()],
        )
        .unwrap();
        assemble_blocking(std::slice::from_ref(&source), &target, false, &encoding).unwrap();
        let file = netcdf::open(target).unwrap();
        assert_eq!(
            file.variable("a")
                .unwrap()
                .get_values::<i16, _>(..)
                .unwrap(),
            [-i16::MAX, i16::MAX, -1, 1, 0, i16::MIN]
        );
        assert_eq!(
            file.variable("b")
                .unwrap()
                .get_values::<i32, _>(..)
                .unwrap(),
            [-i32::MAX, i32::MAX, -1, 1, 0, i32::MIN]
        );
    }
}
