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
    current_inode: u64,
    inode_to_file_key: HashMap<u64, FileKey>,
}

impl FileTree {
    pub fn new(expected_number_of_files: usize) -> Self {
        let mut file_tree = Self {
            sm: SlotMap::with_capacity_and_key(expected_number_of_files),
            root: None,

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
            self._create_file_with_file_key(&parent_file_key)
        } else {
            self._create_file_with_file_key(&self.get_root().unwrap())
        }
    }

    pub fn get_child_for_inode<T: Into<String>>(&self, parent: u64, filename: T) -> Option<FileWithFileKey> {
        let directory = self.get_file_by_inode(parent);
        if directory.is_none() {
            return None;
        }
        let directory = directory.unwrap();
        match directory.file.children.get(&filename.into()) {
            Some(child) => Some(self._create_file_with_file_key(&child)),
            None => None,
        }
    }

    pub fn get_file_by_inode(&self, inode: u64) -> Option<FileWithFileKey> {
        self.inode_to_file_key
            .get(&inode)
            .map(|file_key| self._create_file_with_file_key(file_key))
    }

    fn _create_file_with_file_key(&self, file_key: &FileKey) -> FileWithFileKey {
        FileWithFileKey {
            file: self.sm.get(*file_key).unwrap(),
            file_key: *file_key,
        }
    }

    fn _list_directory(&self, directory: FileKey) -> Box<dyn Iterator<Item = FileWithFileKey> + '_> {
        let directory = self.sm.get(directory).unwrap();
        Box::new(
            directory
                .children
                .values()
                .into_iter()
                .map(|file_key| self._create_file_with_file_key(file_key)),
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
    use crate::LineBuffer;
    use crate::TAIL_FILE_NAME;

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
