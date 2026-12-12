/*
 * Copyright Kitten Cat LLC. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0.
 */

 #[macro_use]
extern crate derivative;

use std::collections::BTreeMap;
use std::collections::HashMap;

use chrono::DateTime;
use chrono::Datelike;
use chrono::Duration;
use chrono::TimeZone;
use chrono::Utc;
use slotmap::new_key_type;
use slotmap::SlotMap;

#[derive(Clone, Debug, Eq, PartialEq, Hash, Copy)]
pub struct TimeBounds {
    pub start_time: DateTime<Utc>,
    pub end_time: DateTime<Utc>,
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
/// subtree shares its nodes with the normal time tree (so it costs no extra memory), but FUSE identifies a
/// path by inode, so the same node is exposed under a second inode: `node.inode | NOCACHE_INODE_BIT`.
pub const NOCACHE_INODE_BIT: u64 = 1 << 62;

new_key_type! {
    pub struct FileKey;
}

#[derive(Derivative)]
#[derivative(Clone, Debug)]
pub struct File {
    pub inode: u64,
    pub name: String,
    pub file_type: FileType,

    #[derivative(Debug = "ignore")]
    pub parent: Option<FileKey>,

    /// Map name of child to FileKey. You cannot have duplicate names in a directory.
    #[derivative(Debug = "ignore")]
    pub children: BTreeMap<String, FileKey>,
}

impl File {
    pub fn new<T: Into<String>>(
        inode: u64,
        name: T,
        file_type: FileType,
        parent: Option<FileKey>,
    ) -> Self {
        Self {
            inode,
            name: name.into(),
            file_type,
            parent,
            children: BTreeMap::new(),
        }
    }

    pub fn is_root(&self) -> bool {
        self.parent.is_none()
    }
}

#[derive(Clone, Debug)]
pub struct FileWithFileKey<'a> {
    pub file: &'a File,
    pub file_key: FileKey,
    /// True if this node was reached through the `nocache` directory (reads must bypass the cache).
    pub nocache: bool,
}

impl<'a> FileWithFileKey<'a> {
    /// The inode to expose to FUSE for this view of the node. Differs from `file.inode` under `nocache`.
    pub fn inode(&self) -> u64 {
        if self.nocache {
            self.file.inode | NOCACHE_INODE_BIT
        } else {
            self.file.inode
        }
    }
}

impl<'a> Into<FileKey> for &FileWithFileKey<'a> {
    fn into(self) -> FileKey {
        self.file_key
    }
}

#[derive(Clone, Debug)]
pub struct FileTree {
    sm: SlotMap<FileKey, File>,
    root: Option<FileKey>,
    nocache_dir: Option<FileKey>,
    current_inode: u64,
    inode_to_file_key: HashMap<u64, FileKey>,
}

impl FileTree {
    pub fn new(expected_number_of_files: usize) -> Self {
        let mut file_tree = Self {
            sm: SlotMap::with_capacity_and_key(expected_number_of_files),
            root: None,
            nocache_dir: None,

            // Must be 1, this is the root inode.
            current_inode: 1,

            inode_to_file_key: HashMap::with_capacity(expected_number_of_files),
        };
        let root = file_tree.create_directory("", None);
        file_tree.root = Some(root);
        file_tree
    }

    pub fn create_file<T: Into<String>>(
        &mut self,
        name: T,
        time_bounds: TimeBounds,
        parent: Option<FileKey>,
    ) -> FileKey {
        self._create_file(name, FileType::File(time_bounds), parent)
    }

    /// Create the special live tail file, named `TAIL_FILE_NAME`, in `parent`.
    pub fn create_tail_file(&mut self, parent: Option<FileKey>) -> FileKey {
        self._create_file(TAIL_FILE_NAME, FileType::Tail, parent)
    }

    pub fn create_directory<T: Into<String>>(
        &mut self,
        name: T,
        parent: Option<FileKey>,
    ) -> FileKey {
        self._create_file(name, FileType::Directory, parent)
    }

    /// Create the root level `nocache` directory. Call `link_nocache_dir` once the year directories exist.
    pub fn create_nocache_dir(&mut self) -> FileKey {
        let key = self.create_directory(NOCACHE_DIR_NAME, self.root);
        self.nocache_dir = Some(key);
        key
    }

    /// Make the `nocache` directory list the same year directories as the root (but not `tail` or itself).
    /// The nodes are shared; the `nocache` flag on `FileWithFileKey` distinguishes the two views.
    pub fn link_nocache_dir(&mut self) {
        let (root, nocache_dir) = match (self.root, self.nocache_dir) {
            (Some(r), Some(n)) => (r, n),
            _ => return,
        };
        let years: Vec<(String, FileKey)> = self.sm[root]
            .children
            .iter()
            .filter(|(_, key)| **key != nocache_dir && self.sm[**key].file_type == FileType::Directory)
            .map(|(name, key)| (name.clone(), *key))
            .collect();
        self.sm[nocache_dir].children.extend(years);
    }

    pub fn get_root(&self) -> Option<FileKey> {
        self.root
    }

    pub fn list_root(&self) -> Vec<FileWithFileKey> {
        self._list_directory(self.root.unwrap()).collect()
    }

    pub fn list_directory<F: Into<FileKey>>(&self, directory: F) -> Vec<FileWithFileKey> {
        self._list_directory(directory.into()).collect()
    }

    /// For the purposes of listing a directory get the parent of a file. If it is the root return itself.
    pub fn get_parent_for_ls(&self, file: FileKey) -> FileWithFileKey {
        let file = self.sm.get(file).unwrap();
        if let Some(parent_file_key) = file.parent {
            self._create_file_with_file_key(&parent_file_key, false)
        } else {
            self._create_file_with_file_key(&self.get_root().unwrap(), false)
        }
    }

    pub fn get_child_for_inode<T: Into<String>>(&self, parent: u64, filename: T) -> Option<FileWithFileKey> {
        let directory = self.get_file_by_inode(parent);
        if directory.is_none() {
            return None;
        }
        let directory = directory.unwrap();
        match directory.file.children.get(&filename.into()) {
            Some(child) => Some(self._create_file_with_file_key(&child, self.child_nocache(&directory))),
            None => None,
        }
    }

    /// Get a file by the inode exposed to FUSE (see `FileWithFileKey::inode`). Inodes with
    /// `NOCACHE_INODE_BIT` are only valid for nodes below the `nocache` directory.
    pub fn get_file_by_inode(&self, inode: u64) -> Option<FileWithFileKey> {
        let nocache = inode & NOCACHE_INODE_BIT != 0;
        let file_key = self.inode_to_file_key.get(&(inode & !NOCACHE_INODE_BIT))?;
        if nocache {
            let file = self.sm.get(*file_key)?;
            let below_nocache = file.file_type != FileType::Tail
                && file.parent.is_some()
                && Some(*file_key) != self.nocache_dir;
            if !below_nocache {
                return None;
            }
        }
        Some(self._create_file_with_file_key(file_key, nocache))
    }

    /// List the children of `directory` as seen through the same view (`nocache` or not) as `directory`.
    pub fn list_children(&self, directory: &FileWithFileKey) -> Vec<FileWithFileKey> {
        let nocache = self.child_nocache(directory);
        self._list_directory(directory.file_key)
            .map(|child| FileWithFileKey { nocache, ..child })
            .collect()
    }

    /// Like `get_parent_for_ls`, but view aware: the parent of a year directory seen through `nocache` is
    /// the `nocache` directory, and the parent of the `nocache` directory is the root.
    pub fn get_parent_in_view(&self, file: &FileWithFileKey) -> FileWithFileKey {
        let parent = self.get_parent_for_ls(file.file_key);
        if !file.nocache {
            return parent;
        }
        match (self.nocache_dir, parent.file_key == self.get_root().unwrap()) {
            (Some(nocache_dir), true) => self._create_file_with_file_key(&nocache_dir, false),
            _ => FileWithFileKey {
                nocache: true,
                ..parent
            },
        }
    }

    /// Whether the children of `directory` are seen through `nocache`.
    fn child_nocache(&self, directory: &FileWithFileKey) -> bool {
        directory.nocache || Some(directory.file_key) == self.nocache_dir
    }

    fn _create_file_with_file_key(&self, file_key: &FileKey, nocache: bool) -> FileWithFileKey {
        FileWithFileKey {
            file: self.sm.get(*file_key).unwrap(),
            file_key: *file_key,
            nocache,
        }
    }

    fn _list_directory(&self, directory: FileKey) -> Box<dyn Iterator<Item = FileWithFileKey> + '_> {
        let directory = self.sm.get(directory).unwrap();
        Box::new(
            directory
                .children
                .values()
                .into_iter()
                .map(|file_key| self._create_file_with_file_key(file_key, false)),
        )
    }

    fn _create_file<T: Into<String>>(
        &mut self,
        name: T,
        file_type: FileType,
        parent: Option<FileKey>,
    ) -> FileKey {
        let name: String = name.into();
        if let Some(parent_file_key) = parent {
            let parent = self.sm.get(parent_file_key).unwrap();
            if let Some(child) = parent.children.get(&name) {
                return *child;
            }
        }
        let key = self.sm.insert(File::new(
            self.current_inode,
            name.clone(),
            file_type,
            parent,
        ));
        self.inode_to_file_key.insert(self.current_inode, key);
        self.current_inode += 1;
        if let Some(parent_file_key) = parent {
            let parent = self.sm.get_mut(parent_file_key).unwrap();
            parent.children.insert(name, key);
        }
        key
    }
}

pub fn create_file_tree_for_time_range(start_time: DateTime<Utc>, end_time: DateTime<Utc>) -> FileTree {
    let just_under_one_minute = Duration::minutes(1) - Duration::nanoseconds(1);
    let expected_number_of_files = (end_time - start_time).num_minutes() as usize;
    let mut file_tree = FileTree::new(expected_number_of_files);
    file_tree.create_tail_file(file_tree.get_root());
    file_tree.create_nocache_dir();
    let mut year = start_time.year();
    while year <= end_time.year() {
        let year_file = file_tree.create_directory(
            year.to_string(),
            file_tree.get_root(),
        );
        for month in 1..=12 {
            let month_file = file_tree.create_directory(
                format!("{:02}", month),
                Some(year_file),
            );
            for day in 1..=31 {
                match Utc.ymd_opt(year, month, day) {
                    chrono::LocalResult::Single(date) => {
                        let day_file = file_tree.create_directory(
                            format!("{:02}", day),
                            Some(month_file),
                        );
                        for hour in 0..=23 {
                            for minute in 0..=59 {
                                let filename = format!("{:02}-{:02}", hour, minute);
                                let time_bound_start = date.and_hms(hour, minute, 0);
                                let time_bound_end = time_bound_start + just_under_one_minute;
                                let time_bounds = TimeBounds {
                                    start_time: time_bound_start,
                                    end_time: time_bound_end,
                                };
                                file_tree.create_file(filename, time_bounds, Some(day_file));
                            }
                        }
                    }
                    _ => continue,
                }
            }
        }
        year += 1;
    }
    file_tree.link_nocache_dir();
    file_tree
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
    use chrono::TimeZone;
    use chrono::Utc;

    use crate::create_file_tree_for_time_range;
    use crate::FileType;
    use crate::FileTree;
    use crate::FileWithFileKey;
    use crate::LineBuffer;
    use crate::NOCACHE_DIR_NAME;
    use crate::NOCACHE_INODE_BIT;
    use crate::TAIL_FILE_NAME;

    fn small_tree() -> FileTree {
        let start_time = Utc.ymd(2020, 1, 1).and_hms(0, 0, 0);
        let end_time = Utc.ymd(2020, 1, 2).and_hms(0, 0, 0);
        create_file_tree_for_time_range(start_time, end_time)
    }

    /// Walk `path` from the root through `get_child_for_inode`, as FUSE lookups do.
    fn walk<'a>(tree: &'a FileTree, path: &[&str]) -> Option<FileWithFileKey<'a>> {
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
        assert_eq!(names(&tree.list_root()), vec!["2020", NOCACHE_DIR_NAME, TAIL_FILE_NAME]);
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
        assert!(tree
            .list_children(&nocache_dir)
            .iter()
            .all(|f| f.file.file_type != FileType::Tail));
        assert!(tree.get_child_for_inode(nocache_dir.inode(), TAIL_FILE_NAME).is_none());
        assert!(walk(&tree, &["nocache", NOCACHE_DIR_NAME]).is_none());
        // The tail file and the root are not reachable with the nocache bit either.
        let tail = walk(&tree, &[TAIL_FILE_NAME]).unwrap();
        assert!(tree.get_file_by_inode(tail.inode() | NOCACHE_INODE_BIT).is_none());
        assert!(tree.get_file_by_inode(1 | NOCACHE_INODE_BIT).is_none());
        assert!(tree.get_file_by_inode(nocache_dir.inode() | NOCACHE_INODE_BIT).is_none());
    }

    #[test]
    fn parent_resolution_in_both_views() {
        let tree = small_tree();
        let root = tree.get_file_by_inode(1).unwrap();
        let nocache_dir = walk(&tree, &["nocache"]).unwrap();
        assert_eq!(tree.get_parent_in_view(&nocache_dir).inode(), root.inode());
        assert_eq!(tree.get_parent_in_view(&root).inode(), root.inode());

        let nocache_year = walk(&tree, &["nocache", "2020"]).unwrap();
        assert_eq!(tree.get_parent_in_view(&nocache_year).inode(), nocache_dir.inode());
        let nocache_month = walk(&tree, &["nocache", "2020", "01"]).unwrap();
        assert_eq!(tree.get_parent_in_view(&nocache_month).inode(), nocache_year.inode());

        let year = walk(&tree, &["2020"]).unwrap();
        assert_eq!(tree.get_parent_in_view(&year).inode(), root.inode());
        let month = walk(&tree, &["2020", "01"]).unwrap();
        assert_eq!(tree.get_parent_in_view(&month).inode(), year.inode());
    }

    #[test]
    fn nocache_inode_lookup_roundtrip() {
        let tree = small_tree();
        let f = walk(&tree, &["nocache", "2020", "01", "01", "00-00"]).unwrap();
        let again = tree.get_file_by_inode(f.inode()).unwrap();
        assert!(again.nocache);
        assert_eq!(again.file_key, f.file_key);
        // Unknown inodes stay unknown with or without the bit.
        assert!(tree.get_file_by_inode(u64::MAX >> 2).is_none());
        assert!(tree.get_file_by_inode(NOCACHE_INODE_BIT | (u64::MAX >> 4)).is_none());
    }

    #[test]
    fn tail_file_is_at_root() {
        let start_time = Utc.ymd(2020, 1, 1).and_hms(0, 0, 0);
        let end_time = Utc.ymd(2020, 1, 2).and_hms(0, 0, 0);
        let tree = create_file_tree_for_time_range(start_time, end_time);
        // The root inode is always 1.
        let tail = tree.get_child_for_inode(1, TAIL_FILE_NAME).unwrap();
        assert_eq!(tail.file.file_type, FileType::Tail);
        assert_eq!(tail.file.name, "tail");
        assert!(tree.list_root().iter().any(|f| f.file.file_type == FileType::Tail));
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

    #[test]
    fn test_create_files_for_time_range() {
        let start_time = Utc.ymd(2014, 11, 28).and_hms(12, 0, 9);
        let end_time = Utc.ymd(2019, 11, 28).and_hms(13, 13, 13);
        let actual_result = create_file_tree_for_time_range(start_time, end_time);
        let root_list = actual_result.list_root();
        println!("{:?}", root_list);
        let first_dir = root_list.first().unwrap();
        let first_dir_list = actual_result.list_directory(first_dir);
        println!("{:?}", first_dir_list);
    }
}
