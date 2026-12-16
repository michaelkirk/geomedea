mod common;

use common::{Config, CONFIGS};
use criterion::{criterion_group, criterion_main, BatchSize, Criterion};
use geomedea_geozero::geozero::{geojson::GeoJsonReader, GeozeroDatasource};
use std::fs::File;
use std::hint::black_box;
use std::io::BufReader;

fn write(mut geojson: GeoJsonReader<BufReader<File>>, config: &Config) -> Vec<u8> {
    let mut output = vec![];
    let mut writer = config.writer(&mut output);
    geojson.process(&mut writer).unwrap();
    writer.finish().unwrap();
    output
}

fn benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("write");
    for config in &CONFIGS {
        group.bench_function(config.name, |b| {
            b.iter_batched(
                || {
                    let input = BufReader::new(File::open("../test_fixtures/places.json").unwrap());
                    GeoJsonReader(input)
                },
                |geojson| write(black_box(geojson), config),
                BatchSize::LargeInput,
            );
        });
    }
    group.finish();
}

criterion_group!(benches, benchmark);
criterion_main!(benches);
