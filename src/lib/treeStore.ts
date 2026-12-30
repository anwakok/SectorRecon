import { describeError, getChildren, locateNode, NodeRowDto, SortColumn } from "./ipc";

const PAGE_ROWS = 500;

/** One visible line of the grid. `row` is missing until its page has been fetched. */
export interface TreeItem {
  parent: number;
  index: number;
  depth: number;
  row?: NodeRowDto;
}

interface Folder {
  /** Unknown until the first page arrives. */
  total?: number;
  rows: NodeRowDto[];
}

/**
 * Expanded folders of one snapshot, flattened for the virtualized grid. Rows are fetched one page
 * at a time when they scroll into view, so opening a folder with 100k files stays cheap.
 */
export class TreeStore {
  items: TreeItem[] = [];
  sort: SortColumn = "allocated";
  descending = true;
  /** Kept here so the grid can be unmounted (search view) without losing its place. */
  scrollOffset = 0;

  private folders = new Map<number, Folder>();
  private expanded = new Set<number>([0]);
  private requests = new Map<string, Promise<void>>();
  /** Bumped when the sort changes, so replies for the old order are dropped. */
  private epoch = 0;
  private version = 0;
  private listeners = new Set<() => void>();

  constructor(
    readonly snapshotId: number,
    private readonly onError: (message: string) => void,
  ) {
    this.flatten();
  }

  subscribe = (listener: () => void) => {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  };

  getVersion = () => this.version;

  isExpanded(id: number) {
    return this.expanded.has(id);
  }

  /** Fetches the page that holds `index`, once per sort order and refresh. */
  load(parent: number, index: number): Promise<void> {
    const page = Math.floor(index / PAGE_ROWS);
    const key = `${parent}:${page}`;
    const pending = this.requests.get(key);
    if (pending) return pending;

    const epoch = this.epoch;
    const offset = page * PAGE_ROWS;
    const request = getChildren(this.snapshotId, parent, this.sort, this.descending, offset, PAGE_ROWS)
      .then((result) => {
        if (epoch !== this.epoch) return;
        const folder = this.folder(parent);
        folder.total = result.total;
        if (folder.rows.length > result.total) folder.rows.length = result.total;
        result.rows.forEach((row, i) => {
          folder.rows[offset + i] = row;
        });
        this.changed();
      })
      .catch((err) => {
        if (epoch === this.epoch) this.onError(`Failed to load folder: ${describeError(err)}`);
      });
    this.requests.set(key, request);
    return request;
  }

  setExpanded(id: number, open: boolean) {
    if (open === this.expanded.has(id)) return;
    if (open) this.expanded.add(id);
    else this.expanded.delete(id);
    this.changed();
  }

  /** Sorts by `column`, or flips the direction if it is already the sort column. */
  sortBy(column: SortColumn) {
    this.descending = column === this.sort ? !this.descending : column !== "name";
    this.sort = column;
    this.epoch++;
    this.requests.clear();
    for (const folder of this.folders.values()) folder.rows = [];
    this.changed();
  }

  /**
   * Fetches everything again after the scan was updated. Old rows stay on screen until the new
   * ones arrive, so the grid does not flicker.
   */
  refresh() {
    this.epoch++;
    this.requests.clear();
    this.changed();
  }

  /** Expands every folder above `id` and returns its position in `items` (-1 if not found). */
  async reveal(id: number): Promise<number> {
    try {
      const steps = await locateNode(this.snapshotId, id, this.sort, this.descending);
      for (const step of steps) this.expanded.add(step.parent_id);
      await Promise.all(steps.map((step) => this.load(step.parent_id, step.index)));
      this.changed();
    } catch (err) {
      this.onError(`Failed to locate item: ${describeError(err)}`);
    }
    return this.items.findIndex((item) => item.row?.node_id === id);
  }

  private folder(id: number): Folder {
    let folder = this.folders.get(id);
    if (!folder) {
      folder = { rows: [] };
      this.folders.set(id, folder);
    }
    return folder;
  }

  private changed() {
    this.flatten();
    this.version++;
    for (const listener of this.listeners) listener();
  }

  private flatten() {
    const items: TreeItem[] = [];
    const visit = (parent: number, depth: number) => {
      const { total = 1, rows } = this.folder(parent);
      for (let index = 0; index < total; index++) {
        const row = rows[index];
        items.push({ parent, index, depth, row });
        if (row?.has_children && this.expanded.has(row.node_id)) visit(row.node_id, depth + 1);
      }
    };
    visit(0, 0);
    this.items = items;
  }
}
