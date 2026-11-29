//! Round trips to a remote, at once.
//!
//! An operation that talks to the remote about every tracker (fetching each
//! one's `main`, pushing each fork) used to do it one tracker at a time:
//! ten fetches and four pushes in a `git push`, each a fresh connection to
//! newgit.dev, every one waiting out the one before it. Over the internet a
//! Git fetch is five or so round trips before the server does anything, so
//! one after another they were most of the operation's time.
//!
//! [`each`] runs independent work at once, a few at a time, and hands the
//! results back in the order the work was given, so whatever reads them
//! (the first error, the warnings) reads them in the same order as before.
//! What one piece of work depends on another for stays outside it.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// How many round trips run at once. Each is a Git process with its own
/// connection; six is what a browser opens to one host, and more than the
/// trackers most projects have.
pub const AT_ONCE: usize = 6;

/// `work` on every item, up to [`AT_ONCE`] at a time: each result in its
/// item's place. A single item runs here, on this thread.
pub fn each<T: Sync, R: Send>(items: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    if items.len() <= 1 {
        return items.iter().map(work).collect();
    }
    let next = AtomicUsize::new(0);
    let results: Vec<Mutex<Option<R>>> = items.iter().map(|_| Mutex::new(None)).collect();
    std::thread::scope(|scope| {
        for _ in 0..AT_ONCE.min(items.len()) {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(index) else {
                        break;
                    };
                    let result = work(item);
                    *results[index]
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
                }
            });
        }
    });
    results
        .into_iter()
        .map(|slot| {
            slot.into_inner()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .expect("every item is worked on before the scope ends")
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_keep_their_items_order() {
        let items: Vec<u64> = (0..20).collect();
        let results = each(&items, |item| {
            // Later items finish first.
            std::thread::sleep(std::time::Duration::from_millis(20 - item));
            item * 2
        });
        assert_eq!(
            results,
            items.iter().map(|item| item * 2).collect::<Vec<_>>()
        );
    }

    #[test]
    fn no_more_than_at_once_run_together() {
        let running = AtomicUsize::new(0);
        let most = AtomicUsize::new(0);
        let items: Vec<u32> = (0..30).collect();
        each(&items, |_| {
            let now = running.fetch_add(1, Ordering::SeqCst) + 1;
            most.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(5));
            running.fetch_sub(1, Ordering::SeqCst);
        });
        let most = most.load(Ordering::SeqCst);
        assert!(most <= AT_ONCE, "{most} ran at once");
        assert!(most > 1, "nothing ran at once");
    }
}
