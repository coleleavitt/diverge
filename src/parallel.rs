//! A small ordered worker pool shared by the loaders.
//!
//! The per-item work of the loaders is file reads and parsing, so it stays on
//! threads rather than becoming tasks; a worker that waits on a process (the
//! sandboxed Bash metadata fallback) does so on the caller's runtime, which
//! every worker enters.

/// Maps `items` through `work` on up to one thread per CPU, returning the
/// results in input order.
pub(crate) fn parallel_map<T, R, F>(items: &[T], work: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    use std::sync::atomic::{AtomicUsize, Ordering};

    let workers = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(items.len());
    if workers <= 1 {
        return items.iter().map(work).collect();
    }
    let runtime = crate::runtime::handle();
    let next = AtomicUsize::new(0);
    let mut results = (0..items.len()).map(|_| None).collect::<Vec<Option<R>>>();
    std::thread::scope(|scope| {
        let handles = (0..workers)
            .map(|_| {
                let next = &next;
                let work = &work;
                let runtime = &runtime;
                scope.spawn(move || {
                    let _runtime = runtime.enter();
                    let mut done = Vec::new();
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(index) else {
                            break;
                        };
                        done.push((index, work(item)));
                    }
                    done
                })
            })
            .collect::<Vec<_>>();
        for handle in handles {
            match handle.join() {
                Ok(done) => {
                    for (index, result) in done {
                        results[index] = Some(result);
                    }
                }
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
    });
    results
        .into_iter()
        .map(|result| result.expect("every item was processed"))
        .collect()
}
