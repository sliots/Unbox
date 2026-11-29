//! The preview list: the archive's entries as a tree with check boxes, so only some
//! of them are extracted.

use crate::ipc::ListItem;
use crate::text::format_bytes;

/// What one row shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowView {
    pub name: String,
    pub detail: String,
    pub depth: usize,
    pub checked: bool,
    pub mixed: bool,
    pub is_dir: bool,
}

struct Row {
    /// Archive index; `None` for a folder implied by the paths only.
    index: Option<u32>,
    name: String,
    depth: usize,
    is_dir: bool,
    size: u64,
    /// Files: selected. Folders without files below: selected themselves.
    checked: bool,
    /// One past the last row of this row's subtree.
    end: usize,
}

pub struct Preview {
    rows: Vec<Row>,
}

fn components(path: &str) -> Vec<String> {
    path.split('\\').filter(|c| !c.is_empty()).map(|c| c.to_lowercase()).collect()
}

impl Preview {
    pub fn new(items: Vec<ListItem>) -> Self {
        // Every folder a path passes through gets a row, listed or not.
        let mut entries: Vec<(Vec<String>, Row)> = Vec::new();
        let mut known: std::collections::HashSet<Vec<String>> = std::collections::HashSet::new();
        for item in &items {
            let key = components(&item.path);
            if key.is_empty() || !known.insert(key.clone()) {
                continue;
            }
            let name = item.path.rsplit('\\').find(|c| !c.is_empty()).unwrap_or(&item.path).to_string();
            entries.push((
                key.clone(),
                Row { index: Some(item.index), name, depth: key.len() - 1, is_dir: item.is_dir, size: item.size, checked: true, end: 0 },
            ));
        }
        for item in &items {
            let parts: Vec<&str> = item.path.split('\\').filter(|c| !c.is_empty()).collect();
            for depth in 1..parts.len() {
                let key: Vec<String> = parts[..depth].iter().map(|c| c.to_lowercase()).collect();
                if known.insert(key.clone()) {
                    let row = Row {
                        index: None,
                        name: parts[depth - 1].to_string(),
                        depth: depth - 1,
                        is_dir: true,
                        size: 0,
                        checked: true,
                        end: 0,
                    };
                    entries.push((key, row));
                }
            }
        }
        // A folder sorts right before its content; within a folder, folders come first.
        entries.sort_by(|(a, ra), (b, rb)| {
            let common = a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count();
            match (a.get(common), b.get(common)) {
                (None, None) => std::cmp::Ordering::Equal,
                (None, Some(_)) => std::cmp::Ordering::Less,
                (Some(_), None) => std::cmp::Ordering::Greater,
                (Some(x), Some(y)) => {
                    let x_dir = common + 1 < a.len() || ra.is_dir;
                    let y_dir = common + 1 < b.len() || rb.is_dir;
                    y_dir.cmp(&x_dir).then(x.cmp(y))
                }
            }
        });
        let mut rows: Vec<Row> = entries.into_iter().map(|(_, row)| row).collect();
        for i in 0..rows.len() {
            let depth = rows[i].depth;
            let end = rows[i + 1..].iter().position(|r| r.depth <= depth).map_or(rows.len(), |p| i + 1 + p);
            rows[i].end = end;
        }
        Preview { rows }
    }

    fn counts(&self, start: usize, end: usize) -> (usize, usize) {
        let files = self.rows[start..end].iter().filter(|r| !r.is_dir);
        files.fold((0, 0), |(total, on), r| (total + 1, on + r.checked as usize))
    }

    /// Checked and partly checked state of row `i`.
    fn state(&self, i: usize) -> (bool, bool) {
        let row = &self.rows[i];
        if !row.is_dir {
            return (row.checked, false);
        }
        let (total, on) = self.counts(i + 1, row.end);
        if total == 0 {
            (row.checked, false)
        } else {
            (on == total, on > 0 && on < total)
        }
    }

    pub fn toggle(&mut self, i: usize) {
        let Some(row) = self.rows.get(i) else { return };
        let value = !self.state(i).0;
        let end = row.end.max(i + 1);
        for r in &mut self.rows[i..end] {
            r.checked = value;
        }
    }

    pub fn set_all(&mut self, value: bool) {
        self.rows.iter_mut().for_each(|r| r.checked = value);
    }

    pub fn rows(&self) -> Vec<RowView> {
        (0..self.rows.len())
            .map(|i| {
                let row = &self.rows[i];
                let (checked, mixed) = self.state(i);
                let size = if row.is_dir { self.rows[i + 1..row.end].iter().map(|r| r.size).sum() } else { row.size };
                RowView {
                    name: row.name.clone(),
                    detail: if row.is_dir && size == 0 { String::new() } else { format_bytes(size) },
                    depth: row.depth,
                    checked,
                    mixed,
                    is_dir: row.is_dir,
                }
            })
            .collect()
    }

    /// "已选 3 / 120 个文件（1.2 GB）".
    pub fn summary(&self) -> String {
        let (total, on) = self.counts(0, self.rows.len());
        let bytes: u64 = self.rows.iter().filter(|r| !r.is_dir && r.checked).map(|r| r.size).sum();
        format!("已选 {on} / {total} 个文件（{}）", format_bytes(bytes))
    }

    /// Archive indices to extract: the selected files, and listed folders that are
    /// selected themselves or hold a selected file.
    pub fn selection(&self) -> Vec<u32> {
        (0..self.rows.len())
            .filter_map(|i| {
                let (checked, mixed) = self.state(i);
                self.rows[i].index.filter(|_| checked || mixed)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(index: u32, path: &str, size: u64, is_dir: bool) -> ListItem {
        ListItem { index, path: path.into(), size, is_dir }
    }

    #[test]
    fn tree_toggle_and_selection() {
        let mut p = Preview::new(vec![item(0, "b.txt", 1, false), item(1, "a\\x.bin", 10, false), item(2, "a\\y.bin", 20, false)]);
        let names: Vec<_> = p.rows.iter().map(|r| r.name.clone()).collect();
        assert_eq!(names, vec!["a", "x.bin", "y.bin", "b.txt"]);
        assert_eq!(p.selection(), vec![1, 2, 0]);
        p.toggle(0); // the implied folder "a"
        assert_eq!(p.selection(), vec![0]);
        p.toggle(1);
        assert_eq!(p.state(0), (false, true));
        assert_eq!(p.selection(), vec![1, 0]);
        p.set_all(false);
        assert!(p.selection().is_empty());
    }
}
