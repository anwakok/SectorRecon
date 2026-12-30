//! Instant name search: SIMD byte scan over the arena's contiguous string pool.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::ops::Range;
use std::time::Instant;

use memchr::memchr2;
use rayon::prelude::*;
use serde::Serialize;

use super::rows::{located_row, LocatedRow};
use crate::arena::{FlatTreeArena, NODE_FLAG_REMOVED};

pub const MAX_HITS: usize = 1_000;
const NODES_PER_CHUNK: usize = 32 * 1024;
const HISTOGRAM_SAMPLE_BYTES: usize = 128 * 1024;

#[derive(Clone, Debug, Serialize)]
pub struct SearchResult {
    pub total: u64,
    pub elapsed_us: u64,
    /// The largest matches first, at most the requested limit.
    pub hits: Vec<LocatedRow>,
}

struct Needle {
    /// ASCII letters are lowered; other bytes (Thai, accented letters) match exactly.
    bytes: Vec<u8>,
    /// Offset of the needle byte that is rarest in this drive's names.
    probe: usize,
    /// `*.ext`: match files whose name ends with the needle.
    suffix_only: bool,
}

impl Needle {
    fn new(query: &str, pool: &[u8]) -> Option<Self> {
        let query = query.trim();
        let (text, suffix_only) = match query.strip_prefix('*') {
            Some(rest) if rest.starts_with('.') && rest.len() > 1 => (rest, true),
            _ => (query, false),
        };
        if text.is_empty() {
            return None;
        }
        let bytes = text.as_bytes().to_ascii_lowercase();

        let mut histogram = [0u32; 256];
        for b in &pool[..pool.len().min(HISTOGRAM_SAMPLE_BYTES)] {
            histogram[usize::from(b.to_ascii_lowercase())] += 1;
        }
        let probe = (0..bytes.len()).min_by_key(|&i| histogram[usize::from(bytes[i])])?;
        Some(Self {
            bytes,
            probe,
            suffix_only,
        })
    }

    fn matches(&self, window: &[u8]) -> bool {
        window
            .iter()
            .zip(&self.bytes)
            .all(|(a, b)| a.to_ascii_lowercase() == *b)
    }
}

/// Min-heap of the best (allocated, logical, id) seen so far.
type Best = BinaryHeap<Reverse<(u64, u64, u32)>>;

fn keep(best: &mut Best, entry: (u64, u64, u32), limit: usize) {
    if best.len() < limit {
        best.push(Reverse(entry));
    } else if best.peek().is_some_and(|Reverse(min)| entry > *min) {
        best.pop();
        best.push(Reverse(entry));
    }
}

/// Names sit in the pool in node order, so a node range maps to one contiguous byte range.
fn search_chunk(
    arena: &FlatTreeArena,
    range: Range<usize>,
    needle: &Needle,
    limit: usize,
) -> (u64, Best) {
    let mut total = 0u64;
    let mut best = Best::new();
    let nodes = &arena.nodes[range.clone()];
    let name_end = |i: usize| nodes[i].name_offset as usize + usize::from(nodes[i].name_len);
    let (Some(first), Some(last)) = (nodes.first(), nodes.len().checked_sub(1)) else {
        return (total, best);
    };
    let base = first.name_offset as usize;
    let Some(hay) = arena.string_pool.get(base..name_end(last)) else {
        return (total, best);
    };

    let lower = needle.bytes[needle.probe];
    let upper = lower.to_ascii_uppercase();
    let len = needle.bytes.len();
    let mut node = 0usize;
    let mut pos = needle.probe;
    while let Some(found) = hay.get(pos..).and_then(|rest| memchr2(lower, upper, rest)) {
        let at = pos + found;
        pos = at + 1;
        let start = at - needle.probe;
        let Some(window) = hay.get(start..start + len) else {
            break;
        };
        if !needle.matches(window) {
            continue;
        }
        let begin = base + start;
        node += nodes[node..]
            .partition_point(|n| n.name_offset as usize + usize::from(n.name_len) <= begin);
        let end = name_end(node);
        let n = &nodes[node];
        // The bytes may straddle two neighbouring names.
        if begin + len > end || (needle.suffix_only && (begin + len != end || n.is_dir())) {
            continue;
        }
        if n.flags & NODE_FLAG_REMOVED == 0 {
            total += 1;
            let id = (range.start + node) as u32;
            keep(&mut best, (n.allocated, n.logical, id), limit);
        }
        pos = end - base + needle.probe;
    }
    (total, best)
}

/// Case-insensitive (ASCII) substring search over every file and folder name.
pub fn search_names(arena: &FlatTreeArena, query: &str, limit: usize) -> SearchResult {
    let started = Instant::now();
    let limit = limit.clamp(1, MAX_HITS);
    let mut result = SearchResult {
        total: 0,
        elapsed_us: 0,
        hits: Vec::new(),
    };
    let Some(needle) = Needle::new(query, &arena.string_pool) else {
        return result;
    };

    let n = arena.nodes.len();
    let (total, best) = (1..n)
        .into_par_iter()
        .step_by(NODES_PER_CHUNK)
        .map(|lo| search_chunk(arena, lo..(lo + NODES_PER_CHUNK).min(n), &needle, limit))
        .reduce(
            || (0, Best::new()),
            |(ta, mut a), (tb, b)| {
                for Reverse(entry) in b {
                    keep(&mut a, entry, limit);
                }
                (ta + tb, a)
            },
        );

    result.total = total;
    result.hits = best
        .into_sorted_vec()
        .into_iter()
        .filter_map(|Reverse((_, _, id))| located_row(arena, id))
        .collect();
    result.elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    result
}
