use crate::bounds::Bounds;
use crate::packed_r_tree::{PackedRTree, BRANCHING_FACTOR, PAGE_OFFSET_LEN};
use crate::{serialize_into, Result};
use std::io::Write;

#[derive(Default)]
pub struct PackedRTreeWriter {
    sorted_leaf_nodes: Vec<Bounds>,
    /// Where each leaf's page starts within the feature data.
    page_offsets: Vec<u64>,
}

impl PackedRTreeWriter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_leaf(&mut self, leaf: Bounds, page_offset: u64) {
        assert!(
            page_offset < 1 << (PAGE_OFFSET_LEN * 8),
            "page offset must fit in {PAGE_OFFSET_LEN} bytes"
        );
        self.sorted_leaf_nodes.push(leaf);
        self.page_offsets.push(page_offset);
    }

    /// Writes each level, root first.
    pub fn write<W: Write>(self, mut writer: W) -> Result<()> {
        let tree = PackedRTree::new(self.sorted_leaf_nodes.len() as u64);
        let mut levels = vec![self.sorted_leaf_nodes];
        while levels.last().expect("non-empty").len() > 1 {
            let parents = levels
                .last()
                .expect("non-empty")
                .chunks(BRANCHING_FACTOR as usize)
                .map(|children| {
                    let mut parent = Bounds::empty();
                    for child in children {
                        parent.extend(child);
                    }
                    parent
                })
                .collect();
            levels.push(parents);
        }
        if levels[0].is_empty() {
            return Ok(());
        }
        levels.reverse();
        debug_assert_eq!(
            levels
                .iter()
                .map(|level| level.len() as u64)
                .collect::<Vec<_>>(),
            tree.nodes_per_level()
        );

        let mut output = Vec::with_capacity(tree.index_size() as usize);
        let leaves = levels.pop().expect("non-empty");
        for bounds in levels.iter().flatten() {
            serialize_into(&mut output, bounds)?;
        }
        for (bounds, page_offset) in leaves.iter().zip(&self.page_offsets) {
            serialize_into(&mut output, bounds)?;
            output.extend(&page_offset.to_le_bytes()[..PAGE_OFFSET_LEN]);
        }
        debug_assert_eq!(output.len() as u64, tree.index_size());
        writer.write_all(&output)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{deserialize_from, wkt, LngLat};

    #[test]
    fn write_empty() {
        let mut output: Vec<u8> = vec![];
        let tree = PackedRTreeWriter::new();
        tree.write(&mut output).unwrap();

        let expected: Vec<u8> = vec![];
        assert_eq!(output, expected);
    }

    #[test]
    fn write_single() {
        let mut output: Vec<u8> = vec![];
        let mut tree = PackedRTreeWriter::new();
        let leaf = Bounds::from_corners(&LngLat::unscaled(1, 2), &LngLat::unscaled(3, 4));
        tree.push_leaf(leaf, 0x0102);
        tree.write(&mut output).unwrap();

        #[rustfmt::skip]
        let expected: Vec<u8> = vec![
            // Bounding Box
            1, 0, 0, 0, //  1i32 as LE bytes
            2, 0, 0, 0, //  2i32 as LE bytes
            3, 0, 0, 0, //  3i32 as LE bytes
            4, 0, 0, 0, //  4i32 as LE bytes
            // Page offset
            2, 1, 0, 0, 0, 0,
        ];

        assert_eq!(output, expected);
    }

    #[test]
    fn write_multiple_layers() {
        let mut output: Vec<u8> = vec![];
        let mut tree = PackedRTreeWriter::new();

        for offset in 0..17 {
            let bounds = Bounds::from_corners(
                &LngLat::degrees(offset as f64, offset as f64),
                &LngLat::degrees(offset as f64 * 2.0, offset as f64 * 2.0),
            );
            tree.push_leaf(bounds, offset);
        }

        tree.write(&mut output).unwrap();

        let mut reader = output.as_slice();

        // root
        let root: Bounds = deserialize_from(&mut reader).unwrap();
        assert_eq!(root, wkt!(RECT(0 0,32 32)));

        let level_1 = vec![
            deserialize_from::<_, Bounds>(&mut reader).unwrap(),
            deserialize_from::<_, Bounds>(&mut reader).unwrap(),
        ];
        assert_eq!(level_1[0], wkt!(RECT(0 0, 30 30)));
        assert_eq!(level_1[1], wkt!(RECT(16 16, 32 32)));

        let mut level_2 = vec![];
        for _ in 0..17 {
            level_2.push(deserialize_from::<_, Bounds>(&mut reader).unwrap());
            reader = &reader[PAGE_OFFSET_LEN..];
        }

        assert_eq!(level_2[0], wkt!(RECT(0 0, 0 0)));
        assert_eq!(level_2[16], wkt!(RECT(16 16, 32 32)));
    }
}
