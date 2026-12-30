use std::cmp::Reverse;
use std::collections::BinaryHeap;

use serde::Serialize;

use super::{FlatTreeArena, EXT_NONE, EXT_OTHER, NODE_FLAG_REMOVED, NO_NODE};

pub const TOP_FILES_LIMIT: usize = 100;
pub const DEV_CACHES_LIMIT: usize = 100;

#[derive(Clone, Debug, Serialize)]
pub struct ExtensionStat {
    pub ext_id: u16,
    pub extension: String,
    pub file_count: u64,
    pub logical_bytes: u64,
    pub allocated_bytes: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct TopFileEntry {
    pub node_id: u32,
    pub name: String,
    pub logical_bytes: u64,
    pub allocated_bytes: u64,
    pub mtime: u64,
    pub ext_id: u16,
}

#[derive(Clone, Debug, Serialize)]
pub struct DevCacheEntry {
    pub node_id: u32,
    pub name: String,
    pub kind: String,
    pub logical_bytes: u64,
    pub allocated_bytes: u64,
    pub file_count: u32,
}

impl FlatTreeArena {
    fn has_child_file(&self, dir_id: u32, markers: &[&str]) -> bool {
        let mut cur = self.node(dir_id).map_or(NO_NODE, |n| n.first_child);
        while let Some(child) = self.node(cur) {
            if !child.is_dir() {
                let name = self.node_name(cur);
                if markers.iter().any(|m| name.eq_ignore_ascii_case(m)) {
                    return true;
                }
            }
            cur = child.next_sibling;
        }
        false
    }

    /// True for folders that hold installed software or its data. Their node_modules and dist
    /// folders are part of a working program, not something the user can rebuild.
    fn holds_installed_software(&self, id: u32) -> bool {
        const SYSTEM_FOLDERS: [&str; 4] =
            ["Windows", "Program Files", "Program Files (x86)", "ProgramData"];
        /// Dot folders with caches of their own to list. All others belong to some tool.
        const KNOWN_DOT_FOLDERS: [&str; 5] = [".cargo", ".gradle", ".venv", ".next", ".nuxt"];
        let is_system = |name: &str| SYSTEM_FOLDERS.iter().any(|s| name.eq_ignore_ascii_case(s));
        let is_private = |name: &str| {
            name.eq_ignore_ascii_case("AppData")
                || (name.starts_with('.')
                    && !KNOWN_DOT_FOLDERS.iter().any(|d| name.eq_ignore_ascii_case(d)))
        };

        if id == 0 {
            let mut parts = self.root_display.split(['\\', '/']).skip(1);
            return parts.next().is_some_and(is_system)
                || self.root_display.split(['\\', '/']).any(is_private);
        }
        let name = self.node_name(id);
        let parent = self.nodes[id as usize].parent;
        let is_drive_root = self.root_display.trim_end_matches(['\\', '/']).len() == 2;
        is_private(name) || (parent == 0 && is_drive_root && is_system(name))
    }

    /// Classifies directories that tooling can regenerate. Ambiguous names (target, build, dist,
    /// venv) also need a matching project file, because this list feeds cleanup actions.
    /// .git is never listed: it holds history that cannot be regenerated.
    fn classify_dev_cache_dir(&self, dir_id: u32) -> Option<&'static str> {
        let name = self.node_name(dir_id);
        let parent = self.node(dir_id)?.parent;
        let is = |s: &str| name.eq_ignore_ascii_case(s);
        // The scan root's name is a full path, so compare only its last component.
        let parent_is = |s: &str| {
            self.node_name(parent)
                .rsplit(['\\', '/'])
                .next()
                .is_some_and(|p| p.eq_ignore_ascii_case(s))
        };

        if is("node_modules") && self.has_child_file(parent, &["package.json"]) {
            Some("Node.js Dependencies")
        } else if is(".next") || is(".nuxt") {
            Some("Frontend Framework Cache")
        } else if is("__pycache__") {
            Some("Python Cache")
        } else if (is(".venv") || is("venv")) && self.has_child_file(dir_id, &["pyvenv.cfg"]) {
            Some("Python Virtualenv")
        } else if is("target") && self.has_child_file(parent, &["Cargo.toml"]) {
            Some("Rust / Cargo Build Output")
        } else if is("target") && self.has_child_file(parent, &["pom.xml"]) {
            Some("Maven Build Output")
        } else if (is("build") || is("dist"))
            && self.has_child_file(
                parent,
                &[
                    "package.json",
                    "pyproject.toml",
                    "setup.py",
                    "CMakeLists.txt",
                    "build.gradle",
                    "build.gradle.kts",
                ],
            )
        {
            Some("Build Artifact Directory")
        } else if (is("registry") && parent_is(".cargo")) || (is("caches") && parent_is(".gradle"))
        {
            Some("Package Toolchain Cache")
        } else {
            None
        }
    }

    /// Performs a single non-recursive reverse pass over `nodes` (`1..n`), exploiting the
    /// `parent_id < child_id` invariant to compute exact folder totals, extension breakdown,
    /// top 100 largest non-duplicate files, and top developer cache folders.
    ///
    /// Hard-link deduplication rule:
    /// Duplicate hard-link leaf nodes (`NODE_FLAG_HARDLINK_DUP`) retain their own `node.logical`
    /// for leaf display (`node.allocated == 0`), while BOTH parent folder totals (`logical` &
    /// `allocated`) and `ext_stats` exclude `HARDLINK_DUP` so physical/logical aggregates never
    /// double-count shared inodes (e.g. `C:\Windows\WinSxS`).
    pub fn finalize_aggregation(&mut self) {
        let n = self.nodes.len();
        if n == 0 {
            return;
        }

        for node in &mut self.nodes {
            if node.is_dir() {
                node.logical = 0;
                node.allocated = 0;
                node.file_count = 0;
                node.dir_count = 0;
            }
        }

        let ext_len = self.extensions.len();
        let mut ext_counts = vec![0u64; ext_len];
        let mut ext_logical = vec![0u64; ext_len];
        let mut ext_allocated = vec![0u64; ext_len];

        let mut top_heap: BinaryHeap<Reverse<(u64, u64, u32)>> =
            BinaryHeap::with_capacity(TOP_FILES_LIMIT + 1);

        for idx in (1..n).rev() {
            let child = self.nodes[idx];
            let child_id = idx as u32;
            if child.flags & NODE_FLAG_REMOVED != 0 {
                continue;
            }

            if !child.is_dir() && !child.is_hardlink_dup() {
                let ext_idx = usize::from(child.ext_id);
                if ext_idx < ext_len {
                    ext_counts[ext_idx] = ext_counts[ext_idx].saturating_add(1);
                    ext_logical[ext_idx] = ext_logical[ext_idx].saturating_add(child.logical);
                    ext_allocated[ext_idx] = ext_allocated[ext_idx].saturating_add(child.allocated);
                }

                if child.allocated > 0 || child.logical > 0 {
                    let sort_key = (child.allocated, child.logical, child_id);
                    if top_heap.len() < TOP_FILES_LIMIT {
                        top_heap.push(Reverse(sort_key));
                    } else if let Some(&Reverse(min_key)) = top_heap.peek() {
                        if sort_key > min_key {
                            top_heap.pop();
                            top_heap.push(Reverse(sort_key));
                        }
                    }
                }
            }

            if child.parent != NO_NODE {
                let p_idx = child.parent as usize;
                debug_assert!(
                    p_idx < idx,
                    "Arena invariant violated: parent_id ({p_idx}) >= child_id ({idx})"
                );
                if p_idx < idx {
                    let parent = &mut self.nodes[p_idx];
                    if child.is_dir() {
                        parent.logical = parent.logical.saturating_add(child.logical);
                        parent.allocated = parent.allocated.saturating_add(child.allocated);
                        parent.dir_count = parent
                            .dir_count
                            .saturating_add(1)
                            .saturating_add(child.dir_count);
                        parent.file_count = parent.file_count.saturating_add(child.file_count);
                    } else {
                        if !child.is_hardlink_dup() {
                            parent.logical = parent.logical.saturating_add(child.logical);
                            parent.allocated = parent.allocated.saturating_add(child.allocated);
                        }
                        parent.file_count = parent.file_count.saturating_add(1);
                    }
                }
            }
        }

        let mut stats = Vec::with_capacity(ext_len);
        for id in 0..ext_len {
            if ext_counts[id] == 0 {
                continue;
            }
            let ext_id = id as u16;
            let label = if ext_id == EXT_NONE {
                "(no extension)".to_string()
            } else if ext_id == EXT_OTHER {
                "(other)".to_string()
            } else {
                format!(".{}", self.extensions.name(ext_id))
            };
            stats.push(ExtensionStat {
                ext_id,
                extension: label,
                file_count: ext_counts[id],
                logical_bytes: ext_logical[id],
                allocated_bytes: ext_allocated[id],
            });
        }
        stats.sort_unstable_by(|a, b| {
            b.allocated_bytes
                .cmp(&a.allocated_bytes)
                .then_with(|| b.logical_bytes.cmp(&a.logical_bytes))
                .then_with(|| b.file_count.cmp(&a.file_count))
                .then_with(|| a.ext_id.cmp(&b.ext_id))
        });
        self.ext_stats = stats;

        let mut top_ids: Vec<(u64, u64, u32)> = top_heap.into_iter().map(|r| r.0).collect();
        top_ids.sort_unstable_by(|a, b| b.cmp(a));
        self.top_files = top_ids
            .into_iter()
            .map(|(_, _, nid)| {
                let node = self.nodes[nid as usize];
                TopFileEntry {
                    node_id: nid,
                    name: self.node_name(nid).to_string(),
                    logical_bytes: node.logical,
                    allocated_bytes: node.allocated,
                    mtime: node.mtime,
                    ext_id: node.ext_id,
                }
            })
            .collect();

        self.dev_caches = self.collect_dev_caches();
    }

    /// Forward pass (parents precede children) keeping only the outermost cache of each subtree,
    /// so nested caches are never counted twice. Installed software is skipped as a whole.
    fn collect_dev_caches(&self) -> Vec<DevCacheEntry> {
        let n = self.nodes.len();
        let mut settled = vec![false; n];
        if n > 0 {
            settled[0] = self.holds_installed_software(0);
        }
        let mut heap: BinaryHeap<Reverse<(u64, u32, &'static str)>> =
            BinaryHeap::with_capacity(DEV_CACHES_LIMIT + 1);

        for idx in 1..n {
            let node = &self.nodes[idx];
            if !node.is_dir() || node.flags & NODE_FLAG_REMOVED != 0 {
                continue;
            }
            let id = idx as u32;
            let parent_settled = settled.get(node.parent as usize).copied().unwrap_or(false);
            if parent_settled || self.holds_installed_software(id) {
                settled[idx] = true;
                continue;
            }
            if let Some(kind) = self.classify_dev_cache_dir(id) {
                settled[idx] = true;
                if node.allocated > 0 {
                    heap.push(Reverse((node.allocated, id, kind)));
                    if heap.len() > DEV_CACHES_LIMIT {
                        heap.pop();
                    }
                }
            }
        }

        // Ascending order of Reverse is descending order of size.
        heap.into_sorted_vec()
            .into_iter()
            .map(|Reverse((_, node_id, kind))| {
                let node = &self.nodes[node_id as usize];
                DevCacheEntry {
                    node_id,
                    name: self.node_name(node_id).to_string(),
                    kind: kind.to_string(),
                    logical_bytes: node.logical,
                    allocated_bytes: node.allocated,
                    file_count: node.file_count,
                }
            })
            .collect()
    }
}
