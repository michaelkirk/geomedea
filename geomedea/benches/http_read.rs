mod common;

use common::CONFIGS;
use criterion::{criterion_group, criterion_main, Criterion};
use futures_util::StreamExt;
pub use geomedea::{Bounds, HttpReader, LngLat};
use geomedea_geozero::geozero::geojson::GeoJsonLineReader;
use geomedea_geozero::geozero::GeozeroDatasource;
use geomedea_geozero::{GeomedeaReader, GeomedeaWriter};
use std::fs::File;
use std::hint::black_box;
use std::io::{BufReader, BufWriter};
use std::path::Path;
use std::time::Duration;
use yocalhost::ThrottledServer;

const PORT: u16 = 6868;
/// Created by `bin/fetch-bench-data`.
const OSM_INPUT: &str = "../bench_data/seattle.geojsonseq";

async fn select_all(url: &str) {
    let mut reader = HttpReader::open(url).await.unwrap();
    let mut features = reader.select_all().await.unwrap();
    let mut count = 0;
    while let Some(feature) = features.next().await.transpose().unwrap() {
        black_box(feature);
        count += 1;
    }
    assert_eq!(count, 3221);
}

/// A bbox query and how many features it should return.
struct Query {
    name: &'static str,
    bounds: Bounds,
    expected_count: usize,
}

impl Query {
    fn new(name: &'static str, min: (f64, f64), max: (f64, f64)) -> Self {
        Self {
            name,
            bounds: Bounds::from_corners(
                &LngLat::degrees(min.0, min.1),
                &LngLat::degrees(max.0, max.1),
            ),
            expected_count: 0,
        }
    }

    fn counting_matches_in(mut self, path: &Path) -> Self {
        let reader = geomedea::Reader::new(BufReader::new(File::open(path).unwrap())).unwrap();
        let mut features = reader.select_bbox(&self.bounds).unwrap();
        while features.try_next().unwrap().is_some() {
            self.expected_count += 1;
        }
        self
    }

    async fn select_bbox(&self, url: &str) {
        let mut reader = HttpReader::open(url).await.unwrap();
        let mut features = reader.select_bbox(&self.bounds).await.unwrap();
        let mut count = 0;
        while let Some(feature) = features.next().await.transpose().unwrap() {
            black_box(feature);
            count += 1;
        }
        assert_eq!(count, self.expected_count);
    }
}

/// Rewrites `input` once per config into `web_root`, returning each file's URL.
fn serve_per_config(input: &Path, dataset: &str, web_root: &Path) -> Vec<String> {
    CONFIGS
        .iter()
        .map(|config| {
            let file_name = format!(
                "{dataset}-{}.geomedea",
                config.name.replace([' ', '+'], "_")
            );
            let input = BufReader::new(File::open(input).unwrap());
            let output = File::create(web_root.join(&file_name)).unwrap();
            let mut writer = config.writer(output);
            GeomedeaReader::new(input)
                .unwrap()
                .select_all()
                .unwrap()
                .process(&mut writer)
                .unwrap();
            writer.finish().unwrap();
            format!("http://localhost:{PORT}/{file_name}")
        })
        .collect()
}

/// Converts the OSM extract to an uncompressed geomedea file, if it's been fetched.
fn stage_osm(web_root: &Path) -> Option<std::path::PathBuf> {
    if !Path::new(OSM_INPUT).exists() {
        eprintln!("Skipping OSM benches: run bin/fetch-bench-data to create {OSM_INPUT}");
        return None;
    }
    let staged = web_root.join("osm-staged.geomedea");
    let mut writer =
        GeomedeaWriter::new(BufWriter::new(File::create(&staged).unwrap()), false).unwrap();
    GeoJsonLineReader::new(BufReader::new(File::open(OSM_INPUT).unwrap()))
        .process(&mut writer)
        .unwrap();
    writer.finish().unwrap();
    Some(staged)
}

fn bench_select_bbox(c: &mut Criterion, group_name: &str, query: &Query, urls: &[String]) {
    let mut group = c.benchmark_group(group_name);
    for (config, url) in CONFIGS.iter().zip(urls) {
        group.bench_function(config.name, |b| {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            b.to_async(runtime).iter(|| query.select_bbox(url))
        });
    }
    group.finish();
}

fn benchmark(c: &mut Criterion) {
    env_logger::builder().format_timestamp_millis().init();

    let web_root = tempfile::tempdir().unwrap();
    let counties = Path::new("../test_fixtures/USCounties-compressed.geomedea");
    let county_urls = serve_per_config(counties, "counties", web_root.path());
    let osm = stage_osm(web_root.path()).map(|staged| {
        let urls = serve_per_config(&staged, "osm", web_root.path());
        // Capitol Hill, Seattle.
        let queries = [
            Query::new("block", (-122.3215, 47.6145), (-122.3195, 47.6160)),
            Query::new("neighborhood", (-122.325, 47.615), (-122.315, 47.625)),
        ]
        .map(|query| query.counting_matches_in(&staged));
        (urls, queries)
    });

    let server = ThrottledServer::new(
        PORT,
        Duration::from_millis(100),
        50_000_000 / 8,
        web_root.path(),
    );
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.spawn(async move {
        server.serve().await;
    });

    let mut group = c.benchmark_group("HTTP select_all");
    for (config, url) in CONFIGS.iter().zip(&county_urls) {
        group.bench_function(config.name, |b| {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            b.to_async(runtime).iter(|| select_all(url))
        });
    }
    group.finish();

    let county_query =
        Query::new("strip", (-86.0, 10.0), (-85.0, 40.0)).counting_matches_in(counties);
    assert_eq!(county_query.expected_count, 140);
    bench_select_bbox(c, "HTTP select_bbox", &county_query, &county_urls);

    if let Some((urls, queries)) = &osm {
        for query in queries {
            let group_name = format!(
                "HTTP OSM select_bbox {} ({} features)",
                query.name, query.expected_count
            );
            bench_select_bbox(c, &group_name, query, urls);
        }
    }
}

criterion_group!(name=benches; config=Criterion::default().sample_size(10); targets=benchmark);

criterion_main!(benches);
