//! Sorted, paged views of one folder's children for the virtualized grid.

use std::cmp::Ordering;

use serde::{Deserialize, Serialize};

use crate::arena::{
    FlatTreeArena, TreeNode, NODE_FLAG_ACCESS_DENIED, NODE_FLAG_REMOVED, NO_NODE,
};
use crate::error::ScanError;

pub const MAX_PAGE_ROWS: usize = 1_000;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SortColumn {
    #[default]
    Allocated,
    Logical,
    Name,
    Files,
    Modified,
}

#[derive(Clone, Debug, Serialize)]
pub struct NodeRowDto {
    pub node_id: u32,
    pub parent_id: u32,
    pub name: String,
    pub is_dir: bool,
    pub has_children: bool,
    pub logical_bytes: u64,
    pub allocated_bytes: u64,
    pub percent_of_parent: f64,
    pub file_count: u32,
    pub dir_count: u32,
    pub mtime: u64,
    pub flags: u16,
    pub extension: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct ChildrenPage {
    pub total: usize,
    pub rows: Vec<NodeRowDto>,
}

/// One step from the root towards a node: where `node_id` sits in its parent's sorted list.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct PathStep {
    pub node_id: u32,
    pub parent_id: u32,
    pub index: usize,
}

fn percent_of_parent(node: &TreeNode, parent: &TreeNode) -> f64 {
    let (part, whole) = if parent.allocated > 0 {
        (node.allocated, parent.allocated)
    } else {
        (node.logical, parent.logical)
    };
    if whole == 0 {
        0.0
    } else {
        (part as f64 * 100.0 / whole as f64).clamp(0.0, 100.0)
    }
}

pub fn row(arena: &FlatTreeArena, id: u32) -> Option<NodeRowDto> {
    let node = arena.node(id)?;
    let parent = arena.node(node.parent)?;
    let extension = if node.is_dir() || node.ext_id == 0 {
        String::new()
    } else {
        arena.extensions.name(node.ext_id).to_string()
    };
    Some(NodeRowDto {
        node_id: id,
        parent_id: node.parent,
        name: arena.node_name(id).to_string(),
        is_dir: node.is_dir(),
        has_children: node.first_child != NO_NODE,
        logical_bytes: node.logical,
        allocated_bytes: node.allocated,
        percent_of_parent: percent_of_parent(node, parent),
        file_count: node.file_count,
        dir_count: node.dir_count,
        mtime: node.mtime,
        flags: node.flags,
        extension,
    })
}

/// A row shown outside the tree, so it also says which folder it is in.
#[derive(Clone, Debug, Serialize)]
pub struct LocatedRow {
    #[serde(flatten)]
    pub row: NodeRowDto,
    pub folder: String,
}

pub fn located_row(arena: &FlatTreeArena, id: u32) -> Option<LocatedRow> {
    let row = row(arena, id)?;
    let folder = arena.full_path(row.parent_id)?.to_string_lossy().into_owned();
    Some(LocatedRow { row, folder })
}

#[derive(Clone, Debug, Serialize)]
pub struct UnreadableFolders {
    pub total: usize,
    pub rows: Vec<LocatedRow>,
}

/// Folders whose contents are missing from the scan, or only partly there.
pub fn unreadable(arena: &FlatTreeArena, limit: usize) -> UnreadableFolders {
    let ids: Vec<u32> = (1..arena.node_count() as u32)
        .filter(|&id| {
            let flags = arena.nodes[id as usize].flags;
            flags & NODE_FLAG_ACCESS_DENIED != 0 && flags & NODE_FLAG_REMOVED == 0
        })
        .collect();
    UnreadableFolders {
        total: ids.len(),
        rows: ids
            .iter()
            .take(limit)
            .filter_map(|&id| located_row(arena, id))
            .collect(),
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Crumb {
    pub node_id: u32,
    pub name: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct NodeInfo {
    pub node_id: u32,
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub logical_bytes: u64,
    pub allocated_bytes: u64,
    /// From the scan root down to and including this node.
    pub ancestors: Vec<Crumb>,
}

pub fn node_info(arena: &FlatTreeArena, id: u32) -> Result<NodeInfo, ScanError> {
    let node = arena.node(id).ok_or(ScanError::InvalidNodeId(id))?;
    let path = arena.full_path(id).ok_or(ScanError::InvalidNodeId(id))?;
    let mut ancestors = Vec::new();
    let mut current = id;
    while let Some(n) = arena.node(current) {
        ancestors.push(Crumb {
            node_id: current,
            name: arena.node_name(current).to_string(),
        });
        current = n.parent;
    }
    ancestors.reverse();
    Ok(NodeInfo {
        node_id: id,
        name: arena.node_name(id).to_string(),
        path: path.to_string_lossy().into_owned(),
        is_dir: node.is_dir(),
        logical_bytes: node.logical,
        allocated_bytes: node.allocated,
        ancestors,
    })
}

/// Child ids in display order. Ties break on node id, so paging is stable between calls.
fn sorted_children(arena: &FlatTreeArena, parent: u32, sort: SortColumn, desc: bool) -> Vec<u32> {
    let direct = |o: Ordering| if desc { o.reverse() } else { o };
    let mut ids = arena.children_ids(parent);

    if matches!(sort, SortColumn::Name) {
        // Directories stay grouped first in both directions.
        let mut keyed: Vec<(bool, String, u32)> = ids
            .into_iter()
            .map(|id| {
                let is_dir = arena.nodes[id as usize].is_dir();
                (is_dir, arena.node_name(id).to_lowercase(), id)
            })
            .collect();
        keyed.sort_unstable_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| direct(a.1.cmp(&b.1)))
                .then_with(|| a.2.cmp(&b.2))
        });
        return keyed.into_iter().map(|(_, _, id)| id).collect();
    }

    let key = |n: &TreeNode| match sort {
        SortColumn::Allocated => (n.allocated, n.logical),
        SortColumn::Logical => (n.logical, n.allocated),
        SortColumn::Files => (u64::from(n.file_count), 0),
        SortColumn::Modified => (n.mtime, 0),
        SortColumn::Name => (0, 0),
    };
    ids.sort_unstable_by(|&a, &b| {
        let (na, nb) = (&arena.nodes[a as usize], &arena.nodes[b as usize]);
        direct(key(na).cmp(&key(nb)))
            .then_with(|| nb.is_dir().cmp(&na.is_dir()))
            .then_with(|| a.cmp(&b))
    });
    ids
}

pub fn children_page(
    arena: &FlatTreeArena,
    parent: u32,
    sort: SortColumn,
    desc: bool,
    offset: usize,
    limit: usize,
) -> Result<ChildrenPage, ScanError> {
    if arena.node(parent).is_none() {
        return Err(ScanError::InvalidNodeId(parent));
    }
    let ids = sorted_children(arena, parent, sort, desc);
    Ok(ChildrenPage {
        total: ids.len(),
        rows: ids
            .iter()
            .skip(offset)
            .take(limit.min(MAX_PAGE_ROWS))
            .filter_map(|&id| row(arena, id))
            .collect(),
    })
}

/// Path from the root's child down to `node_id`, so the grid can expand and scroll to it.
pub fn locate(
    arena: &FlatTreeArena,
    node_id: u32,
    sort: SortColumn,
    desc: bool,
) -> Result<Vec<PathStep>, ScanError> {
    let mut steps = Vec::new();
    let mut current = node_id;
    while current != 0 {
        let parent = arena
            .node(current)
            .ok_or(ScanError::InvalidNodeId(node_id))?
            .parent;
        let index = sorted_children(arena, parent, sort, desc)
            .iter()
            .position(|&id| id == current)
            .ok_or(ScanError::InvalidNodeId(node_id))?;
        steps.push(PathStep {
            node_id: current,
            parent_id: parent,
            index,
        });
        current = parent;
    }
    steps.reverse();
    Ok(steps)
}
