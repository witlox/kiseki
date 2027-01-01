use std::os::unix::fs::{symlink, PermissionsExt as _};
use std::path::PathBuf;

use super::*;

fn mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn pools(dir: &Path) -> Vec<PathBuf> {
    let all = std::fs::read_dir(dir).unwrap();
    all.map(|entry| entry.unwrap().path()).collect()
}

/// `I-CC8`: what a process left that was killed.
fn left(dir: &Path) -> PathBuf {
    let made = PoolDirs::make(dir).unwrap();
    made.write(1, b"sealed").unwrap();
    // The lock goes with the process, and nothing else does.
    dir.join(made.id())
}

#[test]
fn only_what_nobody_holds_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let held = PoolDirs::make(dir.path()).unwrap();
    held.write(1, b"sealed").unwrap();
    let left = left(dir.path());
    assert!(left.join("parts").is_dir());
    assert_eq!(remove_abandoned(dir.path()).unwrap(), 1);
    assert_eq!(pools(dir.path()), [dir.path().join(held.id())]);
    assert_eq!(held.read(1, 6).unwrap(), b"sealed");
}

#[test]
fn a_pool_in_the_making_is_left_alone_for_a_while() {
    let dir = tempfile::tempdir().unwrap();
    let id = "0123456789abcdef0123456789abcdef";
    let (making, unlocked) = (dir.path().join(format!(".{id}")), dir.path().join(id));
    std::fs::create_dir(&making).unwrap();
    std::fs::write(making.join("lock"), b"").unwrap();
    std::fs::create_dir(&unlocked).unwrap();
    assert_eq!(remove_abandoned(dir.path()).unwrap(), 0);
    assert_eq!(remove_older(dir.path(), Duration::ZERO).unwrap(), 2);
    assert_eq!(pools(dir.path()), Vec::<PathBuf>::new());
}

/// Whoever gives the wrong directory loses nothing.
#[test]
fn what_is_no_pool_stays() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("results")).unwrap();
    let pool = left(dir.path());
    std::fs::write(pool.join("notes"), b"mine").unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("file"), b"mine").unwrap();
    let id = "0123456789abcdef0123456789abcdef";
    symlink(outside.path(), dir.path().join(id)).unwrap();
    // What has the name of a pool and more in it than one has.
    let other = left(dir.path());
    std::fs::write(other.join("parts/notes"), b"mine").unwrap();
    assert_eq!(remove_older(dir.path(), Duration::ZERO).unwrap(), 0);
    assert_eq!(std::fs::read_dir(pool.join("parts")).unwrap().count(), 1);
    assert_eq!(std::fs::read_dir(other.join("parts")).unwrap().count(), 2);
    assert!(dir.path().join("results").is_dir());
    assert_eq!(std::fs::read(pool.join("notes")).unwrap(), b"mine");
    assert!(outside.path().join("file").exists());
}

#[test]
fn nobody_else_may_write_above_a_pool() {
    let dir = tempfile::tempdir().unwrap();
    let (above, own) = (dir.path().join("a"), dir.path().join("a/b"));
    std::fs::create_dir_all(&own).unwrap();
    let is_refused = || match PoolDirs::make(&own) {
        Ok(_) => false,
        Err(e) => e.kind() == ErrorKind::PermissionDenied,
    };
    assert!(!is_refused());
    for open in [0o770, 0o707] {
        mode(&above, open);
        assert!(is_refused(), "{open:o} above");
        mode(&above, 0o755);
        mode(&own, open);
        assert!(is_refused(), "{open:o}");
        mode(&own, 0o755);
    }
    // As /tmp: nobody can remove or rename what is another's.
    mode(&above, 0o1777);
    assert!(!is_refused());
}

#[test]
fn no_link_is_followed_on_the_way() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("real")).unwrap();
    symlink("real", dir.path().join("link")).unwrap();
    assert!(PoolDirs::make(&dir.path().join("real")).is_ok());
    assert!(PoolDirs::make(&dir.path().join("link")).is_err());
    assert!(PoolDirs::make(&dir.path().join("link/../real")).is_err());
}

#[test]
fn a_pool_knows_what_the_others_have() {
    let dir = tempfile::tempdir().unwrap();
    let (one, two) = (
        PoolDirs::make(dir.path()).unwrap(),
        PoolDirs::make(dir.path()).unwrap(),
    );
    one.tell_size(5000);
    two.tell_size(1 << 40);
    two.tell_size(700);
    assert_eq!(one.space().of_others(), 700);
    assert_eq!(two.space().of_others(), 5000);
    let (total, free) = one.space().space().unwrap();
    assert!(0 < free && free <= total);
}

#[test]
fn a_part_is_read_whole_or_not_at_all() {
    let dir = tempfile::tempdir().unwrap();
    let pool = PoolDirs::make(dir.path()).unwrap();
    pool.write(1, b"sealed").unwrap();
    assert!(pool.write(1, b"again").is_err(), "nothing is written over");
    assert_eq!(pool.read(1, 6).unwrap(), b"sealed");
    assert!(pool.read(1, 5).is_err() && pool.read(1, 7).is_err());
    pool.remove(1);
    assert!(pool.read(1, 6).is_err());
}

#[test]
fn a_pool_that_cannot_be_made_leaves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let id = "0123456789abcdef0123456789abcdef";
    let there = dir.path().join(id);
    std::fs::create_dir_all(there.join("full")).unwrap();
    assert!(PoolDirs::make_as(dir.path(), id.to_owned()).is_err());
    assert_eq!(pools(dir.path()), [there]);
}

/// Who may only pass through what is above has a pool all the same.
#[test]
fn a_directory_above_need_not_be_readable() {
    let dir = tempfile::tempdir().unwrap();
    let (above, own) = (dir.path().join("a"), dir.path().join("a/b"));
    std::fs::create_dir_all(&own).unwrap();
    mode(&above, 0o311);
    let made = PoolDirs::make(&own);
    mode(&above, 0o755);
    made.unwrap();
}

/// An admin removes what the pools of any user left, also where others can write.
#[test]
fn a_directory_that_is_not_safe_can_be_cleaned() {
    let dir = tempfile::tempdir().unwrap();
    let pool = left(dir.path());
    mode(dir.path(), 0o777);
    assert!(PoolDirs::make(dir.path()).is_err());
    assert_eq!(remove_older(dir.path(), Duration::ZERO).unwrap(), 1);
    assert!(!pool.exists());
}

/// One file that stays does not keep the others.
#[test]
fn all_goes_that_can_go() {
    let dir = tempfile::tempdir().unwrap();
    let pool = left(dir.path());
    for name in [0, 10, u64::MAX].map(super::name) {
        std::fs::create_dir(pool.join("parts").join(name)).unwrap();
    }
    assert_eq!(remove_older(dir.path(), Duration::ZERO).unwrap(), 0);
    let stay = std::fs::read_dir(pool.join("parts")).unwrap();
    assert!(stay.into_iter().all(|entry| entry.unwrap().path().is_dir()));
}

/// Another user may make as many as they like.
#[test]
fn not_every_name_is_looked_at() {
    let dir = tempfile::tempdir().unwrap();
    let own = PoolDirs::make(dir.path()).unwrap();
    for number in 0..=LOOKED_AT {
        let pool = dir.path().join(format!("{number:032x}"));
        std::fs::create_dir(&pool).unwrap();
        std::fs::write(pool.join("size"), 1_u64.to_le_bytes()).unwrap();
    }
    let others = own.space().of_others();
    assert!(
        (LOOKED_AT - 1..=LOOKED_AT).contains(&usize::try_from(others).unwrap()),
        "{others}"
    );
}
