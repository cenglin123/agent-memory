//! Deterministic, bounded `std::thread::scope` fan-out helpers.
//!
//! Every multi-core pipeline in the crate has the same two obligations: never
//! spawn more than `min(cores, cap)` workers, and merge results in **input
//! index order** — never worker completion order. `map_ordered` owns both so a
//! caller cannot accidentally make a report depend on scheduling.

// A source lane may itself verify manifests or decode a vector file.
// Give each lane only a share of the remaining processors. Worker threads
// are scoped (not pooled), so their limit dies with the outer invocation.
std::thread_local! {
    static CHILD_LANES: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

fn available_lanes() -> usize {
    CHILD_LANES.get().unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|value| value.get())
            .unwrap_or(1)
    })
}

/// One means stay on the calling thread. No worker is created in that case.
pub(crate) fn worker_count(cap: usize) -> usize {
    available_lanes().min(cap).max(1)
}

/// Run `f(index, item)` over `items` on at most `max_workers` threads and
/// return the results in the original index order.
///
/// A single item, a single worker, or `f` panicking still yields the exact
/// serial ordering semantics; the only observable difference is throughput.
pub(crate) fn map_ordered<T, R, F>(items: &[T], max_workers: usize, f: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(usize, &T) -> R + Sync,
{
    let total = items.len();
    if total == 0 {
        return Vec::new();
    }
    let available = available_lanes();
    let workers = available.min(max_workers).max(1).min(total);
    if workers <= 1 {
        return items
            .iter()
            .enumerate()
            .map(|(index, item)| f(index, item))
            .collect();
    }
    let mut slots: Vec<Option<R>> = (0..total).map(|_| None).collect();
    let shared = &f;
    let child_lanes = (available / workers).saturating_sub(1);
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        // Use all reserved lanes, including the common five-on-four case.
        // Place the remainder at the end instead of pairing the two leading
        // (often largest) sources and leaving the last lane idle.
        let (width, extra) = (total / workers, total % workers);
        let mut end = 0;
        for lane in 0..workers {
            let start = end;
            end = start + width + usize::from(lane >= workers - extra);
            let slice = &items[start..end];
            handles.push(scope.spawn(move || {
                CHILD_LANES.set(Some(child_lanes));
                let mut out = Vec::with_capacity(slice.len());
                for (offset, item) in slice.iter().enumerate() {
                    out.push((start + offset, shared(start + offset, item)));
                }
                out
            }));
        }
        for handle in handles {
            let batch = match handle.join() {
                Ok(batch) => batch,
                Err(payload) => std::panic::resume_unwind(payload),
            };
            for (index, value) in batch {
                slots[index] = Some(value);
            }
        }
    });
    slots
        .into_iter()
        .map(|slot| slot.expect("every index was produced by exactly one worker"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_lanes_share_the_outer_processor_budget() {
        for n in [1, 2, 3, 4, 5, 8, 12, 28] {
            std::thread::spawn(move || {
                CHILD_LANES.set(Some(n));
                let lanes = map_ordered(&[0; 5], 4, |_, _| {
                    let parent = std::thread::current().id();
                    let children = map_ordered(&[0; 12], 12, |_, _| std::thread::current().id());
                    if n <= 8 {
                        assert!(children.iter().all(|id| *id == parent));
                    }
                    (parent, children)
                });
                // One lane may run successive, disjoint child scopes.
                // Bound the sum of the per-lane peaks, not all ids ever used.
                let mut peaks = std::collections::HashMap::new();
                for (parent, children) in lanes {
                    let mut active = std::collections::HashSet::from([parent]);
                    active.extend(children);
                    let peak = peaks.entry(parent).or_insert(0);
                    *peak = (*peak).max(active.len());
                }
                assert!(peaks.values().sum::<usize>() <= n);
                assert_eq!(available_lanes(), n);
            })
            .join()
            .unwrap();
        }
    }

    #[test]
    fn results_follow_input_order_not_completion_order() {
        let items: Vec<u64> = (0..64).collect();
        let out = map_ordered(&items, 8, |index, item| {
            // Later indices finish first; order must still be input order.
            std::thread::sleep(std::time::Duration::from_millis((64 - index) as u64 % 5));
            (*item, index)
        });
        assert_eq!(
            out,
            (0..64u64)
                .map(|value| (value, value as usize))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn single_item_never_spawns_a_worker() {
        let items = vec![7u8];
        let out = map_ordered(&items, 8, |index, item| (index, *item));
        assert_eq!(out, vec![(0, 7)]);
    }
}
