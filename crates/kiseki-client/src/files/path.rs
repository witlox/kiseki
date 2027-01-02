//! From a path to what it names, as the kernel does it for a mount.

use std::collections::VecDeque;

use crate::fuse_fs::{FileAttr, FileKind, Ino, KisekiFuse};

/// The number of the bucket itself.
const ROOT: Ino = 1;

/// How many symbolic links one path may lead through. Linux takes as many.
const MOST_LINKS: usize = 40;

/// What to do with the last name of a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Last {
    /// If it is a symbolic link, go where it leads.
    Follow,
    /// It is what is meant, also if it is a symbolic link.
    Itself,
    /// Do not ask what it is.
    Unasked,
}

/// Where a path leads. What the mount was asked for on the way it knows until this is dropped.
pub(super) struct Place<'a> {
    fs: &'a KisekiFuse,
    /// From the bucket down. The bucket itself is known always.
    directories: Vec<FileAttr>,
    /// `None`: the path ends with a directory on the way, as `/` or `a/..` do.
    pub(super) name: Option<String>,
    /// What has the name. `None`: nothing, or it was not asked for.
    there: Option<FileAttr>,
}

impl Place<'_> {
    /// The directory that the name is in.
    pub(super) fn parent(&self) -> Ino {
        self.directories.last().map_or(ROOT, |dir| dir.ino)
    }

    /// The name, for who makes, removes or moves it. The bucket itself has none.
    pub(super) fn named(&self) -> Result<&str, i32> {
        self.name.as_deref().ok_or(libc::EBUSY)
    }

    pub(super) fn there(&self) -> Result<FileAttr, i32> {
        if self.name.is_some() {
            return self.there.clone().ok_or(libc::ENOENT);
        }
        match self.directories.last() {
            Some(dir) => Ok(dir.clone()),
            None => self.fs.getattr(ROOT),
        }
    }

    /// What has the name stays known until the caller has it forgotten.
    pub(super) fn keep(&mut self) {
        self.there = None;
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        for known in self.directories.iter().chain(&self.there) {
            self.fs.forget(known.ino, 1);
        }
        // There is no kernel here that would have to be told.
        while self.fs.excess_name().is_some() {}
    }
}

fn names(path: &str) -> impl DoubleEndedIterator<Item = String> + '_ {
    let names = path.split('/').filter(|name| !["", "."].contains(name));
    names.map(str::to_owned)
}

/// Goes along `path` from the bucket. A symbolic link that leads out of the bucket is `EXDEV`: on
/// a mount it leads to a file of the machine, and here there is none.
pub(super) fn walk<'a>(fs: &'a KisekiFuse, path: &str, last: Last) -> Result<Place<'a>, i32> {
    if path.is_empty() {
        return Err(libc::ENOENT);
    }
    let mut ahead: VecDeque<String> = names(path).collect();
    let must_be_directory = path.ends_with('/');
    let mut links = 0;
    let mut place = Place {
        fs,
        directories: Vec::new(),
        name: None,
        there: None,
    };
    while let Some(name) = ahead.pop_front() {
        if name == ".." {
            let left = place.directories.pop().ok_or(libc::EXDEV)?;
            fs.forget(left.ino, 1);
            continue;
        }
        let is_last = ahead.is_empty();
        if is_last && last == Last::Unasked {
            place.name = Some(name);
            return Ok(place);
        }
        let found = match fs.lookup_in(place.parent(), &name) {
            Err(libc::ENOENT) if is_last => {
                place.name = Some(name);
                return Ok(place);
            }
            found => found?,
        };
        let follows = !is_last || last == Last::Follow || must_be_directory;
        match found.kind {
            FileKind::Symlink if follows => {
                let target = fs.readlink(found.ino);
                fs.forget(found.ino, 1);
                let target = target?;
                links += 1;
                if links > MOST_LINKS {
                    return Err(libc::ELOOP);
                }
                if target.starts_with('/') {
                    return Err(libc::EXDEV);
                }
                for name in names(&target).rev() {
                    ahead.push_front(name);
                }
            }
            FileKind::Directory if !is_last => place.directories.push(found),
            kind => {
                // It is known by now, and forgotten with the place.
                place.there = Some(found);
                place.name = Some(name);
                if !is_last || (must_be_directory && kind != FileKind::Directory) {
                    return Err(libc::ENOTDIR);
                }
                return Ok(place);
            }
        }
    }
    Ok(place)
}
