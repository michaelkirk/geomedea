use geomedea_geozero::GeomedeaWriter;
use std::io::Write;

/// File layout choices each benchmark is run against.
#[derive(Clone, Copy)]
pub struct Config {
    pub name: &'static str,
    pub is_compressed: bool,
    page_kb: u64,
}

pub const CONFIGS: [Config; 4] = [
    Config {
        name: "16K uncompressed",
        is_compressed: false,
        page_kb: 16,
    },
    Config {
        name: "16K",
        is_compressed: true,
        page_kb: 16,
    },
    Config {
        name: "64K",
        is_compressed: true,
        page_kb: 64,
    },
    Config {
        name: "128K",
        is_compressed: true,
        page_kb: 128,
    },
];

impl Config {
    pub fn writer<W: Write>(&self, output: W) -> GeomedeaWriter<W> {
        let mut writer = GeomedeaWriter::new(output, self.is_compressed).unwrap();
        writer.set_page_size_goal(self.page_kb * 1024);
        writer
    }
}
