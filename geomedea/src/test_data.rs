use crate::feature::Properties;
use crate::{wkt, Feature, Geometry, LngLat, Writer};

pub fn small_pages(feature_count: usize, is_compressed: bool) -> Vec<u8> {
    let output = vec![];
    let mut writer = Writer::new(output, is_compressed).unwrap();
    // Use small page size to make sure we're testing multiple pages
    writer.set_page_size_goal(100);

    _points(feature_count, writer)
}

pub fn small_pages_with_dictionary(feature_count: usize) -> Vec<u8> {
    let output = vec![];
    let mut writer = Writer::new(output, true).unwrap();
    writer.set_page_size_goal(1024);
    writer.set_dictionary_size(1024);
    _points(feature_count, writer)
}

pub fn points(feature_count: usize, is_compressed: bool) -> Vec<u8> {
    let output = vec![];
    let writer = Writer::new(output, is_compressed).unwrap();
    _points(feature_count, writer)
}

pub fn _points(feature_count: usize, mut writer: Writer<Vec<u8>>) -> Vec<u8> {
    for feature_idx in 0..feature_count {
        let geometry = Geometry::from(LngLat::degrees(feature_idx as f64, feature_idx as f64));
        let mut properties = Properties::empty();
        properties.insert("name".to_string(), format!("prop-{}", feature_idx).into());
        let feature = Feature::new(geometry, properties);
        writer.add_feature(&feature).unwrap();
    }
    writer.finish().unwrap()
}

/// Points on a grid plus lines crossing it, so loose index bounds produce false positives.
pub fn grid_features() -> Vec<Feature> {
    let mut features = vec![];
    for x in 0..40 {
        for y in 0..40 {
            let geometry = Geometry::from(LngLat::degrees(x as f64 * 0.37, y as f64 * 0.53));
            features.push(named_feature(geometry, format!("point-{x}-{y}")));
        }
    }
    for i in 0..20 {
        let start = LngLat::degrees(i as f64 * 0.7, 0.0);
        let end = LngLat::degrees(i as f64 * 0.3 + 2.0, i as f64 + 1.0);
        let geometry = Geometry::LineString(crate::LineString::new(vec![start, end]));
        features.push(named_feature(geometry, format!("line-{i}")));
    }
    features
}

fn named_feature(geometry: Geometry, name: String) -> Feature {
    let mut properties = Properties::empty();
    properties.insert("name".to_string(), name.into());
    Feature::new(geometry, properties)
}

pub fn write_with_index(features: &[Feature]) -> Vec<u8> {
    let mut writer = Writer::new(vec![], true).unwrap();
    writer.set_page_size_goal(512);
    for feature in features {
        writer.add_feature(feature).unwrap();
    }
    writer.finish().unwrap()
}

pub fn grid_queries() -> Vec<crate::Bounds> {
    vec![
        wkt!(RECT(1.0 1.0,1.5 1.5)),
        wkt!(RECT(3.3 7.1,6.2 9.9)),
        wkt!(RECT(0.37 0.53,0.37 0.53)),
        wkt!(RECT(10 0,20 30)),
        wkt!(RECT(50 50,60 60)),
    ]
}

/// Names of the features within `bounds`, sorted.
pub fn expected_names(features: &[Feature], bounds: &crate::Bounds) -> Vec<String> {
    use crate::geometry::Bounded;
    let mut names: Vec<String> = features
        .iter()
        .filter(|feature| feature.geometry().bounds().intersects(bounds))
        .map(feature_name)
        .collect();
    names.sort();
    names
}

pub fn feature_name(feature: &Feature) -> String {
    match feature.property("name") {
        Some(crate::PropertyValue::String(name)) => name.clone(),
        other => panic!("unexpected name: {other:?}"),
    }
}
