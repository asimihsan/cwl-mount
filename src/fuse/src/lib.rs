/*
 * Copyright Kitten Cat LLC. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0.
 */

use jiff::SignedDuration;
use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::Offset;

#[derive(Clone, Debug, Eq, PartialEq, Hash, Copy)]
pub struct TimeBounds {
    pub start_time: Timestamp,
    pub end_time: Timestamp,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum FileType {
    Directory,
    File(TimeBounds),
    /// The special live tail file at the root of the mount.
    Tail,
}

/// Name of the live tail file at the root of the mount.
pub const TAIL_FILE_NAME: &str = "tail";

/// Name of the root level directory whose minute files bypass the logs display cache.
pub const NOCACHE_DIR_NAME: &str = "nocache";

/// Bit set in an inode to mark that the node was reached through the `nocache` directory. The `nocache`
/// subtree mirrors the normal time tree, but FUSE identifies a path by inode, so the same node is exposed
/// under a second inode: `node.inode | NOCACHE_INODE_BIT`.
pub const NOCACHE_INODE_BIT: u64 = 1 << 62;

/// The inode of the root of the mount. FUSE requires this to be 1.
pub const ROOT_INODE: u64 = 1;
const NOCACHE_DIR_INODE: u64 = 2;
const TAIL_INODE: u64 = 3;

const MINUTES_PER_DAY: u32 = 24 * 60;

// Inode layout of the nodes of the time tree (the `nocache` bit, bit 62, is kept separate):
//
//   bits 41..=43  depth: 1 year, 2 month, 3 day, 4 minute file (0 is reserved for the special inodes)
//   bits 20..=40  year (21 bits)
//   bits 16..=19  month (1..=12), 0 above the month level
//   bits 11..=15  day of month (1..=31), 0 above the day level
//   bits  0..=10  minute of the day (hour * 60 + minute, 0..=1439), 0 above the minute level
//
// The reserved inodes (depth 0) are 1 (root), 2 (`nocache` directory) and 3 (`tail`).
const MINUTE_BITS: u32 = 11;
const DAY_SHIFT: u32 = 11;
const MONTH_SHIFT: u32 = 16;
const YEAR_SHIFT: u32 = 20;
const YEAR_BITS: u32 = 21;
const DEPTH_SHIFT: u32 = 41;

/// The largest year of a tree. The inode could hold years up to 2^21 - 1, but jiff dates stop at year 9999
/// (`jiff::civil::Date::MAX`). Moreover a jiff `Timestamp` stops earlier still, at 9999-12-30T22:00:00.999999999Z
/// (`Timestamp::MAX` leaves room for any UTC offset), so the last part of year 9999 has no `TimeBounds`. The
/// limit is therefore the last year that is entirely representable, 9998: every minute file of every year up
/// to this one has valid `TimeBounds`.
pub const MAX_YEAR: i32 = 9998;
const _: () = assert!(MAX_YEAR < 1 << YEAR_BITS);

/// A node of the virtual tree, decoded from an inode. Nothing of the tree is stored; nodes are derived
/// from their path (or inode) on demand.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
enum Node {
    Root,
    NocacheDir,
    Tail,
    Year(i32),
    Month(i32, u32),
    Day(i32, u32, u32),
    /// Year, month, day and minute of the day.
    Minute(i32, u32, u32, u32),
}

fn pack(depth: u64, year: i32, month: u32, day: u32, minute_of_day: u32) -> u64 {
    depth << DEPTH_SHIFT
        | (year as u64) << YEAR_SHIFT
        | (month as u64) << MONTH_SHIFT
        | (day as u64) << DAY_SHIFT
        | minute_of_day as u64
}

impl Node {
    /// The inode of the node in the normal (cached) view.
    fn encode(self) -> u64 {
        match self {
            Node::Root => ROOT_INODE,
            Node::NocacheDir => NOCACHE_DIR_INODE,
            Node::Tail => TAIL_INODE,
            Node::Year(y) => pack(1, y, 0, 0, 0),
            Node::Month(y, m) => pack(2, y, m, 0, 0),
            Node::Day(y, m, d) => pack(3, y, m, d, 0),
            Node::Minute(y, m, d, i) => pack(4, y, m, d, i),
        }
    }

    /// The node for an inode without the `nocache` bit. `None` for anything `encode` cannot produce.
    /// Whether the node exists in a given tree is a separate question, see `FileTree::contains`.
    fn decode(inode: u64) -> Option<Node> {
        let depth = inode >> DEPTH_SHIFT;
        let year = ((inode >> YEAR_SHIFT) & ((1 << YEAR_BITS) - 1)) as i32;
        let month = ((inode >> MONTH_SHIFT) & 0xF) as u32;
        let day = ((inode >> DAY_SHIFT) & 0x1F) as u32;
        let minute = (inode & ((1 << MINUTE_BITS) - 1)) as u32;
        let node = match depth {
            0 => match inode {
                ROOT_INODE => Node::Root,
                NOCACHE_DIR_INODE => Node::NocacheDir,
                TAIL_INODE => Node::Tail,
                _ => return None,
            },
            1 => Node::Year(year),
            2 => Node::Month(year, month),
            3 => Node::Day(year, month, day),
            4 => Node::Minute(year, month, day, minute),
            _ => return None,
        };
        // Reject non canonical inodes (stray bits in unused fields) and fields out of range (year above
        // `MAX_YEAR`, month, day or minute that no calendar day has).
        (node.is_well_formed() && node.encode() == inode).then(|| node)
    }

    /// Whether the fields are within range for the calendar (not whether the node is in a given tree).
    fn is_well_formed(self) -> bool {
        let year_ok = |y: i32| (0..=MAX_YEAR).contains(&y);
        let month_ok = |y: i32, m: u32| year_ok(y) && (1..=12).contains(&m);
        let day_ok = |y: i32, m: u32, d: u32| month_ok(y, m) && (1..=days_in_month(y, m)).contains(&d);
        match self {
            Node::Root | Node::NocacheDir | Node::Tail => true,
            Node::Year(y) => year_ok(y),
            Node::Month(y, m) => month_ok(y, m),
            Node::Day(y, m, d) => day_ok(y, m, d),
            Node::Minute(y, m, d, i) => day_ok(y, m, d) && i < MINUTES_PER_DAY,
        }
    }

    fn name(self) -> String {
        match self {
            Node::Root => String::new(),
            Node::NocacheDir => NOCACHE_DIR_NAME.to_string(),
            Node::Tail => TAIL_FILE_NAME.to_string(),
            Node::Year(y) => y.to_string(),
            Node::Month(_, m) => format!("{:02}", m),
            Node::Day(_, _, d) => format!("{:02}", d),
            Node::Minute(_, _, _, i) => format!("{:02}-{:02}", i / 60, i % 60),
        }
    }

    /// The type of the node. `None` for a minute file whose time cannot be represented (never the case for
    /// nodes of a `FileTree`, whose years are at most `MAX_YEAR`); never panics.
    fn file_type(self) -> Option<FileType> {
        match self {
            Node::Tail => Some(FileType::Tail),
            Node::Minute(y, m, d, i) => {
                let just_under_one_minute = SignedDuration::new(59, 999_999_999);
                let date = Date::new(
                    i16::try_from(y).ok()?,
                    i8::try_from(m).ok()?,
                    i8::try_from(d).ok()?,
                )
                .ok()?;
                // `Date::at` panics on an hour above 23, so check the minute of the day first.
                let (hour, minute) = (i / 60, i % 60);
                if i >= MINUTES_PER_DAY {
                    return None;
                }
                let start = date.at(i8::try_from(hour).ok()?, i8::try_from(minute).ok()?, 0, 0);
                let start_time = Offset::UTC.to_timestamp(start).ok()?;
                let end_time = start_time.checked_add(just_under_one_minute).ok()?;
                Some(FileType::File(TimeBounds { start_time, end_time }))
            }
            _ => Some(FileType::Directory),
        }
    }

    /// The parent in the normal view. The root, `nocache` and `tail` all have the root as parent.
    fn parent(self) -> Node {
        match self {
            Node::Root | Node::NocacheDir | Node::Tail | Node::Year(_) => Node::Root,
            Node::Month(y, _) => Node::Year(y),
            Node::Day(y, m, _) => Node::Month(y, m),
            Node::Minute(y, m, d, _) => Node::Day(y, m, d),
        }
    }

    /// Whether the node can appear below the `nocache` directory.
    fn in_time_tree(self) -> bool {
        !matches!(self, Node::Root | Node::NocacheDir | Node::Tail)
    }
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Parse exactly two ASCII digits.
fn digits2(bytes: &[u8]) -> Option<u32> {
    match bytes {
        [a @ b'0'..=b'9', b @ b'0'..=b'9'] => Some((a - b'0') as u32 * 10 + (b - b'0') as u32),
        _ => None,
    }
}

/// Parse a year name as printed by `Node::name`: ASCII digits only, no sign, no leading zeros.
fn parse_year(s: &str) -> Option<i32> {
    let bytes = s.as_bytes();
    if bytes.is_empty() || bytes.len() > 7 || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    if bytes.len() > 1 && bytes[0] == b'0' {
        return None;
    }
    s.parse().ok()
}

/// Parse a minute file name `HH-MM` into the minute of the day.
fn parse_minute_of_day(s: &str) -> Option<u32> {
    match s.as_bytes() {
        [h @ .., b'-', m1, m2] if h.len() == 2 => {
            let hour = digits2(h)?;
            let minute = digits2(&[*m1, *m2])?;
            (hour < 24 && minute < 60).then(|| hour * 60 + minute)
        }
        _ => None,
    }
}

#[derive(Clone, Debug)]
pub struct File {
    pub inode: u64,
    pub name: String,
    pub file_type: FileType,
}

impl File {
    pub fn new<T: Into<String>>(inode: u64, name: T, file_type: FileType) -> Self {
        Self {
            inode,
            name: name.into(),
            file_type,
        }
    }

    pub fn is_root(&self) -> bool {
        self.inode == ROOT_INODE
    }
}

/// A node of the tree as seen through a view. Owned: the tree stores nothing, so there is nothing to
/// borrow from.
#[derive(Clone, Debug)]
pub struct FileWithFileKey {
    file: File,
    /// True if this node was reached through the `nocache` directory (reads must bypass the cache).
    nocache: bool,
}

impl FileWithFileKey {
    pub fn file(&self) -> &File {
        &self.file
    }

    /// True if this node was reached through the `nocache` directory (reads must bypass the cache).
    pub fn nocache(&self) -> bool {
        self.nocache
    }

    /// The inode to expose to FUSE for this view of the node. Differs from `file.inode` under `nocache`.
    pub fn inode(&self) -> u64 {
        if self.nocache {
            self.file.inode | NOCACHE_INODE_BIT
        } else {
            self.file.inode
        }
    }
}

/// The virtual file tree. It holds only the first and last year; every node is derived from its inode or
/// path when asked for, so creating it costs nothing and it uses no memory per file.
///
/// Namespace: the root lists one directory per year (`start_year..=end_year`), then `nocache` (which lists
/// the same year directories, flagged `nocache`), then the `tail` file. A year holds months `01`..`12`, a
/// month its days (calendar aware), a day 1440 minute files `HH-MM`.
#[derive(Clone, Debug)]
pub struct FileTree {
    start_year: i32,
    end_year: i32,
}

impl FileTree {
    /// A tree with one directory for each year from `start_year` to `end_year` inclusive.
    pub fn new(start_year: i32, end_year: i32) -> Self {
        assert!(
            (0..=MAX_YEAR).contains(&start_year) && (0..=MAX_YEAR).contains(&end_year),
            "years must be in 0..={}, got {}..={}",
            MAX_YEAR,
            start_year,
            end_year
        );
        Self { start_year, end_year }
    }

    #[cfg(test)]
    fn start_year(&self) -> i32 {
        self.start_year
    }

    #[cfg(test)]
    fn end_year(&self) -> i32 {
        self.end_year
    }

    #[cfg(test)]
    fn get_root(&self) -> FileWithFileKey {
        self.make(Node::Root, false).unwrap()
    }

    #[cfg(test)]
    fn list_root(&self) -> Vec<FileWithFileKey> {
        self.list_children(&self.get_root())
    }

    pub fn get_child_for_inode<T: AsRef<str>>(&self, parent: u64, filename: T) -> Option<FileWithFileKey> {
        let directory = self.get_file_by_inode(parent)?;
        let node = Node::decode(directory.file.inode)?;
        let name = filename.as_ref();
        let child = match node {
            Node::Root => match name {
                NOCACHE_DIR_NAME => Node::NocacheDir,
                TAIL_FILE_NAME => Node::Tail,
                _ => Node::Year(parse_year(name)?),
            },
            Node::NocacheDir => Node::Year(parse_year(name)?),
            Node::Year(y) => Node::Month(y, digits2(name.as_bytes())?),
            Node::Month(y, m) => Node::Day(y, m, digits2(name.as_bytes())?),
            Node::Day(y, m, d) => Node::Minute(y, m, d, parse_minute_of_day(name)?),
            Node::Minute(..) | Node::Tail => return None,
        };
        if !self.contains(child) {
            return None;
        }
        self.make(child, self.child_nocache(&directory, node))
    }

    /// Get a file by the inode exposed to FUSE (see `FileWithFileKey::inode`). Inodes with
    /// `NOCACHE_INODE_BIT` are only valid for nodes below the `nocache` directory.
    pub fn get_file_by_inode(&self, inode: u64) -> Option<FileWithFileKey> {
        let nocache = inode & NOCACHE_INODE_BIT != 0;
        let node = Node::decode(inode & !NOCACHE_INODE_BIT)?;
        if !self.contains(node) || (nocache && !node.in_time_tree()) {
            return None;
        }
        self.make(node, nocache)
    }

    /// List the children of `directory` as seen through the same view (`nocache` or not) as `directory`.
    /// Stable order: years ascending, then `nocache`, then `tail` at the root; numeric order below.
    pub fn list_children(&self, directory: &FileWithFileKey) -> Vec<FileWithFileKey> {
        let node = match Node::decode(directory.file.inode) {
            Some(node) => node,
            None => return vec![],
        };
        let nocache = self.child_nocache(directory, node);
        let nodes: Vec<Node> = match node {
            Node::Root => (self.start_year..=self.end_year)
                .map(Node::Year)
                .chain([Node::NocacheDir, Node::Tail])
                .collect(),
            Node::NocacheDir => (self.start_year..=self.end_year).map(Node::Year).collect(),
            Node::Year(y) => (1..=12).map(|m| Node::Month(y, m)).collect(),
            Node::Month(y, m) => (1..=days_in_month(y, m)).map(|d| Node::Day(y, m, d)).collect(),
            Node::Day(y, m, d) => (0..MINUTES_PER_DAY).map(|i| Node::Minute(y, m, d, i)).collect(),
            Node::Minute(..) | Node::Tail => vec![],
        };
        nodes
            .into_iter()
            .filter_map(|child| self.make(child, nocache))
            .collect()
    }

    /// The parent of a file for `..`: the root is its own parent. View aware: the parent of a year
    /// directory seen through `nocache` is the `nocache` directory, and the parent of the `nocache`
    /// directory is the root.
    pub fn get_parent_in_view(&self, file: &FileWithFileKey) -> FileWithFileKey {
        let node = Node::decode(file.file.inode).unwrap_or(Node::Root);
        // Directories always have a representable type, so `make` cannot fail for a parent.
        let parent = if file.nocache && matches!(node, Node::Year(_)) {
            self.make(Node::NocacheDir, false)
        } else {
            self.make(node.parent(), file.nocache && node.in_time_tree())
        };
        parent.unwrap_or_else(|| FileWithFileKey {
            file: File::new(ROOT_INODE, Node::Root.name(), FileType::Directory),
            nocache: false,
        })
    }

    /// Whether the children of `directory` (decoded as `node`) are seen through `nocache`.
    fn child_nocache(&self, directory: &FileWithFileKey, node: Node) -> bool {
        directory.nocache || node == Node::NocacheDir
    }

    /// Whether `node` exists in this tree.
    fn contains(&self, node: Node) -> bool {
        let year_ok = |y: i32| (self.start_year..=self.end_year).contains(&y);
        let month_ok = |m: u32| (1..=12).contains(&m);
        let day_ok = |y: i32, m: u32, d: u32| month_ok(m) && (1..=days_in_month(y, m)).contains(&d);
        match node {
            Node::Root | Node::NocacheDir | Node::Tail => true,
            Node::Year(y) => year_ok(y),
            Node::Month(y, m) => year_ok(y) && month_ok(m),
            Node::Day(y, m, d) => year_ok(y) && day_ok(y, m, d),
            Node::Minute(y, m, d, i) => year_ok(y) && day_ok(y, m, d) && i < MINUTES_PER_DAY,
        }
    }

    /// The node as seen through a view. `None` if its type cannot be represented, see `Node::file_type`.
    fn make(&self, node: Node, nocache: bool) -> Option<FileWithFileKey> {
        Some(FileWithFileKey {
            file: File::new(node.encode(), node.name(), node.file_type()?),
            nocache,
        })
    }
}

/// The file tree for the years touched by `start_time..=end_time`. Constant time: only the first and last
/// year are stored.
pub fn create_file_tree_for_time_range(start_time: Timestamp, end_time: Timestamp) -> FileTree {
    FileTree::new(utc_year(start_time), utc_year(end_time))
}

/// The calendar year of an instant, in UTC.
fn utc_year(time: Timestamp) -> i32 {
    Offset::UTC.to_datetime(time).year() as i32
}

/// Buffer of formatted, newline terminated lines waiting to be read from the live tail file.
#[derive(Clone, Debug, Default)]
pub struct LineBuffer {
    lines: std::collections::VecDeque<Vec<u8>>,
}

impl LineBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append a formatted line. A trailing `\n` is added.
    pub fn push_line(&mut self, line: &str) {
        let mut bytes = Vec::with_capacity(line.len() + 1);
        bytes.extend_from_slice(line.as_bytes());
        bytes.push(b'\n');
        self.lines.push_back(bytes);
    }

    /// Put bytes previously returned by `take_chunk` back at the front, e.g. when the read they were taken
    /// for was abandoned before the reply was sent. Empty input is ignored.
    pub fn restore(&mut self, chunk: Vec<u8>) {
        if !chunk.is_empty() {
            self.lines.push_front(chunk);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// Take as many whole lines as fit in `size` bytes. If the first line alone is larger than `size`,
    /// take its first `size` bytes and keep the remainder buffered. Returns empty only if the buffer is
    /// empty or `size` is zero.
    pub fn take_chunk(&mut self, size: usize) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(front) = self.lines.front_mut() {
            if out.is_empty() && front.len() > size {
                out.extend(front.drain(..size));
                break;
            }
            if out.len() + front.len() > size {
                break;
            }
            if let Some(line) = self.lines.pop_front() {
                out.extend(line);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use jiff::SignedDuration;
    use jiff::Timestamp;
    use jiff::civil::Date;
    use jiff::tz::Offset;

    use super::MAX_YEAR;
    use super::Node;
    use super::days_in_month;
    use super::is_leap_year;
    use crate::FileTree;
    use crate::FileType;
    use crate::FileWithFileKey;
    use crate::LineBuffer;
    use crate::NOCACHE_DIR_NAME;
    use crate::NOCACHE_INODE_BIT;
    use crate::ROOT_INODE;
    use crate::TAIL_FILE_NAME;
    use crate::TimeBounds;
    use crate::create_file_tree_for_time_range;

    /// The instant of a UTC calendar date and time of day.
    fn utc(year: i16, month: i8, day: i8, hour: i8, minute: i8, second: i8) -> Timestamp {
        Offset::UTC
            .to_timestamp(Date::new(year, month, day).unwrap().at(hour, minute, second, 0))
            .unwrap()
    }

    /// The calendar year of an instant, in UTC, taken from jiff directly (not from `utc_year`).
    fn year_of(time: Timestamp) -> i16 {
        Offset::UTC.to_datetime(time).date().year()
    }

    fn days(days: i64) -> SignedDuration {
        SignedDuration::from_hours(24 * days)
    }

    fn small_tree() -> FileTree {
        let start_time = utc(2020, 1, 1, 0, 0, 0);
        let end_time = utc(2020, 1, 2, 0, 0, 0);
        create_file_tree_for_time_range(start_time, end_time)
    }

    /// Walk `path` from the root through `get_child_for_inode`, as FUSE lookups do.
    fn walk(tree: &FileTree, path: &[&str]) -> Option<FileWithFileKey> {
        let mut current = tree.get_file_by_inode(1)?;
        for name in path {
            current = tree.get_child_for_inode(current.inode(), *name)?;
        }
        Some(current)
    }

    fn names(files: &[FileWithFileKey]) -> Vec<String> {
        files.iter().map(|f| f.file.name.clone()).collect()
    }

    #[test]
    fn root_lists_years_nocache_then_tail() {
        let tree = small_tree();
        assert_eq!(
            names(&tree.list_root()),
            vec!["2020", NOCACHE_DIR_NAME, TAIL_FILE_NAME]
        );
        assert_eq!(tree.get_root().inode(), ROOT_INODE);
        assert!(tree.get_root().file.is_root());
    }

    #[test]
    fn nocache_mirrors_time_tree_and_marks_files() {
        let tree = small_tree();
        let normal = walk(&tree, &["2020", "01", "01", "13-45"]).unwrap();
        let nocache = walk(&tree, &["nocache", "2020", "01", "01", "13-45"]).unwrap();
        assert!(!normal.nocache);
        assert!(nocache.nocache);
        assert_eq!(normal.file.file_type, nocache.file.file_type);
        assert!(matches!(nocache.file.file_type, FileType::File(_)));
        assert_ne!(normal.inode(), nocache.inode());
        assert_eq!(nocache.inode(), normal.inode() | NOCACHE_INODE_BIT);
        // Same structure at every level.
        let normal_day = walk(&tree, &["2020", "01", "02"]).unwrap();
        let nocache_day = walk(&tree, &["nocache", "2020", "01", "02"]).unwrap();
        let n = tree.list_children(&normal_day);
        let c = tree.list_children(&nocache_day);
        assert_eq!(names(&n), names(&c));
        assert_eq!(n.len(), 1440);
        assert!(n.iter().all(|f| !f.nocache));
        assert!(c.iter().all(|f| f.nocache));
        let nocache_dir = walk(&tree, &["nocache"]).unwrap();
        assert_eq!(names(&tree.list_children(&nocache_dir)), vec!["2020"]);
    }

    #[test]
    fn tail_is_absent_under_nocache() {
        let tree = small_tree();
        let nocache_dir = walk(&tree, &["nocache"]).unwrap();
        assert!(
            tree.list_children(&nocache_dir)
                .iter()
                .all(|f| f.file.file_type != FileType::Tail)
        );
        assert!(
            tree.get_child_for_inode(nocache_dir.inode(), TAIL_FILE_NAME)
                .is_none()
        );
        assert!(walk(&tree, &["nocache", NOCACHE_DIR_NAME]).is_none());
        // The tail file and the root are not reachable with the nocache bit either.
        let tail = walk(&tree, &[TAIL_FILE_NAME]).unwrap();
        assert!(tree.get_file_by_inode(tail.inode() | NOCACHE_INODE_BIT).is_none());
        assert!(tree.get_file_by_inode(1 | NOCACHE_INODE_BIT).is_none());
        assert!(
            tree.get_file_by_inode(nocache_dir.inode() | NOCACHE_INODE_BIT)
                .is_none()
        );
    }

    #[test]
    fn parent_resolution_in_both_views() {
        let tree = small_tree();
        let root = tree.get_file_by_inode(1).unwrap();
        let nocache_dir = walk(&tree, &["nocache"]).unwrap();
        assert_eq!(tree.get_parent_in_view(&nocache_dir).inode(), root.inode());
        assert_eq!(tree.get_parent_in_view(&root).inode(), root.inode());

        let nocache_year = walk(&tree, &["nocache", "2020"]).unwrap();
        assert_eq!(
            tree.get_parent_in_view(&nocache_year).inode(),
            nocache_dir.inode()
        );
        let nocache_month = walk(&tree, &["nocache", "2020", "01"]).unwrap();
        assert_eq!(
            tree.get_parent_in_view(&nocache_month).inode(),
            nocache_year.inode()
        );

        let year = walk(&tree, &["2020"]).unwrap();
        assert_eq!(tree.get_parent_in_view(&year).inode(), root.inode());
        let month = walk(&tree, &["2020", "01"]).unwrap();
        assert_eq!(tree.get_parent_in_view(&month).inode(), year.inode());

        let tail = walk(&tree, &["tail"]).unwrap();
        assert_eq!(tree.get_parent_in_view(&tail).inode(), root.inode());
    }

    #[test]
    fn nocache_inode_lookup_roundtrip() {
        let tree = small_tree();
        let f = walk(&tree, &["nocache", "2020", "01", "01", "00-00"]).unwrap();
        let again = tree.get_file_by_inode(f.inode()).unwrap();
        assert!(again.nocache);
        assert_eq!(again.file.inode, f.file.inode);
        // Unknown inodes stay unknown with or without the bit.
        assert!(tree.get_file_by_inode(u64::MAX >> 2).is_none());
        assert!(
            tree.get_file_by_inode(NOCACHE_INODE_BIT | (u64::MAX >> 4))
                .is_none()
        );
        assert!(tree.get_file_by_inode(0).is_none());
        assert!(tree.get_file_by_inode(4).is_none());
        assert!(tree.get_file_by_inode(u64::MAX).is_none());
        assert!(tree.get_file_by_inode(1 << 63 | 1).is_none());
    }

    #[test]
    fn tail_file_is_at_root() {
        let tree = small_tree();
        // The root inode is always 1.
        let tail = tree.get_child_for_inode(1, TAIL_FILE_NAME).unwrap();
        assert_eq!(tail.file.file_type, FileType::Tail);
        assert_eq!(tail.file.name, "tail");
        assert!(
            tree.list_root()
                .iter()
                .any(|f| f.file.file_type == FileType::Tail)
        );
        // Not a directory: no children.
        assert!(tree.get_child_for_inode(tail.inode(), "2020").is_none());
        assert!(tree.list_children(&tail).is_empty());
    }

    // ---- the virtual tree ----

    fn minutes_expected(tree: &FileTree) -> u64 {
        let mut days = 0u64;
        for y in tree.start_year()..=tree.end_year() {
            for m in 1..=12 {
                days += days_in_month(y, m) as u64;
            }
        }
        days * 1440
    }

    type OracleEntry = (String, Option<TimeBounds>);

    /// An independent model of the namespace in depth first order: years, then `nocache` (listing the years
    /// again), then `tail`. It generates jiff civil dates with plain nested loops and shares no code with the
    /// tree (not `days_in_month`, `list_children`, `lookup` or the inode encoding), so it can catch mistakes
    /// in them. Minute bounds are built from civil date times (`HH:MM:00.000000000` and `HH:MM:59.999999999`),
    /// not by adding a duration.
    fn oracle(first_year: i16, last_year: i16) -> impl Iterator<Item = OracleEntry> {
        let view = move |prefix: &'static str| {
            (first_year..=last_year).flat_map(move |year| {
                let months = (1..=12i8).flat_map(move |month| {
                    let mut entries: Vec<OracleEntry> =
                        vec![(format!("{}{}/{:02}", prefix, year, month), None)];
                    let last_day = Date::new(year, month, 1).unwrap().last_of_month().day();
                    for day in 1..=last_day {
                        let date = Date::new(year, month, day).unwrap();
                        let day_path = format!("{}{}/{:02}/{:02}", prefix, year, month, day);
                        entries.push((day_path.clone(), None));
                        for hour in 0..24i8 {
                            for minute in 0..60i8 {
                                let start_time =
                                    Offset::UTC.to_timestamp(date.at(hour, minute, 0, 0)).unwrap();
                                let end_time = Offset::UTC
                                    .to_timestamp(date.at(hour, minute, 59, 999_999_999))
                                    .unwrap();
                                entries.push((
                                    format!("{}/{:02}-{:02}", day_path, hour, minute),
                                    Some(TimeBounds { start_time, end_time }),
                                ));
                            }
                        }
                    }
                    entries
                });
                std::iter::once((format!("{}{}", prefix, year), None)).chain(months)
            })
        };
        view("")
            .chain(std::iter::once(("nocache".to_string(), None)))
            .chain(view("nocache/"))
            .chain(std::iter::once(("tail".to_string(), None)))
    }

    /// Visit every node below `dir` depth first, checking lookup, inode and parent round trips as it goes.
    fn visit_all(
        tree: &FileTree,
        dir: &FileWithFileKey,
        path: &mut String,
        visit: &mut impl FnMut(&str, &FileWithFileKey),
    ) {
        for child in tree.list_children(dir) {
            let len = path.len();
            if !path.is_empty() {
                path.push('/');
            }
            path.push_str(&child.file.name);
            let looked_up = tree.get_child_for_inode(dir.inode(), &child.file.name).unwrap();
            assert_eq!(looked_up.inode(), child.inode(), "{}", path);
            assert_eq!(looked_up.file.file_type, child.file.file_type, "{}", path);
            let by_inode = tree.get_file_by_inode(child.inode()).unwrap();
            assert_eq!(by_inode.file.name, child.file.name, "{}", path);
            assert_eq!(by_inode.nocache, child.nocache, "{}", path);
            assert_eq!(tree.get_parent_in_view(&child).inode(), dir.inode(), "{}", path);
            visit(path, &child);
            if child.file.file_type == FileType::Directory {
                visit_all(tree, &child, path, visit);
            }
            path.truncate(len);
        }
    }

    #[test]
    fn tree_matches_independent_jiff_oracle_for_2023_2024() {
        // 2023 (normal) and 2024 (leap): covers the year boundary and Feb 29. The window itself only
        // decides the years.
        let start = utc(2023, 6, 1, 0, 0, 0);
        let end = utc(2024, 6, 1, 0, 0, 0);
        let tree = create_file_tree_for_time_range(start, end);
        assert_eq!((tree.start_year(), tree.end_year()), (2023, 2024));
        let mut expected = oracle(2023, 2024);
        let mut count = 0usize;
        let mut inodes = HashSet::new();
        let root = tree.get_root();
        visit_all(&tree, &root, &mut String::new(), &mut |path, file| {
            let (expected_path, expected_bounds) =
                expected.next().expect("tree has more nodes than the oracle");
            // Full ordered path list, in both views.
            assert_eq!(path, expected_path);
            assert_eq!(file.nocache, path.starts_with("nocache/"));
            match (&file.file.file_type, expected_bounds) {
                (FileType::File(b), Some(e)) => assert_eq!(*b, e, "{}", path),
                (FileType::Directory, None) | (FileType::Tail, None) => {}
                other => panic!("{}: {:?}", path, other),
            }
            // Unique inodes across both views.
            assert!(inodes.insert(file.inode()), "duplicate inode for {}", path);
            count += 1;
        });
        assert!(expected.next().is_none(), "oracle has more nodes than the tree");
        // Per view: 2 years + 24 months + 731 days + 731 * 1440 minute files; plus `nocache` and `tail`.
        assert_eq!(count, 2 * (2 + 24 + 731 + 731 * 1440) + 2);
        assert_eq!(minutes_expected(&tree), 731 * 1440);
        assert!(!inodes.contains(&ROOT_INODE));
    }

    #[test]
    fn default_window_has_the_old_node_count() {
        // A 365 day window crossing two calendar years (2025, 2026): 730 days.
        let end = utc(2026, 12, 12, 7, 0, 0);
        let start = end - days(365);
        let tree = create_file_tree_for_time_range(start, end);
        assert_eq!((tree.start_year(), tree.end_year()), (2025, 2026));
        let mut count = 1u64; // root
        let mut minutes = 0u64;
        let mut days = 0u64;
        let root = tree.get_root();
        // Count the normal view and the `tail`/`nocache` entries; the nocache view mirrors the years.
        visit_all(&tree, &root, &mut String::new(), &mut |path, file| {
            if path.starts_with("nocache/") {
                return;
            }
            count += 1;
            match (&file.file.file_type, path.matches('/').count()) {
                (FileType::File(_), _) => minutes += 1,
                (FileType::Directory, 2) => days += 1,
                _ => {}
            }
        });
        assert_eq!(days, 730);
        assert_eq!(minutes, 730 * 1440);
        assert_eq!(minutes, minutes_expected(&tree));
        // root + 2 years + 24 months + 730 days + minute files + `nocache` + `tail`
        assert_eq!(count, 1 + 2 + 24 + 730 + 730 * 1440 + 2);
    }

    #[test]
    fn month_and_day_counts_for_ranges() {
        for &(start_year, end_year) in &[
            (2023, 2023),
            (2024, 2024),
            (2023, 2025),
            (1999, 2001),
            (1900, 1900),
            (2000, 2000),
        ] {
            let tree = FileTree::new(start_year, end_year);
            let years = tree.list_root();
            assert_eq!(years.len() as i32, end_year - start_year + 1 + 2);
            for (n, year) in years
                .iter()
                .take((end_year - start_year + 1) as usize)
                .enumerate()
            {
                let y = start_year + n as i32;
                assert_eq!(year.file.name, y.to_string());
                let months = tree.list_children(year);
                assert_eq!(
                    names(&months),
                    (1..=12).map(|m| format!("{:02}", m)).collect::<Vec<_>>()
                );
                let mut total_days = 0;
                for (m, month) in months.iter().enumerate() {
                    let days = tree.list_children(month);
                    let m = m as u32 + 1;
                    let expected = match m {
                        2 if is_leap_year(y) => 29,
                        2 => 28,
                        4 | 6 | 9 | 11 => 30,
                        _ => 31,
                    };
                    assert_eq!(days.len() as u32, expected, "{}-{}", y, m);
                    assert_eq!(days.first().unwrap().file.name, "01");
                    assert_eq!(days.last().unwrap().file.name, format!("{:02}", expected));
                    total_days += days.len();
                    for day in [days.first().unwrap(), days.last().unwrap()] {
                        let minutes = tree.list_children(day);
                        assert_eq!(minutes.len(), 1440);
                        assert_eq!(minutes[0].file.name, "00-00");
                        assert_eq!(minutes[1439].file.name, "23-59");
                        let sorted = {
                            let mut v = names(&minutes);
                            v.sort();
                            v
                        };
                        assert_eq!(sorted, names(&minutes), "stable, sorted order");
                    }
                }
                assert_eq!(total_days, if is_leap_year(y) { 366 } else { 365 }, "{}", y);
            }
        }
        assert!(is_leap_year(2024) && is_leap_year(2000) && !is_leap_year(1900) && !is_leap_year(2023));
    }

    #[test]
    fn minute_bounds_are_one_minute_in_utc() {
        let tree = FileTree::new(2024, 2024);
        let f = walk(&tree, &["2024", "02", "29", "23-59"]).unwrap();
        match f.file.file_type {
            FileType::File(b) => {
                assert_eq!(b.start_time, utc(2024, 2, 29, 23, 59, 0));
                assert_eq!(
                    b.end_time,
                    Offset::UTC
                        .to_timestamp(Date::new(2024, 2, 29).unwrap().at(23, 59, 59, 999_999_999))
                        .unwrap()
                );
            }
            other => panic!("{:?}", other),
        }
        assert!(walk(&tree, &["2024", "02", "30"]).is_none());
    }

    fn minute_bounds(tree: &FileTree, path: &[&str]) -> TimeBounds {
        match walk(tree, path).unwrap().file.file_type {
            FileType::File(b) => b,
            other => panic!("{:?}", other),
        }
    }

    /// Whole milliseconds since the epoch, floored (as `cwl_lib::timestamp_millis`).
    fn floor_millis(time: Timestamp) -> i128 {
        time.as_nanosecond().div_euclid(1_000_000)
    }

    #[test]
    fn minute_end_bound_across_midnight_month_and_year_end() {
        let tree = FileTree::new(2023, 2024);
        // (path of the last minute of a day, path of the first minute of the next day)
        let cases: [([&str; 4], [&str; 4]); 4] = [
            (["2023", "12", "31", "23-59"], ["2024", "01", "01", "00-00"]),
            (["2024", "02", "28", "23-59"], ["2024", "02", "29", "00-00"]),
            (["2024", "02", "29", "23-59"], ["2024", "03", "01", "00-00"]),
            (["2023", "06", "30", "23-59"], ["2023", "07", "01", "00-00"]),
        ];
        for (last, next) in cases {
            let b = minute_bounds(&tree, &last);
            let n = minute_bounds(&tree, &next);
            assert_eq!(
                (b.end_time - b.start_time).as_nanos(),
                59_999_999_999,
                "{:?}",
                last
            );
            assert_eq!(
                n.start_time.as_nanosecond() - b.end_time.as_nanosecond(),
                1,
                "{:?} -> {:?}",
                last,
                next
            );
            assert_eq!(
                floor_millis(b.end_time),
                floor_millis(b.start_time) + 59_999,
                "{:?}",
                last
            );
        }
        // Explicit calendar values.
        let b = minute_bounds(&tree, &["2023", "12", "31", "23-59"]);
        assert_eq!(b.start_time, utc(2023, 12, 31, 23, 59, 0));
        assert_eq!(
            b.end_time,
            Offset::UTC
                .to_timestamp(Date::new(2023, 12, 31).unwrap().at(23, 59, 59, 999_999_999))
                .unwrap()
        );
    }

    #[test]
    fn consecutive_minutes_are_contiguous_within_a_day() {
        let tree = FileTree::new(2024, 2024);
        let mut previous: Option<TimeBounds> = None;
        for h in 0..24 {
            for m in 0..60 {
                let name = format!("{:02}-{:02}", h, m);
                let b = minute_bounds(&tree, &["2024", "02", "29", &name]);
                assert_eq!((b.end_time - b.start_time).as_nanos(), 59_999_999_999);
                if let Some(p) = previous {
                    assert_eq!(b.start_time.as_nanosecond() - p.end_time.as_nanosecond(), 1);
                }
                previous = Some(b);
            }
        }
    }

    #[test]
    fn inode_encoding_round_trips() {
        let mut seen = HashSet::new();
        let mut check = |node: Node| {
            let inode = node.encode();
            assert_eq!(Node::decode(inode), Some(node), "{:?}", node);
            assert_eq!(inode & NOCACHE_INODE_BIT, 0);
            assert!(seen.insert(inode), "duplicate inode {:?}", node);
        };
        check(Node::Root);
        check(Node::NocacheDir);
        check(Node::Tail);
        for y in [0, 1, 1970, 2024, 2025, MAX_YEAR - 1, MAX_YEAR] {
            check(Node::Year(y));
            for m in 1..=12 {
                check(Node::Month(y, m));
                for d in 1..=days_in_month(y, m) {
                    check(Node::Day(y, m, d));
                }
                // Minute files of the first and the last day of the month.
                for d in [1, days_in_month(y, m)] {
                    for i in 0..1440 {
                        check(Node::Minute(y, m, d, i));
                    }
                }
            }
        }
        assert_eq!(Node::Root.encode(), 1);
        // Garbage does not decode.
        for inode in [
            0u64,
            4,
            5,
            5 << 41,
            7 << 41,
            1 << 41 | 1 << 16,
            2 << 41 | 1 << 11,
            1 << 63,
            u64::MAX,
        ] {
            assert_eq!(Node::decode(inode), None, "{:#x}", inode);
        }
    }

    #[test]
    fn tree_inodes_are_stable_and_distinct() {
        let tree = FileTree::new(2023, 2024);
        let a = walk(&tree, &["2024", "02", "29", "12-34"]).unwrap();
        let b = walk(&tree, &["2024", "02", "29", "12-34"]).unwrap();
        assert_eq!(a.inode(), b.inode());
        let other = walk(&tree, &["2023", "02", "28", "12-34"]).unwrap();
        assert_ne!(a.inode(), other.inode());
        // The same tree built twice gives the same inodes.
        let tree2 = FileTree::new(2023, 2024);
        assert_eq!(
            walk(&tree2, &["2024", "02", "29", "12-34"]).unwrap().inode(),
            a.inode()
        );
    }

    #[test]
    fn invalid_names_are_rejected() {
        let tree = FileTree::new(2025, 2026);
        let bad: &[&[&str]] = &[
            &["2024"],
            &["2027"],
            &["02025"],
            &["+2025"],
            &["-2025"],
            &[" 2025"],
            &["2025 "],
            &["2025\n"],
            &["２０２５"],
            &["2025x"],
            &[""],
            &["tail "],
            &["Tail"],
            &["nocache/"],
            &["2025", "00"],
            &["2025", "13"],
            &["2025", "1"],
            &["2025", "001"],
            &["2025", "+1"],
            &["2025", " 1"],
            &["2025", "1 "],
            &["2025", "０１"],
            &["2025", "02", "29"],
            &["2025", "02", "30"],
            &["2025", "04", "31"],
            &["2025", "01", "00"],
            &["2025", "01", "32"],
            &["2025", "01", "+5"],
            &["2025", "01", "1"],
            &["2025", "01", "01", "24-00"],
            &["2025", "01", "01", "00-60"],
            &["2025", "01", "01", "0-00"],
            &["2025", "01", "01", "00-0"],
            &["2025", "01", "01", "0000"],
            &["2025", "01", "01", "00:00"],
            &["2025", "01", "01", "00-00x"],
            &["2025", "01", "01", " 0-00"],
            &["2025", "01", "01", "+1-00"],
            &["2025", "01", "01", "00-+1"],
            &["2025", "01", "01", "００-００"],
            &["2025", "01", "01", "00-00", "x"],
            &["tail", "2025"],
            &["nocache", "tail"],
            &["nocache", "nocache"],
            &["nocache", "2024"],
            &["nocache", "2025", "02", "29"],
            &["nocache", "2025", "01", "01", "24-00"],
        ];
        for path in bad {
            assert!(walk(&tree, path).is_none(), "{:?} must not exist", path);
        }
        let good: &[&[&str]] = &[
            &["2025"],
            &["2026", "12", "31", "23-59"],
            &["nocache", "2026", "12", "31", "23-59"],
            &["2025", "02", "28"],
            &["tail"],
        ];
        for path in good {
            assert!(walk(&tree, path).is_some(), "{:?} must exist", path);
        }
        // Non UTF-8 style odd bytes are lossily converted by the caller; make sure replacement chars fail.
        assert!(walk(&tree, &["\u{fffd}"]).is_none());
        // The leap day exists only in leap years.
        assert!(walk(&FileTree::new(2024, 2024), &["2024", "02", "29"]).is_some());
        assert!(walk(&FileTree::new(2100, 2100), &["2100", "02", "29"]).is_none());
        assert!(walk(&FileTree::new(2000, 2000), &["2000", "02", "29"]).is_some());
    }

    #[test]
    fn files_have_no_children_and_inodes_out_of_range_are_unknown() {
        let tree = FileTree::new(2025, 2025);
        let minute = walk(&tree, &["2025", "01", "01", "00-00"]).unwrap();
        assert!(tree.get_child_for_inode(minute.inode(), "00-00").is_none());
        assert!(tree.list_children(&minute).is_empty());
        let other = FileTree::new(2026, 2026);
        assert!(other.get_file_by_inode(minute.inode()).is_none());
        assert!(
            other
                .get_file_by_inode(minute.inode() | NOCACHE_INODE_BIT)
                .is_none()
        );
        assert!(tree.get_child_for_inode(0xdead_beef, "2025").is_none());
        // Day 31 of a 30 day month encodes fine but does not exist.
        assert!(tree.get_file_by_inode(Node::Day(2025, 4, 31).encode()).is_none());
        assert!(tree.get_file_by_inode(Node::Month(2025, 13).encode()).is_none());
    }

    #[test]
    fn nocache_flag_propagates_below_nocache_only() {
        let tree = FileTree::new(2024, 2024);
        for (path, expected) in [
            (vec!["2024"], false),
            (vec!["2024", "05", "05", "05-05"], false),
            (vec!["nocache"], false),
            (vec!["nocache", "2024"], true),
            (vec!["nocache", "2024", "05"], true),
            (vec!["nocache", "2024", "05", "05"], true),
            (vec!["nocache", "2024", "05", "05", "05-05"], true),
            (vec!["tail"], false),
        ] {
            assert_eq!(walk(&tree, &path).unwrap().nocache, expected, "{:?}", path);
        }
        // Tail exists only at the root.
        let mut tails = 0;
        let root = tree.get_root();
        let skip_minutes = |p: &str| p.matches('/').count() >= 3;
        visit_all(
            &FileTree::new(2024, 2024),
            &root,
            &mut String::new(),
            &mut |path, file| {
                if skip_minutes(path) {
                    return;
                }
                if file.file.file_type == FileType::Tail {
                    tails += 1;
                    assert_eq!(path, "tail");
                }
            },
        );
        assert_eq!(tails, 1);
    }

    #[test]
    fn list_children_is_stable() {
        let tree = FileTree::new(2024, 2025);
        let a = names(&tree.list_root());
        let b = names(&tree.list_root());
        assert_eq!(a, b);
        assert_eq!(a, vec!["2024", "2025", "nocache", "tail"]);
        assert_eq!(
            tree.list_root().iter().map(|f| f.inode()).collect::<Vec<_>>(),
            tree.list_root().iter().map(|f| f.inode()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn year_boundaries_follow_the_window() {
        let end = utc(2026, 1, 1, 0, 0, 0);
        let tree = create_file_tree_for_time_range(end - days(365), end);
        assert_eq!((tree.start_year(), tree.end_year()), (2025, 2026));
        assert_eq!(year_of(end), 2026);
        // Future days of the end year exist, as they always have.
        assert!(walk(&tree, &["2026", "12", "31", "23-59"]).is_some());
        assert!(walk(&tree, &["2024", "12", "31"]).is_none());
        assert!(walk(&tree, &["2027"]).is_none());
        // Single year window.
        let t = create_file_tree_for_time_range(utc(2024, 2, 1, 0, 0, 0), utc(2024, 2, 2, 0, 0, 0));
        assert_eq!(names(&t.list_root()), vec!["2024", "nocache", "tail"]);
    }

    #[test]
    fn creating_the_default_tree_is_fast() {
        let end_time = Timestamp::now();
        let start = std::time::Instant::now();
        let tree = create_file_tree_for_time_range(end_time - days(365), end_time);
        assert!(
            start.elapsed() < std::time::Duration::from_millis(100),
            "{:?}",
            start.elapsed()
        );
        assert!(std::mem::size_of::<FileTree>() <= 16);
        assert!(!tree.list_root().is_empty());
    }

    // ---- limits and rejection of malformed inodes ----

    #[test]
    fn max_year_is_the_last_entirely_representable_jiff_year_and_the_whole_last_year_is_constructible() {
        // jiff dates reach year 9999, but instants stop at 9999-12-30T22:00:00.999999999Z, so the last year
        // of a tree is 9998, which fits the 21 bit year field.
        assert_eq!(MAX_YEAR, i32::from(Date::MAX.year()) - 1);
        assert!(MAX_YEAR < 1 << super::YEAR_BITS);
        let max_year = MAX_YEAR as i16;
        assert!(
            Offset::UTC
                .to_timestamp(Date::new(max_year, 12, 31).unwrap().at(23, 59, 59, 999_999_999))
                .is_ok()
        );
        assert!(
            Offset::UTC
                .to_timestamp(Date::new(max_year + 1, 12, 31).unwrap().at(23, 59, 59, 0))
                .is_err()
        );
        assert!(
            Offset::UTC
                .to_timestamp(Date::new(max_year + 1, 1, 1).unwrap().at(0, 0, 0, 0))
                .is_ok()
        );
        // The last minute of the last year has bounds.
        let last = Node::Minute(MAX_YEAR, 12, 31, 1439).file_type().unwrap();
        match last {
            FileType::File(b) => {
                assert_eq!(year_of(b.start_time), max_year);
                assert_eq!(
                    b.end_time.duration_since(b.start_time),
                    SignedDuration::new(59, 999_999_999)
                );
            }
            other => panic!("{:?}", other),
        }
        // Beyond what a jiff instant can represent there is no type, and no panic: the end of year 9999 and
        // years above 9999 or below `i16`.
        assert!(Node::Minute(MAX_YEAR + 1, 12, 31, 1439).file_type().is_none());
        assert!(Node::Minute(MAX_YEAR + 1, 1, 1, 0).file_type().is_some());
        assert!(Node::Minute(10_000, 1, 1, 0).file_type().is_none());
        assert!(Node::Minute(i32::MAX, 1, 1, 0).file_type().is_none());
        assert!(Node::Minute(-1, 1, 1, 0).file_type().is_some());
        assert!(Node::Minute(i32::MIN, 1, 1, 0).file_type().is_none());
        assert!(Node::Minute(2025, 2, 30, 0).file_type().is_none());
        assert!(Node::Minute(2025, 1, 1, 1440).file_type().is_none());
        assert!(Node::Minute(2025, 13, 1, 0).file_type().is_none());
        assert!(Node::Minute(2025, 0, 1, 0).file_type().is_none());
        assert!(Node::Minute(2025, 1, 0, 0).file_type().is_none());
        assert!(
            Node::Minute(2025, u32::MAX, u32::MAX, u32::MAX)
                .file_type()
                .is_none()
        );
    }

    #[test]
    fn tree_up_to_max_year_can_be_looked_up_and_listed_without_panicking() {
        let tree = FileTree::new(0, MAX_YEAR);
        let last = MAX_YEAR.to_string();
        for view in [&[][..], &["nocache"][..]] {
            let at = |rest: &[&str]| {
                let mut path: Vec<&str> = view.to_vec();
                path.push(&last);
                path.extend_from_slice(rest);
                walk(&tree, &path)
            };
            let year = at(&[]).unwrap();
            assert_eq!(tree.list_children(&year).len(), 12);
            let december = at(&["12"]).unwrap();
            assert_eq!(tree.list_children(&december).len(), 31);
            let day = at(&["12", "31"]).unwrap();
            let minutes = tree.list_children(&day);
            assert_eq!(minutes.len(), 1440);
            assert_eq!(minutes[1439].file.name, "23-59");
            let file = at(&["12", "31", "23-59"]).unwrap();
            assert!(matches!(file.file.file_type, FileType::File(_)));
            assert_eq!(
                tree.get_file_by_inode(file.inode()).unwrap().inode(),
                file.inode()
            );
            assert_eq!(tree.get_parent_in_view(&file).inode(), day.inode());
            // The first year too.
            assert!(walk(&tree, &["0", "02", "29", "00-00"]).is_some());
        }
        let root = tree.get_root();
        assert_eq!(tree.list_children(&root).len(), MAX_YEAR as usize + 1 + 2);
        // Years above the limit do not exist, even though their bits fit the inode.
        assert!(walk(&tree, &[&(MAX_YEAR + 1).to_string()]).is_none());
        assert!(
            tree.get_file_by_inode(super::pack(1, MAX_YEAR + 1, 0, 0, 0))
                .is_none()
        );
        assert!(
            tree.get_file_by_inode(super::pack(4, MAX_YEAR + 1, 1, 1, 0))
                .is_none()
        );
        assert!(
            tree.get_file_by_inode(super::pack(1, (1 << super::YEAR_BITS) - 1, 0, 0, 0))
                .is_none()
        );
    }

    #[test]
    #[should_panic(expected = "years must be in")]
    fn tree_rejects_end_year_above_max_year() {
        FileTree::new(0, MAX_YEAR + 1);
    }

    #[test]
    #[should_panic(expected = "years must be in")]
    fn tree_rejects_start_year_above_max_year() {
        FileTree::new(MAX_YEAR + 1, MAX_YEAR + 1);
    }

    #[test]
    #[should_panic(expected = "years must be in")]
    fn tree_rejects_negative_years() {
        FileTree::new(-1, 5);
    }

    /// Both the decoder and the tree must refuse the inode, with and without the `nocache` bit.
    fn assert_rejected(tree: &FileTree, inode: u64, what: &str) {
        assert_eq!(Node::decode(inode), None, "{} decode {:#x}", what, inode);
        assert!(
            tree.get_file_by_inode(inode).is_none(),
            "{} lookup {:#x}",
            what,
            inode
        );
        assert!(
            tree.get_file_by_inode(inode | NOCACHE_INODE_BIT).is_none(),
            "{} nocache lookup {:#x}",
            what,
            inode
        );
    }

    #[test]
    fn minute_of_day_at_or_above_1440_is_rejected() {
        let tree = FileTree::new(2024, 2024);
        for minute in [1440, 1441, 2000, 2047] {
            assert_rejected(&tree, super::pack(4, 2024, 1, 1, minute), "minute");
        }
        assert!(tree.get_file_by_inode(super::pack(4, 2024, 1, 1, 1439)).is_some());
    }

    #[test]
    fn invalid_days_are_rejected() {
        let tree = FileTree::new(2023, 2024);
        // Day 0 at depth 3 and 4.
        assert_rejected(&tree, super::pack(3, 2024, 1, 0, 0), "day 0");
        assert_rejected(&tree, super::pack(4, 2024, 1, 0, 0), "day 0 minute");
        // February: leap year has 29, others 28.
        for (year, last) in [(2024, 29), (2023, 28)] {
            for day in last + 1..=31 {
                assert_rejected(&tree, super::pack(3, year, 2, day, 0), "feb day");
                assert_rejected(&tree, super::pack(4, year, 2, day, 0), "feb day minute");
            }
            assert!(tree.get_file_by_inode(super::pack(3, year, 2, last, 0)).is_some());
            assert!(
                tree.get_file_by_inode(super::pack(4, year, 2, last, 1439))
                    .is_some()
            );
        }
        // Day 31 of 30 day months.
        for month in [4, 6, 9, 11] {
            assert_rejected(&tree, super::pack(3, 2024, month, 31, 0), "day 31");
            assert_rejected(&tree, super::pack(4, 2024, month, 31, 5), "day 31 minute");
            assert!(
                tree.get_file_by_inode(super::pack(3, 2024, month, 30, 0))
                    .is_some()
            );
        }
        for month in [1, 3, 5, 7, 8, 10, 12] {
            assert!(
                tree.get_file_by_inode(super::pack(3, 2024, month, 31, 0))
                    .is_some()
            );
        }
    }

    #[test]
    fn invalid_months_are_rejected() {
        let tree = FileTree::new(2024, 2024);
        for month in [0, 13, 14, 15] {
            assert_rejected(&tree, super::pack(2, 2024, month, 0, 0), "month");
            assert_rejected(&tree, super::pack(3, 2024, month, 1, 0), "month day");
            assert_rejected(&tree, super::pack(4, 2024, month, 1, 0), "month minute");
        }
        // A month number at the year level is a stray bit.
        assert_rejected(&tree, super::pack(1, 2024, 1, 0, 0), "month at year level");
    }

    #[test]
    fn stray_bits_in_unused_fields_are_rejected_at_every_depth() {
        let tree = FileTree::new(2024, 2024);
        // (valid inode, unused bit range per depth)
        let cases = [
            (super::pack(1, 2024, 0, 0, 0), 0..super::MONTH_SHIFT + 4), // below the year: month, day, minute
            (super::pack(2, 2024, 3, 0, 0), 0..super::MONTH_SHIFT),     // day and minute
            (super::pack(3, 2024, 3, 7, 0), 0..super::DAY_SHIFT),       // minute
        ];
        for (inode, bits) in cases {
            assert!(tree.get_file_by_inode(inode).is_some(), "{:#x}", inode);
            for bit in bits {
                // A set bit in the used part of a lower field is only unused if the field is above the
                // node's depth; skip bits that belong to the node itself.
                let flipped = inode ^ (1 << bit);
                let belongs_to_node = match Node::decode(inode).unwrap() {
                    Node::Year(_) => false,
                    Node::Month(..) => (super::MONTH_SHIFT..super::MONTH_SHIFT + 4).contains(&bit),
                    Node::Day(..) => {
                        (super::DAY_SHIFT..super::DAY_SHIFT + 5).contains(&bit)
                            || (super::MONTH_SHIFT..super::MONTH_SHIFT + 4).contains(&bit)
                    }
                    _ => unreachable!(),
                };
                if belongs_to_node {
                    continue;
                }
                assert_rejected(&tree, flipped, &format!("stray bit {}", bit));
            }
        }
        // Depth 4 uses every field; the depth bits themselves are covered below.
    }

    #[test]
    fn bit_63_and_unknown_depths_are_rejected() {
        let tree = FileTree::new(2024, 2024);
        let valid = [
            ROOT_INODE,
            super::pack(1, 2024, 0, 0, 0),
            super::pack(2, 2024, 3, 0, 0),
            super::pack(3, 2024, 3, 7, 0),
            super::pack(4, 2024, 3, 7, 100),
        ];
        for inode in valid {
            assert!(tree.get_file_by_inode(inode).is_some(), "{:#x}", inode);
            assert_rejected(&tree, inode | 1 << 63, "bit 63");
            assert_rejected(&tree, inode | NOCACHE_INODE_BIT | 1 << 63, "bits 62 and 63");
        }
        // Depths 5 to 7 (and every higher bit up to 61).
        for depth in 5..=7u64 {
            assert_rejected(
                &tree,
                depth << super::DEPTH_SHIFT | (2024 << super::YEAR_SHIFT),
                "depth",
            );
            assert_rejected(&tree, super::pack(depth, 2024, 3, 7, 100), "depth");
        }
        for bit in 44..=61 {
            assert_rejected(&tree, super::pack(1, 2024, 0, 0, 0) | 1 << bit, "high bit");
        }
        // Bit 62 alone is the nocache flag: valid on time tree nodes, never part of the node itself.
        assert_eq!(
            Node::decode(NOCACHE_INODE_BIT | super::pack(1, 2024, 0, 0, 0)),
            None
        );
        assert!(
            tree.get_file_by_inode(NOCACHE_INODE_BIT | super::pack(1, 2024, 0, 0, 0))
                .is_some()
        );
    }

    #[test]
    fn reserved_depth_0_inodes_are_only_root_nocache_and_tail() {
        let tree = FileTree::new(2024, 2024);
        for inode in [1, 2, 3] {
            assert!(Node::decode(inode).is_some());
            assert!(tree.get_file_by_inode(inode).is_some());
        }
        for inode in (0..=0x7FFu64).chain([
            0x800,
            1 << 11 | 1,
            1 << 16 | 1,
            1 << 20 | 2,
            2024 << 20 | 3,
            (1 << 41) - 1,
        ]) {
            if (1..=3).contains(&inode) {
                continue;
            }
            assert_rejected(&tree, inode, "reserved");
        }
        // Reserved inodes never collide with tree inodes, with or without the nocache bit.
        for inode in [
            super::pack(1, 0, 0, 0, 0),
            super::pack(2, 0, 1, 0, 0),
            super::pack(3, 0, 1, 1, 0),
            super::pack(4, 0, 1, 1, 0),
        ] {
            assert!(inode > 3);
        }
    }

    #[test]
    fn line_buffer_packs_whole_lines() {
        let mut b = LineBuffer::new();
        b.push_line("aaa");
        b.push_line("bb");
        b.push_line("c");
        assert_eq!(b.take_chunk(7), b"aaa\nbb\n");
        assert_eq!(b.take_chunk(100), b"c\n");
        assert!(b.is_empty());
        assert!(b.take_chunk(100).is_empty());
    }

    #[test]
    fn line_buffer_splits_oversized_line() {
        let mut b = LineBuffer::new();
        b.push_line("abcdefgh");
        b.push_line("z");
        assert_eq!(b.take_chunk(4), b"abcd");
        assert_eq!(b.take_chunk(4), b"efgh");
        // The remainder ("\n") is packed together with following whole lines that fit.
        assert_eq!(b.take_chunk(4), b"\nz\n");
        assert!(b.is_empty());
    }

    #[test]
    fn line_buffer_remainder_joins_following_lines() {
        let mut b = LineBuffer::new();
        b.push_line("abcdef");
        b.push_line("g");
        assert_eq!(b.take_chunk(5), b"abcde");
        assert_eq!(b.take_chunk(10), b"f\ng\n");
    }

    #[test]
    fn line_buffer_restore_puts_chunk_back_in_order() {
        let mut b = LineBuffer::new();
        b.push_line("aaa");
        b.push_line("bb");
        b.push_line("c");
        let chunk = b.take_chunk(7);
        assert_eq!(chunk, b"aaa\nbb\n");
        b.restore(chunk);
        b.restore(Vec::new());
        assert_eq!(b.take_chunk(100), b"aaa\nbb\nc\n");
        assert!(b.is_empty());
    }

    #[test]
    fn line_buffer_restore_of_partial_line_keeps_remainder_after_it() {
        let mut b = LineBuffer::new();
        b.push_line("abcdef");
        let chunk = b.take_chunk(4);
        b.restore(chunk);
        assert_eq!(b.take_chunk(100), b"abcdef\n");
        // Restoring into an empty buffer makes it non-empty again.
        let mut e = LineBuffer::new();
        e.restore(b"x".to_vec());
        assert!(!e.is_empty());
    }

    #[test]
    fn line_buffer_never_empty_when_data_available() {
        let mut b = LineBuffer::new();
        b.push_line("abc");
        assert_eq!(b.take_chunk(1), b"a");
        assert!(!b.take_chunk(1).is_empty());
    }
}
