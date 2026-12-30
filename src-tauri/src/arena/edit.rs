//! Changes to a finished tree. Nodes are only ever appended or flagged as removed, so ids that the
//! UI already holds stay valid. Callers run `finalize_aggregation` once after a set of edits.

use std::collections::VecDeque;

use rayon::slice::ParallelSliceMut;

use super::{
    FlatTreeArena, PreparedChildBatch, NODE_FLAG_HARDLINK_DUP, NODE_FLAG_REMOVED, NO_NODE,
};
use crate::error::ScanError;

impl FlatTreeArena {
    pub fn is_removed(&self, id: u32) -> bool {
        self.node(id)
            .is_none_or(|n| n.flags & NODE_FLAG_REMOVED != 0)
    }

    /// Exact UTF-16 name, including unpaired surrogates.
    pub fn wide_name(&self, id: u32) -> Vec<u16> {
        if let Some(&(offset, len)) = self.lossy_wide_index.get(&id) {
            let start = offset as usize;
            if let Some(name) = self.lossy_wide_pool.get(start..start + usize::from(len)) {
                return name.to_vec();
            }
        }
        self.node_name(id).encode_utf16().collect()
    }

    fn mark_removed(&mut self, id: u32) {
        let mut pending = vec![id];
        while let Some(current) = pending.pop() {
            pending.extend(self.children_ids(current));
            let node = &mut self.nodes[current as usize];
            node.flags |= NODE_FLAG_REMOVED;
            node.first_child = NO_NODE;
            self.removed_count += 1;
        }
    }

    /// Takes a file or folder (with everything in it) out of the tree. The root cannot be removed.
    pub fn remove_subtree(&mut self, id: u32) {
        if id == 0 || self.is_removed(id) {
            return;
        }
        let (parent, next) = {
            let node = &self.nodes[id as usize];
            (node.parent, node.next_sibling)
        };
        let mut previous = None;
        let mut current = self.nodes[parent as usize].first_child;
        while current != NO_NODE && current != id {
            previous = Some(current);
            current = self.nodes[current as usize].next_sibling;
        }
        match previous {
            Some(p) => self.nodes[p as usize].next_sibling = next,
            None => self.nodes[parent as usize].first_child = next,
        }
        self.mark_removed(id);
        self.nodes[id as usize].next_sibling = NO_NODE;
    }

    pub fn remove_children(&mut self, id: u32) {
        for child in self.children_ids(id) {
            self.mark_removed(child);
        }
        self.nodes[id as usize].first_child = NO_NODE;
    }

    /// Copies everything below `other`'s root to below `parent`.
    pub fn graft_children(&mut self, parent: u32, other: &FlatTreeArena) -> Result<(), ScanError> {
        let mut queue = VecDeque::from([(0u32, parent)]);
        let mut batch = PreparedChildBatch::with_capacity(64);
        while let Some((from, to)) = queue.pop_front() {
            let children = other.children_ids(from);
            batch.clear();
            for &child in &children {
                let n = &other.nodes[child as usize];
                batch.push_entry(&other.wide_name(child), n.logical, n.allocated, n.mtime, n.flags)?;
            }
            let base = self.append_prepared_batch(to, &batch)?;
            for (i, &child) in children.iter().enumerate() {
                if other.nodes[child as usize].is_dir() {
                    queue.push_back((child, base + i as u32));
                }
            }
        }
        Ok(())
    }

    /// Charges each hard-linked file to the link whose path sorts first. The scanners meet links in
    /// a different order on every run, which would otherwise move gigabytes between System32 and
    /// WinSxS from one scan to the next. `links` holds (file id, node) for files.
    pub fn canonicalize_hard_links(&mut self, mut links: Vec<(u128, u32)>) {
        links.par_sort_unstable();
        for group in links.chunk_by(|a, b| a.0 == b.0) {
            if group.len() < 2 {
                continue;
            }
            let allocated = group
                .iter()
                .map(|&(_, id)| self.nodes[id as usize].allocated)
                .max()
                .unwrap_or(0);
            let owner = group
                .iter()
                .map(|&(_, id)| id)
                .min_by_key(|&id| self.full_path(id));
            for &(_, id) in group {
                let node = &mut self.nodes[id as usize];
                if Some(id) == owner {
                    node.allocated = allocated;
                    node.flags &= !NODE_FLAG_HARDLINK_DUP;
                } else {
                    node.allocated = 0;
                    node.flags |= NODE_FLAG_HARDLINK_DUP;
                }
            }
        }
    }
}
