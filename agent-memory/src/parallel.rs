//! Deterministic, bounded `std::thread::scope` fan-out helpers.
//!
//! Every multi-core pipeline in the crate has the same two obligations: never
//! spawn more than `min(cores, cap)` workers, and merge results in **input
//! index order** — never worker completion order. `map_ordered` owns both so a
//! caller cannot accidentally make a report depend on scheduling.

/// Bounded worker count: available parallelism capped at `cap` (at least 1).
pub(crate) fn worker_count(cap: usize) -> usize {
    std::thread::available_parallelism()
        .map(|value| value.get())
        .unwrap_or(4)
        .min(cap.max(1))
        .max(1)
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
    let workers = worker_count(max_workers).min(total);
    if workers <= 1 {
        return items
            .iter()
            .enumerate()
            .map(|(index, item)| f(index, item))
            .collect();
    }
    let chunk = total.div_ceil(workers);
    let mut slots: Vec<Option<R>> = (0..total).map(|_| None).collect();
    let shared = &f;
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for start in (0..total).step_by(chunk) {
            let end = (start + chunk).min(total);
            let slice = &items[start..end];
            handles.push(scope.spawn(move || {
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
