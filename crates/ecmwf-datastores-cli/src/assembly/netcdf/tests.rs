use crate::assembly::assemble_blocking;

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
        let result = assemble_blocking(&parts, &target, false);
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

    assemble_blocking(&[first, second], &target, false).unwrap();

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

    assemble_blocking(&[first, second], &target, false).unwrap();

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

    let error = assemble_blocking(&[first.clone(), second.clone()], &target, false).unwrap_err();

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
