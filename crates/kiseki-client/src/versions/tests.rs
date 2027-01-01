use super::*;

const TTL: u64 = 5000;

const fn v(number: u64) -> Version {
    Version { number, size: 9 }
}

fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

fn h(number: u64) -> Handle {
    Handle {
        number,
        ..Handle::default()
    }
}

struct File {
    of: Versions,
    start: Instant,
}

impl File {
    fn new() -> Self {
        let of = Versions::default();
        let start = Instant::now();
        Self { of, start }
    }

    fn ask(&self, at: u64) -> Question {
        self.of.ask_at(self.start + ms(at), 0)
    }

    fn at(&self, at: u64) -> Now {
        self.of.at(self.start + ms(at), TTL)
    }
}

/// The time runs from the question, not from the answer, and only a strict answer begins it.
#[test]
fn a_version_counts_for_its_time_and_no_longer() {
    let f = File::new();
    assert_eq!(f.at(0), Now::Unknown);
    let early = f.ask(0);
    assert!(
        !f.of.confirmed(early, Some(1)),
        "there is nothing to confirm"
    );
    assert_eq!(f.at(0), Now::Unknown);
    f.of.strict(early, Some(v(1)));
    assert_eq!(f.at(5000), Now::Counts(v(1)));
    assert_eq!(f.at(5001), Now::WasLast(v(1)));

    let again = f.ask(6000);
    assert!(f.of.confirmed(again, Some(1)));
    assert_eq!(f.at(11_000), Now::Counts(v(1)));
    assert_eq!(f.at(11_001), Now::WasLast(v(1)));
    // One that was asked earlier takes no time away.
    assert!(f.of.confirmed(early, Some(1)));
    assert_eq!(f.at(11_000), Now::Counts(v(1)));

    // Some do without a part of the last tenth, and none with more.
    let spread = f.of.ask_at(f.start + ms(20_000), 255);
    f.of.strict(spread, Some(v(1)));
    assert_eq!(f.at(24_500), Now::Counts(v(1)));
    assert_eq!(f.at(24_501), Now::WasLast(v(1)));
}

/// A node that is behind says nothing by naming another version.
#[test]
fn an_answer_that_may_be_old_changes_nothing() {
    let f = File::new();
    f.of.strict(f.ask(0), Some(v(2)));
    for behind in [Some(1), Some(3), None] {
        assert!(!f.of.confirmed(f.ask(4000), behind));
        assert_eq!(f.at(5000), Now::Counts(v(2)));
        assert_eq!(f.at(5001), Now::WasLast(v(2)));
    }
}

#[test]
fn of_two_strict_answers_the_later_question_counts() {
    let f = File::new();
    let (first, second) = (f.ask(0), f.ask(1));
    f.of.strict(second, Some(v(2)));
    f.of.strict(first, Some(v(1)));
    assert_eq!(f.at(2), Now::Counts(v(2)));
    // The same if the later one said that there is no version.
    let (first, second) = (f.ask(2), f.ask(3));
    f.of.strict(second, None);
    f.of.strict(first, Some(v(2)));
    assert_eq!(f.at(4), Now::Unknown);
}

/// What was asked before a change of this mount is no answer after it.
#[test]
fn a_change_ends_what_was_asked_before() {
    let f = File::new();
    let (strict, confirms) = (f.ask(0), f.ask(0));
    f.of.strict(strict, Some(v(1)));
    let open = f.ask(1);
    f.of.forget();
    f.of.strict(strict, Some(v(1)));
    assert!(!f.of.confirmed(confirms, Some(1)));
    assert!(!f.of.open(open, v(1), true, h(1)));
    f.of.used(1);
    assert_eq!(f.at(2), Now::Unknown);
    f.of.strict(f.ask(3), Some(v(2)));
    assert_eq!(f.at(3), Now::Counts(v(2)));
    f.of.doubt(v(1));
    assert_eq!(f.at(3), Now::Counts(v(2)), "another one was doubted");
    f.of.doubt(v(2));
    assert_eq!(f.at(3), Now::Unknown);
}

#[test]
fn pages_are_kept_once_they_are_known_to_be_of_this_version() {
    let f = File::new();
    let open = |version, handle| f.of.open(f.ask(0), v(version), true, h(handle));
    assert!(!open(1, 1));
    assert!(!open(1, 2), "the first may not have dropped them yet");
    f.of.closed(2);
    f.of.used(2);
    assert!(!open(1, 3), "this handle was given up");
    f.of.used(1);
    assert!(open(1, 4));
    assert!(!open(2, 5));
    // The kernel drops them for 5, but 1 may still get some of its version.
    assert!(!open(1, 6));
    f.of.used(5);
    assert!(!open(1, 7) && !open(2, 8), "it changed twice since");
    f.of.used(8);
    assert!(open(2, 9));
}

/// Who opens a file only to write may not be allowed to read it.
#[test]
fn an_open_for_writing_confirms_nothing() {
    let f = File::new();
    assert!(!f.of.open(f.ask(0), v(1), false, h(1)));
    f.of.used(1);
    assert_eq!(f.at(0), Now::Unknown);
    f.of.strict(f.ask(0), Some(v(1)));
    f.of.open(f.ask(3000), v(1), false, h(2));
    assert_eq!(f.at(5001), Now::WasLast(v(1)));
    f.of.used(2);
    assert!(f.of.open(f.ask(3000), v(1), false, h(3)));
    f.of.open(f.ask(3000), v(2), false, h(4));
    assert_eq!(
        f.at(3000),
        Now::Unknown,
        "but another version is another one"
    );
}

#[test]
fn a_handle_knows_what_was_lost_before() {
    let f = File::new();
    f.of.open(f.ask(0), v(1), true, Handle { losses: 7, ..h(1) });
    assert_eq!(f.of.losses(1), 7);
    f.of.closed(1);
    assert_eq!(f.of.losses(1), 0);
}

/// One that is over by less than a millisecond is over.
#[test]
fn a_version_does_not_count_for_a_moment_longer() {
    let f = File::new();
    f.of.strict(f.ask(0), Some(v(1)));
    let end = f.start + ms(TTL);
    assert_eq!(f.of.at(end, TTL), Now::Counts(v(1)));
    let just_over = end + std::time::Duration::from_micros(1);
    assert_eq!(f.of.at(just_over, TTL), Now::WasLast(v(1)));
}

/// Whether the other one is older or newer: a node that is behind may have named it, or the one
/// that is known was.
#[test]
fn any_other_version_that_is_seen_ends_what_is_known() {
    for other in [1, 3] {
        let f = File::new();
        f.of.strict(f.ask(0), Some(v(2)));
        f.of.seen(f.ask(1).number, 2);
        assert_eq!(f.at(1), Now::Counts(v(2)));
        f.of.seen(f.ask(2).number, other);
        assert_eq!(f.at(2), Now::Unknown);
    }
}

/// What was asked before a change of this mount says nothing after it, also if it names the version
/// that a later answer gave.
#[test]
fn a_question_from_before_a_change_confirms_nothing() {
    let f = File::new();
    let early = f.ask(0);
    f.of.forget();
    f.of.strict(f.ask(1), Some(v(1)));
    assert!(!f.of.confirmed(early, Some(1)));
    assert!(f.of.confirmed(f.ask(2), Some(1)));
}

/// Numbers that look random and are the same each time.
struct Dice(u64);

impl Dice {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        usize::try_from(self.0 % n as u64).unwrap()
    }

    /// One of them, taken out.
    fn take<T>(&mut self, from: &mut Vec<T>) -> Option<T> {
        let n = from.len();
        (n > 0).then(|| from.swap_remove(self.below(n)))
    }
}

/// Something of the kernel's or the mount's that is under way.
enum Asked {
    /// Another verb, which names a version by the way.
    Attrs,
    Open {
        reads: bool,
    },
    Strict,
    Confirms,
}

#[derive(Default)]
struct Kernel {
    /// The versions that its pages are of.
    pages: Vec<u64>,
    /// Reads that will fill a page: it is locked until then. `None`: the mount did not say yet
    /// which version.
    reads: Vec<Option<u64>>,
    /// Handles whose `open` was answered, and that will drop the pages.
    drops: Vec<u64>,
    open: Vec<u64>,
}

/// Opens, reads, writes of this mount and of others, and answers that overtake each other. When the
/// kernel keeps its pages for an `open`, all of them, and all that is on its way to one, are of the
/// version that this `open` was answered.
fn play(seed: u64, steps: usize) -> usize {
    let mut dice = Dice(seed);
    let f = File::new();
    let (mut stored, mut handles, mut kept) = (1_u64, 0, 0);
    // Changes of this mount that are stored, and whose answers are under way.
    let mut own = 0;
    // Questions that no server has seen yet, and answers under way.
    let mut asked: Vec<(Question, Asked)> = Vec::new();
    let mut answers: Vec<(Question, Asked, u64)> = Vec::new();
    let mut kernel = Kernel::default();
    for step in 0..steps {
        let now = 40 * step as u64;
        match dice.below(12) {
            0 if dice.below(3) == 0 => stored += 1,
            1 if dice.below(4) == 0 => {
                stored += 1;
                own += 1;
            }
            1 if own > 0 => {
                own -= 1;
                f.of.forget();
            }
            2 => asked.push((
                f.ask(now),
                Asked::Open {
                    reads: dice.below(4) > 0,
                },
            )),
            3 => {
                let how = [Asked::Strict, Asked::Confirms, Asked::Attrs];
                let how = how.into_iter().nth(dice.below(3)).unwrap();
                asked.push((f.ask(now), how));
            }
            4 | 5 => {
                if let Some((question, how)) = dice.take(&mut asked) {
                    // Only a node that is behind says something old.
                    let behind = match how {
                        Asked::Confirms => dice.below(3) as u64,
                        _ => 0,
                    };
                    let says = stored.saturating_sub(behind).max(1);
                    answers.push((question, how, says));
                }
            }
            6 | 7 => match dice.take(&mut answers) {
                Some((question, Asked::Open { reads }, says)) => {
                    handles += 1;
                    if f.of.open(question, v(says), reads, h(handles)) {
                        kept += 1;
                        let coming = kernel.reads.iter().flatten();
                        for page in kernel.pages.iter().chain(coming) {
                            assert_eq!(*page, says, "seed {seed}, step {step}");
                        }
                        kernel.open.push(handles);
                    } else {
                        kernel.drops.push(handles);
                    }
                }
                Some((question, Asked::Attrs, says)) => f.of.seen(question.number, says),
                Some((question, Asked::Strict, says)) => f.of.strict(question, Some(v(says))),
                Some((question, Asked::Confirms, says)) => {
                    f.of.confirmed(question, Some(says));
                }
                None => {}
            },
            8 => {
                // It waits for the pages that are being read, and new reads come only after.
                if let Some(handle) = dice.take(&mut kernel.drops) {
                    kernel.reads.clear();
                    kernel.pages.clear();
                    if dice.below(5) == 0 {
                        f.of.closed(handle);
                    } else {
                        kernel.open.push(handle);
                    }
                }
            }
            9 | 10 => {
                if let Some(handle) = dice.take(&mut kernel.open) {
                    f.of.used(handle);
                    kernel.reads.push(None);
                    kernel.open.push(handle);
                }
            }
            _ => match dice.take(&mut kernel.reads) {
                Some(Some(version)) => kernel.pages.push(version),
                Some(None) => {
                    let version = match f.at(now) {
                        Now::Counts(version) => Some(version.number),
                        // It asks first.
                        _ => None,
                    };
                    kernel.reads.push(version);
                }
                None => {}
            },
        }
    }
    kept
}

#[test]
fn whatever_the_order_the_pages_that_stay_are_of_one_version() {
    let kept: usize = (1..=3000).map(|seed| play(seed * 0x9E37_79B9, 400)).sum();
    // Or it would say nothing.
    assert!(kept > 3000, "{kept}");
}

/// Another verb named a version by the way. What was asked before that and names another one can
/// be from before it.
#[test]
fn an_older_answer_does_not_undo_what_was_seen() {
    let f = File::new();
    let early = f.ask(0);
    f.of.seen(next_question(), 2);
    f.of.strict(early, Some(v(1)));
    assert_eq!(f.at(0), Now::Unknown);
    // The answer of an older question that is seen later changes nothing of that.
    let (older, newer) = (next_question(), next_question());
    let strict = f.ask(1);
    f.of.seen(newer, 3);
    f.of.seen(older, 2);
    f.of.strict(early, Some(v(2)));
    assert_eq!(f.at(1), Now::Unknown);
    f.of.strict(early, Some(v(3)));
    assert_eq!(f.at(1), Now::Counts(v(3)), "it is the one that was seen");
    f.of.strict(strict, Some(v(4)));
    assert_eq!(f.at(1), Now::Counts(v(4)), "it was asked after that");
}
