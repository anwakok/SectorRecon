pub mod aggregate;
mod edit;

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};

use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

use crate::error::ScanError;
use aggregate::{DevCacheEntry, ExtensionStat, TopFileEntry};

pub const NO_NODE: u32 = u32::MAX;

pub const EXT_NONE: u16 = 0;
pub const EXT_OTHER: u16 = 1;
pub const MAX_EXT_LEN: usize = 16;

pub const NODE_FLAG_IS_DIR: u16 = 1 << 0;
pub const NODE_FLAG_NAME_LOSSY: u16 = 1 << 1;
pub const NODE_FLAG_HARDLINK_DUP: u16 = 1 << 2;
pub const NODE_FLAG_REPARSE: u16 = 1 << 3;
pub const NODE_FLAG_CLOUD_UNHYDRATED: u16 = 1 << 4;
pub const NODE_FLAG_ACCESS_DENIED: u16 = 1 << 5;
pub const NODE_FLAG_HIDDEN: u16 = 1 << 6;
pub const NODE_FLAG_SYSTEM: u16 = 1 << 7;
pub const NODE_FLAG_COMPRESSED: u16 = 1 << 8;
pub const NODE_FLAG_SPARSE: u16 = 1 << 9;
/// Deleted since the scan. The node stays in place so that other ids keep their meaning.
pub const NODE_FLAG_REMOVED: u16 = 1 << 10;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TreeNode {
    pub logical: u64,
    pub allocated: u64,
    pub mtime: u64,
    pub parent: u32,
    pub first_child: u32,
    pub next_sibling: u32,
    pub name_offset: u32,
    pub file_count: u32,
    pub dir_count: u32,
    pub name_len: u16,
    pub ext_id: u16,
    pub flags: u16,
    pub _pad: u16,
}

const _: () = assert!(core::mem::size_of::<TreeNode>() == 56);

impl TreeNode {
    #[inline]
    pub const fn is_dir(&self) -> bool {
        (self.flags & NODE_FLAG_IS_DIR) != 0
    }

    #[inline]
    pub const fn is_name_lossy(&self) -> bool {
        (self.flags & NODE_FLAG_NAME_LOSSY) != 0
    }

    #[inline]
    pub const fn is_hardlink_dup(&self) -> bool {
        (self.flags & NODE_FLAG_HARDLINK_DUP) != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScannerEngineKind {
    NtfsMft,
    ParallelWalker,
}

/// Pre-decoded directory batch prepared completely outside the arena lock.
/// Holds one contiguous UTF-8 buffer and one contiguous raw UTF-16 buffer for lossy names,
/// avoiding per-file `String` or `Vec<u16>` heap allocations.
pub struct PreparedChildBatch {
    pub items: Vec<PreparedChildItem>,
    pub utf8_buf: Vec<u8>,
    pub lossy_wide_buf: Vec<u16>,
}

#[derive(Clone, Copy, Debug)]
pub struct PreparedChildItem {
    pub utf8_offset: u32,
    pub utf8_len: u16,
    pub lossy_wide_offset: u32,
    pub lossy_wide_len: u16,
    pub logical: u64,
    pub allocated: u64,
    pub mtime: u64,
    pub flags: u16,
}

impl PreparedChildBatch {
    pub fn with_capacity(entry_cap: usize) -> Self {
        Self {
            items: Vec::with_capacity(entry_cap),
            utf8_buf: Vec::with_capacity(entry_cap * 24),
            lossy_wide_buf: Vec::new(),
        }
    }

    pub fn clear(&mut self) {
        self.items.clear();
        self.utf8_buf.clear();
        self.lossy_wide_buf.clear();
    }

    pub fn push_entry(
        &mut self,
        wide_name: &[u16],
        logical: u64,
        allocated: u64,
        mtime: u64,
        mut flags: u16,
    ) -> Result<(), ScanError> {
        let utf8_offset = u32::try_from(self.utf8_buf.len())
            .map_err(|_| ScanError::CapacityExceeded("Batch UTF-8 offset overflow".into()))?;
        let start_utf8 = self.utf8_buf.len();

        let mut had_unpaired = false;
        let mut encode_buf = [0u8; 4];
        for decoded in char::decode_utf16(wide_name.iter().copied()) {
            let ch = match decoded {
                Ok(c) => c,
                Err(_) => {
                    had_unpaired = true;
                    '\u{FFFD}'
                }
            };
            let s = ch.encode_utf8(&mut encode_buf);
            self.utf8_buf.extend_from_slice(s.as_bytes());
        }

        let utf8_len = u16::try_from(self.utf8_buf.len() - start_utf8).map_err(|_| {
            ScanError::CapacityExceeded("Single filename exceeded 65535 UTF-8 bytes".into())
        })?;

        let (lossy_wide_offset, lossy_wide_len) = if had_unpaired {
            flags |= NODE_FLAG_NAME_LOSSY;
            let w_off = u32::try_from(self.lossy_wide_buf.len())
                .map_err(|_| ScanError::CapacityExceeded("Batch lossy wide overflow".into()))?;
            let w_len = u16::try_from(wide_name.len())
                .map_err(|_| ScanError::CapacityExceeded("Lossy wide filename > 65535".into()))?;
            self.lossy_wide_buf.extend_from_slice(wide_name);
            (w_off, w_len)
        } else {
            (0, 0)
        };

        self.items.push(PreparedChildItem {
            utf8_offset,
            utf8_len,
            lossy_wide_offset,
            lossy_wide_len,
            logical,
            allocated,
            mtime,
            flags,
        });
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct ExtensionTable {
    names: Vec<Box<str>>,
    lookup: FxHashMap<Box<str>, u16>,
}

impl Default for ExtensionTable {
    fn default() -> Self {
        Self::new()
    }
}

impl ExtensionTable {
    pub fn new() -> Self {
        let names = vec![Box::<str>::from(""), Box::<str>::from("(other)")];
        Self {
            names,
            lookup: FxHashMap::default(),
        }
    }

    /// Zero-allocation extension lookup for ASCII extensions using a 16-byte stack buffer.
    /// Allocates on heap ONLY the very first time a brand-new unique extension is registered.
    pub fn intern_from_utf8(&mut self, display_name: &str, is_dir: bool) -> u16 {
        if is_dir {
            return EXT_NONE;
        }
        let bytes = display_name.as_bytes();
        let Some(dot_pos) = bytes.iter().rposition(|&b| b == b'.') else {
            return EXT_NONE;
        };
        if dot_pos == 0 || dot_pos + 1 >= bytes.len() {
            return EXT_NONE;
        }
        let raw_ext = &display_name[dot_pos + 1..];
        if raw_ext.len() > MAX_EXT_LEN {
            return EXT_OTHER;
        }
        if raw_ext
            .bytes()
            .any(|b| b == b'\\' || b == b'/' || b == b':' || b.is_ascii_whitespace())
        {
            return EXT_OTHER;
        }

        if raw_ext.is_ascii() {
            let mut stack_buf = [0u8; MAX_EXT_LEN];
            for (dst, &src) in stack_buf.iter_mut().zip(raw_ext.as_bytes()) {
                *dst = src.to_ascii_lowercase();
            }
            // Safe because raw_ext is verified ASCII
            let lower_str =
                unsafe { core::str::from_utf8_unchecked(&stack_buf[..raw_ext.len()]) };
            return self.lookup_or_insert(lower_str);
        }

        let lower_owned = raw_ext.to_lowercase();
        if lower_owned.len() > MAX_EXT_LEN {
            return EXT_OTHER;
        }
        self.lookup_or_insert(&lower_owned)
    }

    #[inline]
    fn lookup_or_insert(&mut self, lower_ext: &str) -> u16 {
        if let Some(&id) = self.lookup.get(lower_ext) {
            return id;
        }
        if self.names.len() >= usize::from(u16::MAX) {
            return EXT_OTHER;
        }
        let Ok(next_id) = u16::try_from(self.names.len()) else {
            return EXT_OTHER;
        };
        let boxed: Box<str> = lower_ext.into();
        self.names.push(boxed.clone());
        self.lookup.insert(boxed, next_id);
        next_id
    }

    #[inline]
    pub fn name(&self, ext_id: u16) -> &str {
        self.names
            .get(usize::from(ext_id))
            .map(Box::as_ref)
            .unwrap_or("(other)")
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.names.len()
    }
}

pub struct FlatTreeArena {
    pub root_path: OsString,
    pub root_extended_wide: Vec<u16>,
    pub root_display: String,
    pub engine: ScannerEngineKind,
    pub scan_duration_ms: u64,
    pub error_count: u64,
    /// Why the MFT engine was tried but not used.
    pub fallback_reason: Option<String>,
    /// Nodes that are flagged as removed but still take up memory.
    pub removed_count: usize,
    pub nodes: Vec<TreeNode>,
    pub string_pool: Vec<u8>,
    pub lossy_wide_pool: Vec<u16>,
    pub lossy_wide_index: FxHashMap<u32, (u32, u16)>,
    pub extensions: ExtensionTable,
    pub ext_stats: Vec<ExtensionStat>,
    pub top_files: Vec<TopFileEntry>,
    pub dev_caches: Vec<DevCacheEntry>,
}

impl FlatTreeArena {
    pub fn with_capacity(
        root_path: OsString,
        root_extended_wide: Vec<u16>,
        engine: ScannerEngineKind,
        est_nodes: usize,
    ) -> Result<Self, ScanError> {
        let root_display = root_path.to_string_lossy().into_owned();
        let mut arena = Self {
            root_path,
            root_extended_wide,
            root_display,
            engine,
            scan_duration_ms: 0,
            error_count: 0,
            fallback_reason: None,
            removed_count: 0,
            nodes: Vec::with_capacity(est_nodes.max(64)),
            string_pool: Vec::with_capacity(est_nodes.max(64) * 20),
            lossy_wide_pool: Vec::new(),
            lossy_wide_index: FxHashMap::default(),
            extensions: ExtensionTable::new(),
            ext_stats: Vec::new(),
            top_files: Vec::new(),
            dev_caches: Vec::new(),
        };

        arena.nodes.push(TreeNode {
            logical: 0,
            allocated: 0,
            mtime: 0,
            parent: NO_NODE,
            first_child: NO_NODE,
            next_sibling: NO_NODE,
            name_offset: 0,
            file_count: 0,
            dir_count: 0,
            name_len: 0,
            ext_id: EXT_NONE,
            flags: NODE_FLAG_IS_DIR,
            _pad: 0,
        });

        Ok(arena)
    }

    #[inline]
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    #[inline]
    pub fn node(&self, id: u32) -> Option<&TreeNode> {
        self.nodes.get(id as usize)
    }

    #[inline]
    pub fn node_mut(&mut self, id: u32) -> Option<&mut TreeNode> {
        self.nodes.get_mut(id as usize)
    }

    #[inline]
    pub fn node_name(&self, id: u32) -> &str {
        if id == 0 {
            return &self.root_display;
        }
        let Some(node) = self.nodes.get(id as usize) else {
            return "";
        };
        let start = node.name_offset as usize;
        let end = start.saturating_add(usize::from(node.name_len));
        let Some(slice) = self.string_pool.get(start..end) else {
            return "";
        };
        core::str::from_utf8(slice).unwrap_or("")
    }

    /// Fast bulk append of a pre-decoded directory batch under the arena lock.
    pub fn append_prepared_batch(
        &mut self,
        parent_id: u32,
        batch: &PreparedChildBatch,
    ) -> Result<u32, ScanError> {
        if batch.items.is_empty() {
            return Ok(NO_NODE);
        }
        let parent_idx = parent_id as usize;
        if parent_idx >= self.nodes.len() {
            return Err(ScanError::InvalidNodeId(parent_id));
        }

        let new_total = self
            .nodes
            .len()
            .checked_add(batch.items.len())
            .ok_or_else(|| ScanError::CapacityExceeded("Node count overflow".into()))?;
        if new_total >= NO_NODE as usize {
            return Err(ScanError::CapacityExceeded(
                "Node count reached u32::MAX sentinel".into(),
            ));
        }

        let pool_base = u32::try_from(self.string_pool.len()).map_err(|_| {
            ScanError::CapacityExceeded("String pool exceeded 4 GiB limit".into())
        })?;
        let _ = self
            .string_pool
            .len()
            .checked_add(batch.utf8_buf.len())
            .and_then(|l| u32::try_from(l).ok())
            .ok_or_else(|| ScanError::CapacityExceeded("String pool exceeded 4 GiB limit".into()))?;

        let wide_base = if !batch.lossy_wide_buf.is_empty() {
            let wb = u32::try_from(self.lossy_wide_pool.len()).map_err(|_| {
                ScanError::CapacityExceeded("Lossy wide pool exceeded u32::MAX".into())
            })?;
            let _ = self
                .lossy_wide_pool
                .len()
                .checked_add(batch.lossy_wide_buf.len())
                .and_then(|l| u32::try_from(l).ok())
                .ok_or_else(|| {
                    ScanError::CapacityExceeded("Lossy wide pool exceeded u32::MAX".into())
                })?;
            self.lossy_wide_pool
                .extend_from_slice(&batch.lossy_wide_buf);
            wb
        } else {
            0
        };

        self.string_pool.extend_from_slice(&batch.utf8_buf);

        let base_id = u32::try_from(self.nodes.len())
            .map_err(|_| ScanError::CapacityExceeded("Base NodeId overflow".into()))?;
        debug_assert!(parent_id < base_id);

        let existing_head = self.nodes[parent_idx].first_child;
        let count = batch.items.len();

        for (offset, item) in batch.items.iter().enumerate() {
            let child_id = base_id + (offset as u32);
            let name_offset = pool_base + item.utf8_offset;
            let name_start = name_offset as usize;
            let name_end = name_start + usize::from(item.utf8_len);
            let name_str =
                core::str::from_utf8(&self.string_pool[name_start..name_end]).unwrap_or("");

            let is_dir = (item.flags & NODE_FLAG_IS_DIR) != 0;
            let ext_id = self.extensions.intern_from_utf8(name_str, is_dir);

            if (item.flags & NODE_FLAG_NAME_LOSSY) != 0 {
                self.lossy_wide_index.insert(
                    child_id,
                    (wide_base + item.lossy_wide_offset, item.lossy_wide_len),
                );
            }

            let next_sibling = if offset + 1 < count {
                child_id + 1
            } else {
                existing_head
            };

            self.nodes.push(TreeNode {
                logical: item.logical,
                allocated: item.allocated,
                mtime: item.mtime,
                parent: parent_id,
                first_child: NO_NODE,
                next_sibling,
                name_offset,
                file_count: 0,
                dir_count: 0,
                name_len: item.utf8_len,
                ext_id,
                flags: item.flags,
                _pad: 0,
            });
        }

        self.nodes[parent_idx].first_child = base_id;
        Ok(base_id)
    }

    fn build_path_from_prefix(&self, prefix_wide: &[u16], node_id: u32) -> Option<OsString> {
        if (node_id as usize) >= self.nodes.len() {
            return None;
        }
        if node_id == 0 {
            return Some(OsString::from_wide(prefix_wide));
        }

        let mut chain = Vec::with_capacity(16);
        let mut cur = node_id;
        let max_hops = self.nodes.len();
        let mut hops = 0usize;

        while cur != 0 && cur != NO_NODE {
            if hops >= max_hops {
                return None;
            }
            hops += 1;
            chain.push(cur);
            cur = self.nodes.get(cur as usize)?.parent;
        }
        chain.reverse();

        let mut wide: Vec<u16> = Vec::with_capacity(prefix_wide.len() + chain.len() * 16);
        wide.extend_from_slice(prefix_wide);
        let needs_sep = wide.last().copied() != Some(b'\\' as u16)
            && wide.last().copied() != Some(b'/' as u16);
        if needs_sep {
            wide.push(b'\\' as u16);
        }

        for (i, &id) in chain.iter().enumerate() {
            if i > 0 {
                wide.push(b'\\' as u16);
            }
            let node = &self.nodes[id as usize];
            if node.is_name_lossy() {
                let &(w_off, w_len) = self.lossy_wide_index.get(&id)?;
                let start = w_off as usize;
                let end = start.checked_add(usize::from(w_len))?;
                let raw_slice = self.lossy_wide_pool.get(start..end)?;
                wide.extend_from_slice(raw_slice);
            } else {
                let name_str = self.node_name(id);
                wide.extend(name_str.encode_utf16());
            }
        }

        Some(OsString::from_wide(&wide))
    }

    /// Reconstructs clean user-facing `OsString` path (preserving exact unpaired UTF-16 surrogates).
    pub fn full_path(&self, node_id: u32) -> Option<OsString> {
        let prefix: Vec<u16> = self.root_path.encode_wide().collect();
        self.build_path_from_prefix(&prefix, node_id)
    }

    /// Reconstructs extended-length `\\?\...` `OsString` path safe for >260 chars, Volume GUIDs,
    /// trailing dots/spaces, and unpaired UTF-16 surrogates.
    pub fn full_path_extended(&self, node_id: u32) -> Option<OsString> {
        self.build_path_from_prefix(&self.root_extended_wide, node_id)
    }

    pub fn children_ids(&self, parent_id: u32) -> Vec<u32> {
        let Some(parent) = self.nodes.get(parent_id as usize) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut cur = parent.first_child;
        let max_steps = self.nodes.len();
        let mut steps = 0usize;
        while cur != NO_NODE && steps < max_steps {
            out.push(cur);
            steps += 1;
            cur = match self.nodes.get(cur as usize) {
                Some(n) => n.next_sibling,
                None => break,
            };
        }
        out
    }
}
