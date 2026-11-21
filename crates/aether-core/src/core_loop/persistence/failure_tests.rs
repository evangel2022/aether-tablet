use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::{MutationPlan, PersistenceError, SequenceAllocation, Store};

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

fn unique_path(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-p1.3-{label}-{nanos}-{suffix}.sqlite"))
}

fn initialized_store(label: &str) -> (Store, PathBuf) {
    let path = unique_path(label);
    let mut store = Store::open(&path).expect("open persistent test database");
    store
        .initialize_system("test-system", "0.1.0", 1, 1_000)
        .expect("initialize system metadata");
    (store, path)
}

#[test]
fn concurrent_allocations_have_unique_committed_sequences() {
    const THREADS: usize = 8;
    const ALLOCATIONS_PER_THREAD: usize = 4;
    let (store, path) = initialized_store("concurrent-sequences");
    drop(store);
    let barrier = Arc::new(Barrier::new(THREADS));

    let mut handles = Vec::with_capacity(THREADS);
    for thread_index in 0..THREADS {
        let path = path.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let mut store = Store::open(&path).expect("thread store");
            barrier.wait();
            let mut allocations = Vec::with_capacity(ALLOCATIONS_PER_THREAD);
            for _ in 0..ALLOCATIONS_PER_THREAD {
                allocations.push(
                    store
                        .allocate_sequences("task", &format!("task-{thread_index}"), 100)
                        .expect("allocation"),
                );
            }
            allocations
        }));
    }

    let mut all = Vec::new();
    for handle in handles {
        all.extend(handle.join().expect("thread must not panic"));
    }
    assert_eq!(all.len(), THREADS * ALLOCATIONS_PER_THREAD);

    let mut global: Vec<u64> = all.iter().map(|item| item.global_sequence).collect();
    global.sort_unstable();
    let expected_global: Vec<u64> = (1..=u64::try_from(all.len()).expect("length")).collect();
    assert_eq!(global, expected_global);

    let mut per_aggregate: std::collections::BTreeMap<String, Vec<u64>> =
        std::collections::BTreeMap::new();
    let mut index = 0;
    for thread_index in 0..THREADS {
        for _ in 0..ALLOCATIONS_PER_THREAD {
            per_aggregate
                .entry(format!("task-{thread_index}"))
                .or_default()
                .push(all[index].aggregate_sequence);
            index += 1;
        }
    }
    for sequences in per_aggregate.values_mut() {
        sequences.sort_unstable();
        assert_eq!(
            sequences,
            &(1..=u64::try_from(ALLOCATIONS_PER_THREAD).expect("len")).collect::<Vec<_>>()
        );
    }
}

#[test]
fn concurrent_writer_returns_busy_instead_of_overwriting() {
    let (store, path) = initialized_store("concurrent-writer");
    let mut store = store;
    let barrier = Arc::new(Barrier::new(2));
    let writer_barrier = Arc::clone(&barrier);
    let writer_path = path.clone();
    let writer = thread::spawn(move || {
        let mut writer_store =
            Store::open_with_busy_timeout(&writer_path, 50).expect("writer store");
        writer_barrier.wait();
        writer_store.bump_system_revision(0, 200)
    });

    store
        .apply_plan_with_test_hook(&MutationPlan::new().bump_system_revision(0, 201), || {
            barrier.wait();
            thread::sleep(Duration::from_millis(250));
        })
        .expect("holding transaction must commit");

    let result = writer.join().expect("writer thread");
    assert!(result.is_err(), "second writer must not silently overwrite");
    assert_eq!(store.system_revision().expect("revision"), 1);
}

#[test]
fn concurrent_reader_can_read_while_writer_transaction_is_open() {
    let (store, path) = initialized_store("concurrent-reader");
    let mut store = store;
    let barrier = Arc::new(Barrier::new(2));
    let reader_barrier = Arc::clone(&barrier);
    let reader_path = path.clone();
    let reader = thread::spawn(move || {
        let reader_store = Store::open_read_only(&reader_path).expect("reader store");
        reader_barrier.wait();
        reader_store.system_revision()
    });

    store
        .apply_plan_with_test_hook(&MutationPlan::new().bump_system_revision(0, 300), || {
            barrier.wait();
            thread::sleep(Duration::from_millis(250));
        })
        .expect("writer transaction must commit");

    let observed = reader.join().expect("reader thread").expect("read");
    assert_eq!(observed, 0, "reader sees pre-commit revision");
    assert_eq!(store.system_revision().expect("revision"), 1);
}

#[test]
fn injected_locked_writer_error_is_persistence_error() {
    let (store, path) = initialized_store("busy-error");
    let mut store = store;
    let barrier = Arc::new(Barrier::new(2));
    let second_barrier = Arc::clone(&barrier);
    let second_path = path.clone();
    let second = thread::spawn(move || {
        let mut second_store =
            Store::open_with_busy_timeout(&second_path, 25).expect("second store");
        second_barrier.wait();
        second_store.allocate_sequences("task", "conflicting-writer", 400)
    });

    store
        .apply_plan_with_test_hook(
            &MutationPlan::new().allocate_sequences("task", "holding-writer", 401),
            || {
                barrier.wait();
                thread::sleep(Duration::from_millis(200));
            },
        )
        .expect("holding transaction");

    let result = second.join().expect("second thread");
    assert!(matches!(result, Err(PersistenceError::Sqlite(_))));
}

#[test]
fn sequence_allocation_handle_remains_sendable_data() {
    let allocation = SequenceAllocation {
        global_sequence: 1,
        aggregate_sequence: 1,
    };
    assert_eq!(allocation.global_sequence, allocation.aggregate_sequence);
}
