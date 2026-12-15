mod reader;
#[cfg(feature = "writer")]
mod writer;

pub use reader::http::PackedRTreeHttpReader;
pub use reader::PackedRTreeReader;
use std::cell::OnceCell;
#[cfg(feature = "writer")]
pub use writer::PackedRTreeWriter;

use crate::{deserialize_from, Bounds, Result};
use std::cmp::min;
use std::fmt::Debug;
use std::ops::Range;

// TODO: make configurable and store in PackedRTree
const BRANCHING_FACTOR: u64 = 16;

/// Each node stores its bounds as four i32 coordinates.
const BOUNDS_LEN: usize = 16;

/// Each leaf stores where its page starts within the feature data, as a little-endian u48.
const PAGE_OFFSET_LEN: usize = 6;

#[derive(Debug, Clone)]
pub struct PackedRTree {
    num_leaf_nodes: u64,
    node_ranges_by_level: OnceCell<Vec<Range<u64>>>,
}

impl PackedRTree {
    pub(crate) fn new(num_leaf_nodes: u64) -> Self {
        Self {
            num_leaf_nodes,
            node_ranges_by_level: OnceCell::new(),
        }
    }

    pub fn index_size(&self) -> u64 {
        self.node_byte_offset(self.node_count())
    }

    /// Where `node_idx` starts within the index. Leaves are larger than inner nodes.
    fn node_byte_offset(&self, node_idx: u64) -> u64 {
        let leaves_start = self.leaves().start;
        if node_idx <= leaves_start {
            return node_idx * BOUNDS_LEN as u64;
        }
        leaves_start * BOUNDS_LEN as u64
            + (node_idx - leaves_start) * (BOUNDS_LEN + PAGE_OFFSET_LEN) as u64
    }

    /// The bytes of `nodes`, which must all be on one level.
    pub fn byte_range(&self, nodes: Range<u64>) -> Range<u64> {
        self.node_byte_offset(nodes.start)..self.node_byte_offset(nodes.end)
    }

    fn leaves(&self) -> Range<u64> {
        self.node_ranges_by_level().last().cloned().unwrap_or(0..0)
    }

    pub fn is_leaf(&self, node_idx: u64) -> bool {
        self.leaves().contains(&node_idx)
    }

    fn nodes_per_level(&self) -> Vec<u64> {
        if self.num_leaf_nodes == 0 {
            return vec![];
        }

        let mut levels = vec![];
        levels.push(self.num_leaf_nodes);

        let mut level_nodes = self.num_leaf_nodes;
        while level_nodes > 1 {
            let full_parents = level_nodes / BRANCHING_FACTOR;
            if full_parents * BRANCHING_FACTOR == level_nodes {
                level_nodes = full_parents;
            } else {
                level_nodes = full_parents + 1;
            }
            levels.push(level_nodes);
        }
        levels.reverse();
        levels
    }

    /// The size of `node_idx` and every other node on its level.
    pub fn node_size(&self, node_idx: u64) -> usize {
        if self.is_leaf(node_idx) {
            BOUNDS_LEN + PAGE_OFFSET_LEN
        } else {
            BOUNDS_LEN
        }
    }

    pub fn bounds(node_bytes: &[u8]) -> Result<Bounds> {
        deserialize_from(&node_bytes[..BOUNDS_LEN])
    }

    /// Where a leaf's page starts within the feature data.
    pub fn page_offset(leaf_bytes: &[u8]) -> u64 {
        let mut offset = [0u8; 8];
        offset[..PAGE_OFFSET_LEN].copy_from_slice(&leaf_bytes[BOUNDS_LEN..]);
        u64::from_le_bytes(offset)
    }

    pub fn node_count(&self) -> u64 {
        self.nodes_per_level().iter().sum()
    }

    pub fn byte_ranges_by_level(&self) -> Vec<Range<usize>> {
        self.node_ranges_by_level()
            .iter()
            .map(|nodes| {
                let bytes = self.byte_range(nodes.clone());
                bytes.start as usize..bytes.end as usize
            })
            .collect::<Vec<_>>()
    }

    /// PERF: This is a hot one. Cache it?
    /// The range of nodes belonging to each level (in _nodes_, not bytes)
    pub fn node_ranges_by_level(&self) -> &[Range<u64>] {
        self.node_ranges_by_level
            .get_or_init(|| self._node_ranges_by_level())
    }

    pub fn _node_ranges_by_level(&self) -> Vec<Range<u64>> {
        let levels = self.nodes_per_level();
        let mut total_offset = 0;
        let mut offsets = vec![];
        for level_width in levels {
            offsets.push(total_offset..total_offset + level_width);
            total_offset += level_width;
        }
        offsets
    }

    /// Given a node idx, returns the indices of its children
    pub fn children_range(&self, node_idx: u64) -> Option<Range<u64>> {
        let ranges = self.node_ranges_by_level();
        let mut range_iter = ranges.iter();

        let mut parent_position_in_level = None;
        for this_level in &mut range_iter {
            if let Some(position_in_level) = this_level.clone().position(|idx| idx == node_idx) {
                parent_position_in_level = Some(position_in_level as u64);
                break;
            };
        }

        let parent_position_in_level = parent_position_in_level?;
        let child_level = range_iter.next()?;

        let children_start = child_level.start + parent_position_in_level * BRANCHING_FACTOR;

        Some(children_start..min(children_start + BRANCHING_FACTOR, child_level.end))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(num_leaf_nodes: u64) -> PackedRTree {
        PackedRTree::new(num_leaf_nodes)
    }

    #[test]
    fn is_leaf() {
        let tree = tree(257);
        assert!(!tree.is_leaf(0));
        assert!(!tree.is_leaf(19));
        assert!(tree.is_leaf(20));
        assert!(tree.is_leaf(276));
        assert!(!tree.is_leaf(277));
    }

    #[test]
    fn nodes_per_level() {
        assert_eq!(Vec::<u64>::new(), tree(0).nodes_per_level());
        assert_eq!(vec![1], tree(1).nodes_per_level());
        assert_eq!(vec![1, 2], tree(2).nodes_per_level());
        assert_eq!(vec![1, 4], tree(4).nodes_per_level());
        assert_eq!(vec![1, 15], tree(15).nodes_per_level());
        assert_eq!(vec![1, 16], tree(16).nodes_per_level());
        assert_eq!(vec![1, 2, 17], tree(17).nodes_per_level());
        assert_eq!(vec![1, 2, 32], tree(32).nodes_per_level());
        assert_eq!(vec![1, 3, 33], tree(33).nodes_per_level());
        assert_eq!(vec![1, 16, 255], tree(255).nodes_per_level());
        assert_eq!(vec![1, 16, 256], tree(256).nodes_per_level());
        assert_eq!(vec![1, 2, 17, 257], tree(257).nodes_per_level());
    }

    #[test]
    fn byte_ranges_by_level() {
        assert_eq!(vec![(0..22)], tree(1).byte_ranges_by_level());
        assert_eq!(vec![(0..16), (16..82)], tree(3).byte_ranges_by_level());
    }
    #[test]
    fn node_ranges_by_level() {
        assert_eq!(vec![(0..1)], tree(1).node_ranges_by_level());
        assert_eq!(vec![(0..1), (1..3)], tree(2).node_ranges_by_level());
        assert_eq!(vec![(0..1), (1..17)], tree(16).node_ranges_by_level());
        assert_eq!(
            vec![(0..1), (1..3), (3..20)],
            tree(17).node_ranges_by_level()
        );
        assert_eq!(
            vec![(0..1), (1..17), (17..273)],
            tree(256).node_ranges_by_level()
        );
        assert_eq!(
            vec![(0..1), (1..3), (3..20), (20..277)],
            tree(257).node_ranges_by_level()
        );
    }

    #[test]
    fn node_count() {
        assert_eq!(1, tree(1).node_count());
        assert_eq!(2 + 1, tree(2).node_count());
        assert_eq!(16 + 1, tree(16).node_count());
        assert_eq!(256 + 16 + 1, tree(256).node_count());
        assert_eq!(257 + 17 + 2 + 1, tree(257).node_count());
    }

    mod children_range {
        use super::*;

        #[test]
        fn empty() {
            assert_eq!(None, tree(0).children_range(0));
            assert_eq!(None, tree(0).children_range(5));
        }

        #[test]
        fn single_node() {
            assert_eq!(None, tree(1).children_range(0));
        }

        #[test]
        fn two_levels() {
            assert_eq!(Some(1..3), tree(2).children_range(0));
            assert_eq!(Some(1..4), tree(3).children_range(0));
            assert_eq!(None, tree(3).children_range(2));
            assert_eq!(None, tree(3).children_range(5));
        }

        #[test]
        fn three_levels() {
            assert_eq!(Some(1..3), tree(17).children_range(0));
            assert_eq!(Some(3..19), tree(17).children_range(1));
            assert_eq!(Some(19..20), tree(17).children_range(2));
        }
    }
}
