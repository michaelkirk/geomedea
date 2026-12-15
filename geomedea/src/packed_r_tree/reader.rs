use crate::bounds::Bounds;
use crate::packed_r_tree::{Node, PackedRTree};
use crate::FeatureLocation;
use crate::{deserialize_from, Result};
use std::collections::VecDeque;
use std::io::Read;
use std::ops::Range;

pub struct PackedRTreeReader<R> {
    read: R,
    tree: PackedRTree,
    node_position: u64,
}

impl<R: Read> PackedRTreeReader<R> {
    pub(crate) fn new(num_leaf_nodes: u64, read: R) -> Self {
        let tree = PackedRTree::new(num_leaf_nodes);
        Self {
            read,
            tree,
            node_position: 0,
        }
    }

    pub fn select_bbox(mut self, bbox: &Bounds) -> Result<Vec<FeatureLocation>> {
        if self.tree.num_leaf_nodes == 0 {
            return Ok(vec![]);
        }

        let mut results = vec![];
        let mut queue = VecDeque::new();
        queue.push_back(0..1);

        while let Some(node_range) = queue.pop_front() {
            for (node_idx, node) in self.read_node_range(node_range)? {
                if !node.bounds.intersects(bbox) {
                    continue;
                }
                if self.tree.is_leaf_node(node_idx) {
                    results.push(node.offset);
                } else if let Some(children) = self.tree.children_range(node_idx) {
                    // TODO: merge
                    queue.push_back(children);
                }
            }
        }

        Ok(results)
    }

    fn read_node_range(&mut self, nodes: Range<u64>) -> Result<Vec<(u64, Node)>> {
        assert!(self.node_position <= nodes.start);
        assert!(!nodes.is_empty());

        while self.node_position < nodes.start {
            let _: Node = deserialize_from(&mut self.read)?;
            self.node_position += 1;
        }

        assert!(nodes.end > nodes.start);
        let len = (nodes.end - nodes.start) as usize;
        let mut results = Vec::with_capacity(len);
        for node_idx in nodes.clone() {
            let node = deserialize_from(&mut self.read)?;
            self.node_position += 1;
            results.push((node_idx, node));
        }

        assert_eq!(self.node_position, nodes.end);
        Ok(results)
    }
}

pub(crate) mod http {
    use crate::io::RangeFetcher;
    use crate::packed_r_tree::{Node, PackedRTree};
    use crate::FeatureLocation;
    use crate::Result;
    use crate::{deserialize_from, Bounds};
    use async_lock::Semaphore;
    use futures_util::stream::LocalBoxStream;
    use futures_util::StreamExt;
    use std::ops::Range;
    use std::sync::Arc;

    /// How far apart sibling node ranges may be and still be fetched with one request.
    const MERGE_THRESHOLD_BYTES: u64 = 16_000;

    /// Searches an index over HTTP, fetching sibling branches concurrently.
    #[derive(Debug, Clone)]
    pub struct PackedRTreeHttpReader {
        fetcher: RangeFetcher,
        /// Limits index requests in flight.
        requests: Arc<Semaphore>,
        index_starting_byte: u64,
        tree: PackedRTree,
    }

    impl PackedRTreeHttpReader {
        pub(crate) fn new(
            feature_count: u64,
            fetcher: RangeFetcher,
            index_starting_offset: u64,
            max_concurrent_requests: usize,
        ) -> Self {
            Self {
                fetcher,
                requests: Arc::new(Semaphore::new(max_concurrent_requests)),
                index_starting_byte: index_starting_offset,
                tree: PackedRTree::new(feature_count),
            }
        }

        /// Locations of features whose bounds intersect `bbox`, as soon as each is found.
        pub fn select_bbox(
            &self,
            bbox: &Bounds,
        ) -> LocalBoxStream<'static, Result<FeatureLocation>> {
            trace!("select_bbox {bbox:?}");
            if self.tree.num_leaf_nodes == 0 {
                return futures_util::stream::empty().boxed_local();
            }
            self.clone().subtree_leaves(0..1, bbox.clone())
        }

        /// Leaves under `nodes` intersecting `bbox`.
        fn subtree_leaves(
            self,
            nodes: Range<u64>,
            bbox: Bounds,
        ) -> LocalBoxStream<'static, Result<FeatureLocation>> {
            async_stream::try_stream! {
                let mut child_ranges: Vec<Range<u64>> = vec![];
                for (node, node_idx) in self.read_node_range(nodes.clone()).await?.into_iter().zip(nodes) {
                    if !node.bounds.intersects(&bbox) {
                        continue;
                    }
                    if self.tree.is_leaf_node(node_idx) {
                        yield node.offset;
                        continue;
                    }
                    let children = self
                        .tree
                        .children_range(node_idx)
                        .expect("non-leaf nodes have children");
                    let merge_threshold = MERGE_THRESHOLD_BYTES / Node::serialized_size() as u64;
                    match child_ranges.last_mut() {
                        Some(range) if children.start <= range.end + merge_threshold => {
                            range.end = children.end;
                        }
                        _ => child_ranges.push(children),
                    }
                }
                let subtrees = child_ranges
                    .into_iter()
                    .map(|range| self.clone().subtree_leaves(range, bbox.clone()));
                for await location in futures_util::stream::select_all(subtrees) {
                    yield location?;
                }
            }
            .boxed_local()
        }

        async fn read_node_range(&self, node_range: Range<u64>) -> Result<Vec<Node>> {
            let node_size = Node::serialized_size() as u64;
            let range = self.index_starting_byte + node_range.start * node_size
                ..self.index_starting_byte + node_range.end * node_size;
            let bytes = match self.fetcher.is_prefetched(&range) {
                true => self.fetcher.fetch(range).await?,
                false => {
                    let _permit = self.requests.acquire().await;
                    self.fetcher.fetch(range).await?
                }
            };
            bytes
                .chunks(node_size as usize)
                .map(deserialize_from)
                .collect()
        }
    }

    #[cfg(test)]
    mod tests {
        use super::super::tests::example_index;
        use crate::io::RangeFetcher;
        use crate::packed_r_tree::PackedRTreeHttpReader;
        use crate::{wkt, Bounds, FeatureLocation};
        use bytes::Bytes;
        use futures_util::TryStreamExt;
        use streaming_http_range_client::HttpClient;

        async fn search(index_bytes: &[u8], bbox: Bounds) -> Vec<FeatureLocation> {
            let mut http_client = HttpClient::test_client(index_bytes);
            // avoid some dumb precondition of HttpClient
            http_client.set_range(0..1).await.unwrap();
            let fetcher = RangeFetcher::new(http_client, Bytes::new());
            let reader = PackedRTreeHttpReader::new(4, fetcher, 0, 8);
            let mut locations: Vec<FeatureLocation> =
                reader.select_bbox(&bbox).try_collect().await.unwrap();
            locations
                .sort_by_key(|location| (location.page_starting_offset, location.feature_offset));
            locations
        }

        #[tokio::test]
        async fn http_search() {
            let index_bytes = example_index();
            assert_eq!(
                search(&index_bytes, wkt!(RECT(0.5 0.5,0.75 0.75))).await,
                vec![FeatureLocation {
                    page_starting_offset: 0,
                    feature_offset: 0
                }]
            );
            assert_eq!(
                search(&index_bytes, wkt!(RECT(1.5 1.5,2.0 2.0))).await,
                vec![
                    FeatureLocation {
                        page_starting_offset: 0,
                        feature_offset: 1
                    },
                    FeatureLocation {
                        page_starting_offset: 10,
                        feature_offset: 0
                    }
                ]
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::Bounded;
    use crate::packed_r_tree::{Node, PackedRTreeWriter};
    use crate::{wkt, FeatureLocation};

    pub(crate) fn example_index() -> Vec<u8> {
        let mut writer = PackedRTreeWriter::new(4).unwrap();
        writer
            .push_leaf(Node {
                bounds: wkt!(RECT(0 0,1 1)),
                offset: FeatureLocation {
                    page_starting_offset: 0,
                    feature_offset: 0,
                },
            })
            .unwrap();
        writer
            .push_leaf(Node {
                bounds: wkt!(RECT(1 1,2 2)),
                offset: FeatureLocation {
                    page_starting_offset: 0,
                    feature_offset: 1,
                },
            })
            .unwrap();
        writer
            .push_leaf(Node {
                bounds: wkt!(RECT(2 2,3 3)),
                offset: FeatureLocation {
                    page_starting_offset: 10,
                    feature_offset: 0,
                },
            })
            .unwrap();
        writer
            .push_leaf(Node {
                bounds: wkt!(RECT(3 3,4 4)),
                offset: FeatureLocation {
                    page_starting_offset: 10,
                    feature_offset: 1,
                },
            })
            .unwrap();
        let mut output = vec![];
        writer.write(&mut output).unwrap();
        output
    }

    #[test]
    fn search() {
        let index_bytes = example_index();

        // Search
        let reader = PackedRTreeReader::new(4, index_bytes.as_slice());
        let locations = reader.select_bbox(&wkt!(RECT(0.5 0.5,0.75 0.75))).unwrap();
        assert_eq!(
            locations,
            vec![FeatureLocation {
                page_starting_offset: 0,
                feature_offset: 0
            }]
        );

        let reader = PackedRTreeReader::new(4, index_bytes.as_slice());
        let locations = reader.select_bbox(&wkt!(RECT(1.5 1.5,2.0 2.0))).unwrap();
        assert_eq!(
            locations,
            vec![
                FeatureLocation {
                    page_starting_offset: 0,
                    feature_offset: 1
                },
                FeatureLocation {
                    page_starting_offset: 10,
                    feature_offset: 0
                }
            ]
        );
    }

    // not currently implemented - I'm not sure if we should.
    #[ignore]
    #[test]
    fn span_idl() {
        let a = wkt!(POINT(179.0 50));
        let b = wkt!(POINT(-179.0 50));
        let too_far_west = wkt!(POINT(170.0 50));
        let too_far_east = wkt!(POINT(-170.0 50));

        let mut writer = PackedRTreeWriter::new(4).unwrap();

        writer
            .push_leaf(Node {
                bounds: a.bounds(),
                offset: FeatureLocation {
                    page_starting_offset: 0,
                    feature_offset: 0,
                },
            })
            .unwrap();
        writer
            .push_leaf(Node {
                bounds: b.bounds(),
                offset: FeatureLocation {
                    page_starting_offset: 10,
                    feature_offset: 0,
                },
            })
            .unwrap();
        writer
            .push_leaf(Node {
                bounds: too_far_west.bounds(),
                offset: FeatureLocation {
                    page_starting_offset: 20,
                    feature_offset: 0,
                },
            })
            .unwrap();
        writer
            .push_leaf(Node {
                bounds: too_far_east.bounds(),
                offset: FeatureLocation {
                    page_starting_offset: 30,
                    feature_offset: 0,
                },
            })
            .unwrap();

        let mut output = vec![];
        writer.write(&mut output).unwrap();

        // Search
        let reader = PackedRTreeReader::new(4, output.as_slice());
        let locations: Vec<_> = reader
            .select_bbox(&wkt!(RECT(179 49,-179 51)))
            .unwrap()
            .iter()
            .map(|l| l.page_starting_offset)
            .collect();

        assert_eq!(locations, vec![0, 10]);
    }
}
