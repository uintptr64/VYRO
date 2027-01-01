//! The writer thread: a slow or failing disk stays away from the caller.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::json;
use ytm_store::{SettingsStore, StoreError, StorePaths};

fn store(name: &str) -> SettingsStore {
    let dir = std::env::temp_dir().join(format!("ytm-bg-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    SettingsStore::load(StorePaths::from_user_data(dir)).expect("store")
}

fn wait_for(done: impl Fn() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(20);
    while !done() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(10));
    }
    done()
}

#[test]
fn a_write_that_blocks_delays_neither_set_nor_read_and_order_is_kept() {
    let store = store("slow");
    let writes = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = Arc::clone(&writes);
    store.set_writer(Arc::new(move |_, bytes| {
        let first = seen.lock().unwrap().is_empty();
        seen.lock().unwrap().push(String::from_utf8_lossy(bytes).into_owned());
        if first {
            std::thread::sleep(Duration::from_secs(5));
        }
        Ok(())
    }));
    store.write_in_background(|_| {});
    let started = Instant::now();
    store.set("appearance.zoom", json!(110)).unwrap();
    assert!(wait_for(|| writes.lock().unwrap().len() == 1));
    for zoom in [120, 130, 140] {
        store.set("appearance.zoom", json!(zoom)).unwrap();
        assert_eq!(store.get_number("appearance.zoom"), Some(zoom));
    }
    assert!(started.elapsed() < Duration::from_secs(2), "the caller waited for the disk");
    // Quit: everything is written before flush returns.
    store.flush().unwrap();
    assert!(!store.is_dirty());
    let writes = writes.lock().unwrap();
    assert!(writes.len() <= 3, "repeated writes are merged: {}", writes.len());
    assert!(writes.last().unwrap().contains("\"zoom\": 140"));
}

#[test]
fn a_failed_write_is_reported_and_tried_again() {
    let store = store("fail");
    let attempts = Arc::new(AtomicUsize::new(0));
    let reported = Arc::new(AtomicUsize::new(0));
    let tried = Arc::clone(&attempts);
    store.set_writer(Arc::new(move |path, _| {
        if tried.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(StoreError::Io {
                path: path.to_path_buf(),
                source: std::io::Error::other("held by a scanner"),
            });
        }
        Ok(())
    }));
    let heard = Arc::clone(&reported);
    store.write_in_background(move |_| {
        heard.fetch_add(1, Ordering::SeqCst);
    });
    store.set("appearance.zoom", json!(110)).unwrap();
    assert!(wait_for(|| !store.is_dirty()));
    assert_eq!((attempts.load(Ordering::SeqCst), reported.load(Ordering::SeqCst)), (2, 1));
}
