use crate::bounds::Bounds;
use crate::packed_r_tree::PackedRTree;
use crate::Result;
use std::collections::VecDeque;
use std::io::Read;
use std::ops::Range;

pub struct PackedRTreeReader<R> {
    read: R,
    tree: PackedRTree,
    /// How far into the index `read` is.
    byte_position: u64,
}

impl<R: Read> PackedRTreeReader<R> {
    pub(crate) fn new(tree: PackedRTree, read: R) -> Self {
        Self {
            read,
            tree,
            byte_position: 0,
        }
    }

    /// Where the pages of leaves intersecting `bbox` start, in file order.
    pub fn select_bbox(mut self, bbox: &Bounds) -> Result<Vec<u64>> {
        if self.tree.num_leaf_nodes == 0 {
            return Ok(vec![]);
        }

        let mut results = vec![];
        let mut queue = VecDeque::new();
        queue.push_back(0..1);

        while let Some(node_range) = queue.pop_front() {
            let node_size = self.tree.node_size(node_range.start);
            let bytes = self.read_node_range(node_range.clone())?;
            for (node_idx, node_bytes) in node_range.zip(bytes.chunks(node_size)) {
                if !PackedRTree::bounds(node_bytes)?.intersects(bbox) {
                    continue;
                }
                if self.tree.is_leaf(node_idx) {
                    results.push(PackedRTree::page_offset(node_bytes));
                } else if let Some(children) = self.tree.children_range(node_idx) {
                    // TODO: merge
                    queue.push_back(children);
                }
            }
        }

        Ok(results)
    }

    fn read_node_range(&mut self, nodes: Range<u64>) -> Result<Vec<u8>> {
        assert!(!nodes.is_empty());
        let bytes = self.tree.byte_range(nodes);
        assert!(self.byte_position <= bytes.start);

        let skip = bytes.start - self.byte_position;
        std::io::copy(&mut (&mut self.read).take(skip), &mut std::io::sink())?;

        let mut buffer = vec![0u8; (bytes.end - bytes.start) as usize];
        self.read.read_exact(&mut buffer)?;
        self.byte_position = bytes.end;
        Ok(buffer)
    }
}

pub(crate) mod http {
    use crate::io::RangeFetcher;
    use crate::packed_r_tree::PackedRTree;
    use crate::Bounds;
    use crate::Result;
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
        /// Where the last page ends.
        feature_data_len: u64,
        /// Limits index requests in flight, separately from page requests so neither can starve the other.
        requests: Arc<Semaphore>,
        index_starting_byte: u64,
        tree: PackedRTree,
    }

    impl PackedRTreeHttpReader {
        pub(crate) fn new(
            tree: PackedRTree,
            fetcher: RangeFetcher,
            index_starting_offset: u64,
            feature_data_len: u64,
            max_concurrent_requests: usize,
        ) -> Self {
            Self {
                fetcher,
                feature_data_len,
                requests: Arc::new(Semaphore::new(max_concurrent_requests)),
                index_starting_byte: index_starting_offset,
                tree,
            }
        }

        /// The byte ranges, within the feature data, of pages whose leaves intersect `bbox`, as soon as each is found.
        pub fn select_bbox(&self, bbox: &Bounds) -> LocalBoxStream<'static, Result<Range<u64>>> {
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
        ) -> LocalBoxStream<'static, Result<Range<u64>>> {
            async_stream::try_stream! {
                let is_leaf_level = self.tree.is_leaf(nodes.start);
                // A page ends where the next leaf's page starts.
                let fetched = match is_leaf_level {
                    true => nodes.start..(nodes.end + 1).min(self.tree.node_count()),
                    false => nodes.clone(),
                };
                let bytes = self.read_node_range(fetched).await?;
                let node_size = self.tree.node_size(nodes.start);
                let chunks: Vec<&[u8]> = bytes.chunks(node_size).collect();
                let mut child_ranges: Vec<Range<u64>> = vec![];
                for (position, node_idx) in nodes.enumerate() {
                    let node_bytes = chunks[position];
                    if !PackedRTree::bounds(node_bytes)?.intersects(&bbox) {
                        continue;
                    }
                    if is_leaf_level {
                        let page_end = chunks
                            .get(position + 1)
                            .map_or(self.feature_data_len, |next| PackedRTree::page_offset(next));
                        yield PackedRTree::page_offset(node_bytes)..page_end;
                        continue;
                    }
                    let children = self
                        .tree
                        .children_range(node_idx)
                        .expect("non-leaf nodes have children");
                    let merge_threshold =
                        MERGE_THRESHOLD_BYTES / self.tree.node_size(children.start) as u64;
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
                for await page in futures_util::stream::select_all(subtrees) {
                    yield page?;
                }
            }
            .boxed_local()
        }

        async fn read_node_range(&self, node_range: Range<u64>) -> Result<bytes::Bytes> {
            let bytes = self.tree.byte_range(node_range);
            let range =
                self.index_starting_byte + bytes.start..self.index_starting_byte + bytes.end;
            if self.fetcher.is_prefetched(&range) {
                return self.fetcher.fetch(range).await;
            }
            let _permit = self.requests.acquire().await;
            self.fetcher.fetch(range).await
        }
    }

    #[cfg(test)]
    mod tests {
        use super::super::tests::{example_index, PAGE_LEN};
        use crate::io::RangeFetcher;
        use crate::packed_r_tree::{PackedRTree, PackedRTreeHttpReader};
        use crate::{wkt, Bounds};
        use bytes::Bytes;
        use futures_util::TryStreamExt;
        use streaming_http_range_client::HttpClient;

        async fn search(index_bytes: &[u8], bbox: Bounds) -> Vec<std::ops::Range<u64>> {
            let mut http_client = HttpClient::test_client(index_bytes);
            // avoid some dumb precondition of HttpClient
            http_client.set_range(0..1).await.unwrap();
            let fetcher = RangeFetcher::new(http_client, Bytes::new());
            let reader =
                PackedRTreeHttpReader::new(PackedRTree::new(4), fetcher, 0, 4 * PAGE_LEN, 8);
            let mut pages: Vec<_> = reader.select_bbox(&bbox).try_collect().await.unwrap();
            pages.sort_by_key(|page| page.start);
            pages
        }

        #[tokio::test]
        async fn http_search() {
            let index_bytes = example_index();
            let pages = search(&index_bytes, wkt!(RECT(0.5 0.5,0.75 0.75))).await;
            assert_eq!(pages, vec![0..PAGE_LEN]);
            let pages = search(&index_bytes, wkt!(RECT(1.5 1.5,2.0 2.0))).await;
            assert_eq!(
                pages,
                vec![PAGE_LEN..2 * PAGE_LEN, 2 * PAGE_LEN..3 * PAGE_LEN]
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::Bounded;
    use crate::packed_r_tree::PackedRTreeWriter;
    use crate::wkt;

    /// Each test leaf's page is this long.
    pub(crate) const PAGE_LEN: u64 = 100;

    fn write_index(leaves: &[Bounds]) -> Vec<u8> {
        let mut writer = PackedRTreeWriter::new();
        for (position, leaf) in leaves.iter().enumerate() {
            writer.push_leaf(leaf.clone(), position as u64 * PAGE_LEN);
        }
        let mut output = vec![];
        writer.write(&mut output).unwrap();
        output
    }

    pub(crate) fn example_index() -> Vec<u8> {
        write_index(&[
            wkt!(RECT(0 0,1 1)),
            wkt!(RECT(1 1,2 2)),
            wkt!(RECT(2 2,3 3)),
            wkt!(RECT(3 3,4 4)),
        ])
    }

    #[test]
    fn search() {
        let index_bytes = example_index();
        let search = |bbox: Bounds| {
            PackedRTreeReader::new(PackedRTree::new(4), index_bytes.as_slice())
                .select_bbox(&bbox)
                .unwrap()
        };
        assert_eq!(search(wkt!(RECT(0.5 0.5,0.75 0.75))), vec![0]);
        assert_eq!(
            search(wkt!(RECT(1.5 1.5,2.0 2.0))),
            vec![PAGE_LEN, 2 * PAGE_LEN]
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

        let leaves = [
            a.bounds(),
            b.bounds(),
            too_far_west.bounds(),
            too_far_east.bounds(),
        ];
        let index_bytes = write_index(&leaves);

        // Search
        let leaves = PackedRTreeReader::new(PackedRTree::new(4), index_bytes.as_slice())
            .select_bbox(&wkt!(RECT(179 49,-179 51)))
            .unwrap();

        assert_eq!(leaves, vec![0, PAGE_LEN]);
    }
}
