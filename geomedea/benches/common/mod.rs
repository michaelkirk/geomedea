use geomedea_geozero::GeomedeaWriter;
use std::io::Write;

/// File layout choices each benchmark is run against.
#[derive(Clone, Copy)]
pub struct Config {
    pub name: &'static str,
    pub is_compressed: bool,
    page_kb: u64,
    dictionary_kb: usize,
}

pub const CONFIGS: [Config; 5] = [
    Config {
        name: "16K uncompressed",
        is_compressed: false,
        page_kb: 16,
        dictionary_kb: 0,
    },
    Config {
        name: "16K",
        is_compressed: true,
        page_kb: 16,
        dictionary_kb: 0,
    },
    Config {
        name: "16K +32K dict",
        is_compressed: true,
        page_kb: 16,
        dictionary_kb: 32,
    },
    Config {
        name: "64K",
        is_compressed: true,
        page_kb: 64,
        dictionary_kb: 0,
    },
    Config {
        name: "128K",
        is_compressed: true,
        page_kb: 128,
        dictionary_kb: 0,
    },
];

impl Config {
    pub fn writer<W: Write>(&self, output: W) -> GeomedeaWriter<W> {
        let mut writer = GeomedeaWriter::new(output, self.is_compressed).unwrap();
        writer.set_page_size_goal(self.page_kb * 1024);
        if self.dictionary_kb > 0 {
            writer.set_dictionary_size(self.dictionary_kb * 1024);
        }
        writer
    }
}
