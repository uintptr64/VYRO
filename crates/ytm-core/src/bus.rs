//! A small synchronous publish/subscribe bus.
//!
//! The original app fanned state out through Electron's IPC to every window and view,
//! plus a set of in-process listeners with subtly different unsubscribe semantics.
//! This is the single replacement: producers call [`EventBus::publish`], consumers
//! hold a [`Subscription`], and dropping the subscription unsubscribes.
//!
//! Design rules, in order of importance:
//!
//! 1. **A panicking subscriber must not take down the publisher.** Every callback
//!    runs inside `catch_unwind`; the panic is counted in the returned
//!    [`PublishReport`] and, in debug builds, printed to stderr. This is the contract
//!    that forbids `panic = "abort"` in the release profile.
//! 2. **Publishing must not deadlock.** Callbacks are stored as `Arc`s and cloned out
//!    of the lock before they run, so a callback may publish or subscribe recursively.
//! 3. **Delivery is synchronous and ordered.** `publish` returns after every
//!    subscriber has seen the event, which makes tests deterministic and lets callers
//!    rely on "state already updated" after a publish.
//! 4. **Cheap.** One `Arc` clone per subscriber per event; no threads, no per-event
//!    task. `EventBus` is a single `Arc` to clone.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

/// How a publish went.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PublishReport {
    /// Number of subscribers that were called and returned normally.
    pub delivered: usize,
    /// Number of subscribers that panicked. Each is removed from the bus.
    pub panicked: usize,
}

impl PublishReport {
    /// `true` when every subscriber returned normally.
    pub const fn is_ok(self) -> bool {
        self.panicked == 0
    }
}

/// A subscriber callback: shared, thread-safe, owns its captures.
pub type Listener<E> = Arc<dyn Fn(&E) + Send + Sync + 'static>;

struct Entry<E> {
    id: u64,
    listener: Listener<E>,
}

struct Inner<E> {
    next_id: AtomicU64,
    entries: Mutex<Vec<Entry<E>>>,
    panics: AtomicU64,
    publishes: AtomicU64,
}

/// A typed event bus.
///
/// Cloning a bus is cheap (`Arc`) and every clone shares subscribers. `EventBus` is
/// generic over the event type so that unrelated subsystems (player events, settings
/// events) can have their own bus instead of one giant enum.
///
/// ```
/// use std::sync::{Arc, Mutex};
/// use ytm_core::{Event, EventBus};
///
/// let bus: EventBus<Event> = EventBus::new();
/// let seen = Arc::new(Mutex::new(0usize));
/// let counter = Arc::clone(&seen);
/// let _sub = bus.subscribe(move |_event| *counter.lock().unwrap() += 1);
///
/// bus.publish(&Event::ViewRecreated);
/// assert_eq!(*seen.lock().unwrap(), 1);
/// ```
pub struct EventBus<E> {
    inner: Arc<Inner<E>>,
}

impl<E> Clone for EventBus<E> {
    fn clone(&self) -> Self {
        Self { inner: Arc::clone(&self.inner) }
    }
}

impl<E> Default for EventBus<E> {
    fn default() -> Self {
        Self::new()
    }
}

impl<E> std::fmt::Debug for EventBus<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventBus")
            .field("subscribers", &self.subscriber_count())
            .field("publishes", &self.publish_count())
            .field("panics", &self.panic_count())
            .finish()
    }
}

impl<E> EventBus<E> {
    /// Creates an empty bus.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                next_id: AtomicU64::new(1),
                entries: Mutex::new(Vec::new()),
                panics: AtomicU64::new(0),
                publishes: AtomicU64::new(0),
            }),
        }
    }

    /// Registers `callback` for every subsequent event.
    ///
    /// The subscription ends when the returned [`Subscription`] is dropped, or when
    /// its `unsubscribe()` is called.
    pub fn subscribe<F>(&self, callback: F) -> Subscription<E>
    where
        F: Fn(&E) + Send + Sync + 'static,
    {
        self.subscribe_shared(Arc::new(callback))
    }

    /// Like [`EventBus::subscribe`], but takes an already shared callback. Useful when
    /// the same closure is registered with several buses (e.g. forwarding).
    pub fn subscribe_shared(&self, listener: Listener<E>) -> Subscription<E> {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        self.lock_entries().push(Entry { id, listener });
        Subscription {
            id,
            bus: Arc::downgrade(&self.inner),
            active: AtomicBool::new(true),
            _marker: std::marker::PhantomData,
        }
    }

    /// Delivers `event` to every current subscriber, in subscription order.
    ///
    /// A subscriber that panics does not stop delivery to the others; it is removed
    /// from the bus and counted in the report. Panics are never propagated.
    pub fn publish(&self, event: &E) -> PublishReport {
        self.inner.publishes.fetch_add(1, Ordering::Relaxed);
        // Snapshot the Arc'd listeners out of the lock so callbacks may subscribe,
        // unsubscribe or publish recursively without deadlocking.
        let snapshot: Vec<(u64, Listener<E>)> = {
            let entries = self.lock_entries();
            entries.iter().map(|entry| (entry.id, Arc::clone(&entry.listener))).collect()
        };
        let mut report = PublishReport::default();
        let mut poisoned_ids = Vec::new();
        for (id, listener) in snapshot {
            match catch_unwind(AssertUnwindSafe(|| listener(event))) {
                Ok(()) => report.delivered += 1,
                Err(payload) => {
                    report.panicked += 1;
                    self.inner.panics.fetch_add(1, Ordering::Relaxed);
                    poisoned_ids.push(id);
                    if cfg!(debug_assertions) {
                        eprintln!(
                            "ytm-core: event subscriber panicked and was removed: {}",
                            panic_message(&payload)
                        );
                    }
                }
            }
        }
        if !poisoned_ids.is_empty() {
            self.lock_entries().retain(|entry| !poisoned_ids.contains(&entry.id));
        }
        report
    }

    /// Number of live subscribers.
    pub fn subscriber_count(&self) -> usize {
        self.lock_entries().len()
    }

    /// `true` when nothing is subscribed.
    pub fn is_empty(&self) -> bool {
        self.subscriber_count() == 0
    }

    /// How many events have been published through this bus.
    pub fn publish_count(&self) -> u64 {
        self.inner.publishes.load(Ordering::Relaxed)
    }

    /// How many subscriber panics have been contained.
    pub fn panic_count(&self) -> u64 {
        self.inner.panics.load(Ordering::Relaxed)
    }

    fn lock_entries(&self) -> MutexGuard<'_, Vec<Entry<E>>> {
        // A panic inside a callback happens with no lock held, so poisoning here can
        // only come from an unrelated bug; recover the data rather than escalating.
        self.inner.entries.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Handles a subscription. Dropping it unsubscribes; so does calling
/// [`Subscription::unsubscribe`]. Both are idempotent.
pub struct Subscription<E> {
    id: u64,
    bus: Weak<Inner<E>>,
    active: AtomicBool,
    _marker: std::marker::PhantomData<fn() -> E>,
}

impl<E> std::fmt::Debug for Subscription<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Subscription")
            .field("id", &self.id)
            .field("active", &self.is_active())
            .finish()
    }
}

impl<E> Subscription<E> {
    /// Removes the subscriber. Idempotent and safe to call from several threads.
    pub fn unsubscribe(&self) {
        if !self.active.swap(false, Ordering::AcqRel) {
            return;
        }
        if let Some(bus) = self.bus.upgrade() {
            let mut entries = bus.entries.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            entries.retain(|entry| entry.id != self.id);
        }
    }

    /// Whether this subscription is still delivering.
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// Stable identifier, useful in logs and tests.
    pub fn id(&self) -> u64 {
        self.id
    }
}

impl<E> Drop for Subscription<E> {
    fn drop(&mut self) {
        self.unsubscribe();
    }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic>".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[derive(Debug, Clone, PartialEq)]
    enum TestEvent {
        Tick(u32),
    }

    #[test]
    fn delivers_to_every_subscriber_in_order() {
        let bus: EventBus<TestEvent> = EventBus::new();
        let order = Arc::new(Mutex::new(Vec::new()));
        let mut subscriptions = Vec::new();
        for name in ["a", "b", "c"] {
            let order = Arc::clone(&order);
            subscriptions.push(bus.subscribe(move |event| {
                let TestEvent::Tick(n) = event;
                order.lock().unwrap().push((name, *n));
            }));
        }
        let report = bus.publish(&TestEvent::Tick(1));
        assert_eq!(report, PublishReport { delivered: 3, panicked: 0 });
        assert!(report.is_ok());
        assert_eq!(*order.lock().unwrap(), vec![("a", 1), ("b", 1), ("c", 1)]);
        assert_eq!(bus.publish_count(), 1);
    }

    #[test]
    fn dropping_a_subscription_stops_delivery() {
        let bus: EventBus<TestEvent> = EventBus::new();
        let hits = Arc::new(AtomicUsize::new(0));
        let first = {
            let hits = Arc::clone(&hits);
            bus.subscribe(move |_| {
                hits.fetch_add(1, Ordering::SeqCst);
            })
        };
        let second = {
            let hits = Arc::clone(&hits);
            bus.subscribe(move |_| {
                hits.fetch_add(1, Ordering::SeqCst);
            })
        };
        assert_eq!(bus.subscriber_count(), 2);
        drop(first);
        assert_eq!(bus.subscriber_count(), 1);
        bus.publish(&TestEvent::Tick(0));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        second.unsubscribe();
        second.unsubscribe(); // idempotent
        assert_eq!(bus.subscriber_count(), 0);
        assert!(bus.is_empty());
    }

    #[test]
    fn a_panicking_subscriber_does_not_stop_the_others() {
        let bus: EventBus<TestEvent> = EventBus::new();
        let _bomb = bus.subscribe(|_| panic!("boom"));
        let hits = Arc::new(AtomicUsize::new(0));
        let _other = {
            let hits = Arc::clone(&hits);
            bus.subscribe(move |_| {
                hits.fetch_add(1, Ordering::SeqCst);
            })
        };
        let report = bus.publish(&TestEvent::Tick(7));
        assert_eq!(report.delivered, 1);
        assert_eq!(report.panicked, 1);
        assert!(!report.is_ok());
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(bus.panic_count(), 1);
        // The poisoned subscriber is removed, so the next publish is clean.
        let report = bus.publish(&TestEvent::Tick(8));
        assert_eq!(report, PublishReport { delivered: 1, panicked: 0 });
        assert_eq!(bus.subscriber_count(), 1);
    }

    #[test]
    fn subscribers_may_publish_and_subscribe_recursively() {
        let bus: EventBus<TestEvent> = EventBus::new();
        let bus_for_callback = bus.clone();
        let seen = Arc::new(AtomicUsize::new(0));
        let _nested_guard = {
            let seen = Arc::clone(&seen);
            bus.subscribe(move |event| {
                let TestEvent::Tick(n) = event;
                seen.fetch_add(1, Ordering::SeqCst);
                if *n < 3 {
                    std::mem::forget(bus_for_callback.subscribe(|_| {}));
                    bus_for_callback.publish(&TestEvent::Tick(n + 1));
                }
            })
        };
        let report = bus.publish(&TestEvent::Tick(0));
        assert_eq!(report.panicked, 0);
        assert_eq!(seen.load(Ordering::SeqCst), 4);
        assert_eq!(bus.publish_count(), 4);
    }

    #[test]
    fn a_subscriber_may_unsubscribe_itself_while_publishing() {
        let bus: EventBus<TestEvent> = EventBus::new();
        let slot: Arc<Mutex<Option<Subscription<TestEvent>>>> = Arc::new(Mutex::new(None));
        let slot_for_callback = Arc::clone(&slot);
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_for_callback = Arc::clone(&hits);
        let sub = bus.subscribe(move |_| {
            hits_for_callback.fetch_add(1, Ordering::SeqCst);
            if let Some(sub) = slot_for_callback.lock().unwrap().take() {
                sub.unsubscribe();
            }
        });
        *slot.lock().unwrap() = Some(sub);
        bus.publish(&TestEvent::Tick(1));
        bus.publish(&TestEvent::Tick(2));
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(bus.subscriber_count(), 0);
    }

    #[test]
    fn concurrent_publishers_deliver_every_event() {
        let bus: EventBus<TestEvent> = EventBus::new();
        let total = Arc::new(AtomicUsize::new(0));
        let mut subscriptions = Vec::new();
        for _ in 0..8 {
            let total = Arc::clone(&total);
            subscriptions.push(bus.subscribe(move |_| {
                total.fetch_add(1, Ordering::SeqCst);
            }));
        }
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let bus = bus.clone();
                std::thread::spawn(move || {
                    for i in 0..25 {
                        bus.publish(&TestEvent::Tick(i));
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(bus.publish_count(), 100);
        assert_eq!(total.load(Ordering::SeqCst), 800);
        assert_eq!(subscriptions.len(), 8);
    }

    #[test]
    fn concurrent_subscribe_and_publish_never_lose_a_counter() {
        let bus: EventBus<TestEvent> = EventBus::new();
        let publisher = {
            let bus = bus.clone();
            std::thread::spawn(move || {
                for i in 0..500 {
                    bus.publish(&TestEvent::Tick(i));
                }
            })
        };
        let subscriber = {
            let bus = bus.clone();
            std::thread::spawn(move || {
                let mut subs = Vec::new();
                for _ in 0..100 {
                    subs.push(bus.subscribe(|_| {}));
                }
                subs
            })
        };
        publisher.join().unwrap();
        let subs = subscriber.join().unwrap();
        assert_eq!(subs.len(), 100);
        assert_eq!(bus.subscriber_count(), 100);
        drop(subs);
        assert_eq!(bus.subscriber_count(), 0);
    }

    #[test]
    fn subscription_outliving_the_bus_is_harmless() {
        let bus: EventBus<TestEvent> = EventBus::new();
        let sub = bus.subscribe(|_| {});
        drop(bus);
        sub.unsubscribe();
        assert!(!sub.is_active());
    }

    #[test]
    fn unsubscribe_is_race_free_from_several_threads() {
        let bus: EventBus<TestEvent> = EventBus::new();
        let sub = Arc::new(bus.subscribe(|_| {}));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let sub = Arc::clone(&sub);
                std::thread::spawn(move || {
                    sub.unsubscribe();
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(bus.subscriber_count(), 0);
    }

    #[test]
    fn shared_listeners_can_be_registered_on_two_buses() {
        let a: EventBus<TestEvent> = EventBus::new();
        let b: EventBus<TestEvent> = EventBus::new();
        let hits = Arc::new(AtomicUsize::new(0));
        let listener: Listener<TestEvent> = {
            let hits = Arc::clone(&hits);
            Arc::new(move |_| {
                hits.fetch_add(1, Ordering::SeqCst);
            })
        };
        let _sa = a.subscribe_shared(Arc::clone(&listener));
        let _sb = b.subscribe_shared(listener);
        a.publish(&TestEvent::Tick(1));
        b.publish(&TestEvent::Tick(2));
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn debug_impl_reports_counts() {
        let bus: EventBus<TestEvent> = EventBus::new();
        let _sub = bus.subscribe(|_| {});
        bus.publish(&TestEvent::Tick(1));
        let text = format!("{bus:?}");
        assert!(text.contains("subscribers: 1"), "{text}");
        assert!(text.contains("publishes: 1"), "{text}");
    }

    #[test]
    fn bus_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>(_: &T) {}
        let bus: EventBus<TestEvent> = EventBus::new();
        assert_send_sync(&bus);
    }
}
