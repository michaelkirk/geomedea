mod common;

use common::{Config, CONFIGS};
use criterion::{criterion_group, criterion_main, Criterion};
pub use geomedea::{Bounds, LngLat, Reader};
use geomedea_geozero::geozero::{geojson::GeoJsonReader, GeozeroDatasource};
use std::fs::File;
use std::hint::black_box;
use std::io::BufReader;

fn write(config: &Config) -> Vec<u8> {
    let input = BufReader::new(File::open("../test_fixtures/places.json").unwrap());
    let mut output = vec![];
    let mut writer = config.writer(&mut output);
    GeoJsonReader(input).process(&mut writer).unwrap();
    writer.finish().unwrap();
    output
}

fn select_all(bytes: &[u8]) {
    let reader = Reader::new(bytes).unwrap();
    let mut features = reader.select_all().unwrap();
    let mut count = 0;
    while let Some(feature) = features.try_next().unwrap() {
        black_box(feature);
        count += 1;
    }
    assert_eq!(count, 1249);
}

fn select_bbox(bytes: &[u8]) {
    let reader = Reader::new(bytes).unwrap();
    let mut features = reader
        .select_bbox(&Bounds::from_corners(
            &LngLat::degrees(90.0, 40.0),
            &LngLat::degrees(100.0, 50.0),
        ))
        .unwrap();
    let mut count = 0;
    while let Some(_feature) = features.try_next().unwrap() {
        black_box(_feature);
        count += 1;
    }
    assert_eq!(count, 3);
}

fn benchmark(c: &mut Criterion) {
    let files: Vec<(Config, Vec<u8>)> = CONFIGS
        .iter()
        .map(|config| (*config, write(config)))
        .collect();

    let mut group = c.benchmark_group("Local file select_all");
    for (config, bytes) in &files {
        group.bench_function(config.name, |b| b.iter(|| select_all(bytes)));
    }
    group.finish();

    let mut group = c.benchmark_group("Local file select_bbox");
    for (config, bytes) in &files {
        group.bench_function(config.name, |b| b.iter(|| select_bbox(bytes)));
    }
    group.finish();
}

criterion_group!(benches, benchmark);
criterion_main!(benches);
