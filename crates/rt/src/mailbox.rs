//! Latest-wins handoff of one prepared object to the audio thread, with guaranteed delivery.
//!
//! [`crate::Handoff`] queues every plan it accepts and refuses a swap when its retirement queue
//! is full, so an accepted plan can wait for the worker to collect before it is installed. A
//! mailbox holds one object instead: sending replaces one the audio thread has not taken yet
//! (the sender gets it back and frees it), so the audio thread always installs the latest
//! object sent, at its next block, whatever the sender does or does not do afterwards.
//!
//! Invariants:
//! - The receiver neither allocates nor frees: the sender boxes what it sends, and frees what it
//!   takes back and what the receiver retired.
//! - Every object sent is either installed by the receiver or taken back by a later send or
//!   by `withdraw`.
//! - The receiver always finds a free retirement slot. The sender collects every slot before it
//!   publishes, so a retirement still waiting comes from an object the receiver retired after
//!   the last collection began. The receiver takes and retires one object at a time, and between
//!   two collections only one object is published, so that object is one of three: the one the
//!   receiver had taken but not yet retired when the collection began, the one pending then, and
//!   the one published after it. Three slots hold them.

use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, Ordering};

const RETIRE_SLOTS: usize = 3;

struct Inner<T> {
    /// The object the receiver installs next (null: none).
    pending: AtomicPtr<T>,
    /// Objects the receiver swapped out, for the sender to free.
    retired: [AtomicPtr<T>; RETIRE_SLOTS],
}

/// Take the object `slot` holds, if any.
fn take<T>(slot: &AtomicPtr<T>) -> Option<Box<T>> {
    let p = slot.swap(ptr::null_mut(), Ordering::AcqRel);
    // SAFETY: a non-null pointer in a slot comes from `Box::into_raw` (in `send`, or the same box
    // moved by `receive`), and the swap took it out of the slot, so nothing else owns it.
    (!p.is_null()).then(|| unsafe { Box::from_raw(p) })
}

impl<T> Drop for Inner<T> {
    fn drop(&mut self) {
        drop(take(&self.pending));
        for slot in &self.retired {
            drop(take(slot));
        }
    }
}

/// Create a mailbox: the sender stays off the audio thread, the receiver is the audio thread's.
pub struct Mailbox;

impl Mailbox {
    pub fn create<T: Send>() -> (MailboxSender<T>, MailboxReceiver<T>) {
        let inner = Arc::new(Inner { pending: AtomicPtr::new(ptr::null_mut()), retired: std::array::from_fn(|_| AtomicPtr::new(ptr::null_mut())) });
        (MailboxSender { inner: inner.clone() }, MailboxReceiver { inner, refused: 0 })
    }
}

/// The sending side (one thread at a time, never the audio thread: it allocates and frees).
pub struct MailboxSender<T> {
    inner: Arc<Inner<T>>,
}

impl<T> MailboxSender<T> {
    /// Make `value` the object the receiver installs next, in place of one it has not taken yet.
    pub fn send(&mut self, value: T) {
        self.collect();
        self.publish(value);
    }

    /// Free what the receiver retired.
    pub fn collect(&mut self) {
        for slot in &self.inner.retired {
            drop(take(slot));
        }
    }

    /// Take back the object sent that the receiver has not taken yet, if any: it is never
    /// installed. One the receiver took before this call stays installed.
    pub fn withdraw(&mut self) {
        drop(take(&self.inner.pending));
    }

    /// Whether an object sent waits for the receiver.
    pub fn is_pending(&self) -> bool {
        !self.inner.pending.load(Ordering::Acquire).is_null()
    }

    /// Without collecting first: only `send` may call it, or a test that breaks the invariant on
    /// purpose.
    fn publish(&mut self, value: T) {
        let p = Box::into_raw(Box::new(value));
        let replaced = self.inner.pending.swap(p, Ordering::AcqRel);
        // SAFETY: as in `take`: the swap took the replaced pointer out of the slot.
        drop((!replaced.is_null()).then(|| unsafe { Box::from_raw(replaced) }));
    }
}

/// The audio thread's side.
pub struct MailboxReceiver<T> {
    inner: Arc<Inner<T>>,
    refused: u64,
}

impl<T> MailboxReceiver<T> {
    /// At a block boundary: if an object was sent, `install(incoming)` moves what the audio thread
    /// needs out of it (typically by swapping its own current object into it), and what is left
    /// goes back to the sender. Returns whether something was installed. Real-time safe.
    pub fn receive(&mut self, install: impl FnOnce(&mut T)) -> bool {
        let p = self.take_pending();
        if p.is_null() {
            return false;
        }
        // SAFETY: `p` comes from `Box::into_raw` in `publish`, and the swap in `take_pending` took
        // it out of the slot, so this thread owns it until `retire` stores it in a retirement slot.
        install(unsafe { &mut *p });
        self.retire(p);
        true
    }

    /// The first half of `receive`: the pending object, now this thread's (null: none).
    fn take_pending(&mut self) -> *mut T {
        self.inner.pending.swap(ptr::null_mut(), Ordering::AcqRel)
    }

    /// The second half of `receive`: give `p` (from `take_pending`) back to the sender.
    fn retire(&mut self, p: *mut T) {
        for slot in &self.inner.retired {
            if slot.compare_exchange(ptr::null_mut(), p, Ordering::AcqRel, Ordering::Relaxed).is_ok() {
                return;
            }
        }
        // Unreachable by the slot invariant (module docs). Never free on this thread: the box
        // leaks, and `refused_retirements` says so.
        self.refused += 1;
    }

    /// Retirements that found no free slot (and leaked): always 0 unless the invariant broke.
    pub fn refused_retirements(&self) -> u64 {
        self.refused
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct Plan {
        id: u32,
        drops: Arc<AtomicUsize>,
    }
    impl Drop for Plan {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn plan(id: u32, drops: &Arc<AtomicUsize>) -> Plan {
        Plan { id, drops: drops.clone() }
    }

    /// Install what was sent: the receiver's current plan goes back in its place.
    fn install(rx: &mut MailboxReceiver<Plan>, current: &mut Plan) -> bool {
        rx.receive(|incoming| std::mem::swap(current, incoming))
    }

    #[test]
    fn the_latest_object_sent_is_installed_and_the_rest_are_freed_by_the_sender() {
        let drops = Arc::new(AtomicUsize::new(0));
        let (mut tx, mut rx) = Mailbox::create::<Plan>();
        let mut current = plan(0, &drops);
        assert!(!install(&mut rx, &mut current));
        for id in 1..=4 {
            tx.send(plan(id, &drops));
        }
        assert_eq!(drops.load(Ordering::SeqCst), 3, "1 to 3 were taken back, never installed");
        assert!(install(&mut rx, &mut current));
        assert_eq!(current.id, 4);
        assert!(!tx.is_pending());
        assert_eq!(drops.load(Ordering::SeqCst), 3, "the receiver freed nothing");
        tx.collect();
        assert_eq!(drops.load(Ordering::SeqCst), 4, "the retired plan 0, freed by the sender");
        drop((tx, rx));
        assert_eq!(drops.load(Ordering::SeqCst), 4);
        drop(current);
    }

    #[test]
    fn a_withdrawn_object_is_never_installed() {
        let drops = Arc::new(AtomicUsize::new(0));
        let (mut tx, mut rx) = Mailbox::create::<Plan>();
        let mut current = plan(0, &drops);
        tx.send(plan(1, &drops));
        tx.withdraw();
        assert_eq!(drops.load(Ordering::SeqCst), 1, "freed by the sender");
        assert!(!install(&mut rx, &mut current));
        assert_eq!(current.id, 0);
        // one already taken stays
        tx.send(plan(2, &drops));
        assert!(install(&mut rx, &mut current));
        tx.withdraw();
        assert_eq!(current.id, 2);
    }

    #[test]
    fn a_sent_object_is_installed_whatever_the_order_of_collection_and_installation() {
        // The interleaving that strands a `Handoff` plan: the sender collects while nothing is
        // retired yet, the receiver then installs and retires, and the sender publishes. With two
        // retirement slots the next block still installs, with no further send or collection.
        let drops = Arc::new(AtomicUsize::new(0));
        let (mut tx, mut rx) = Mailbox::create::<Plan>();
        let mut current = plan(0, &drops);
        tx.send(plan(1, &drops));
        tx.collect(); // the next send's collection, finding nothing yet
        assert!(install(&mut rx, &mut current)); // retires 0
        tx.publish(plan(2, &drops)); // the rest of that send
        assert!(install(&mut rx, &mut current), "installed without another send"); // retires 1
        assert_eq!(current.id, 2);
        assert_eq!(rx.refused_retirements(), 0);
    }

    #[test]
    fn retirement_always_finds_a_free_slot_whatever_the_interleaving() {
        // Exhaustive over short schedules of single steps of each side. The receiver takes the
        // pending object in one step and retires it in another (it can be preempted between the
        // two); the sender collects in one step and publishes in another.
        const STEPS: u32 = 18;
        for schedule in 0u32..(1 << STEPS) {
            let drops = Arc::new(AtomicUsize::new(0));
            let (mut tx, mut rx) = Mailbox::create::<Plan>();
            let mut current = plan(0, &drops);
            let (mut taken, mut collected, mut last_sent) = (ptr::null_mut::<Plan>(), false, 0);
            let receiver_step = |rx: &mut MailboxReceiver<Plan>, taken: &mut *mut Plan, current: &mut Plan| {
                if taken.is_null() {
                    *taken = rx.take_pending();
                    if !taken.is_null() {
                        // SAFETY: as in `receive`: taken out of the pending slot, owned here.
                        std::mem::swap(current, unsafe { &mut **taken });
                    }
                } else {
                    rx.retire(std::mem::replace(taken, ptr::null_mut()));
                }
            };
            for step in 0..STEPS {
                if schedule >> step & 1 == 0 {
                    receiver_step(&mut rx, &mut taken, &mut current);
                } else if collected {
                    last_sent += 1;
                    tx.publish(plan(last_sent, &drops));
                    collected = false;
                } else {
                    tx.collect();
                    collected = true;
                }
            }
            // let both sides finish what they started, then the next block
            if !taken.is_null() {
                receiver_step(&mut rx, &mut taken, &mut current);
            }
            if collected {
                last_sent += 1;
                tx.publish(plan(last_sent, &drops));
            }
            receiver_step(&mut rx, &mut taken, &mut current);
            if !taken.is_null() {
                receiver_step(&mut rx, &mut taken, &mut current);
            }
            assert_eq!(current.id, last_sent, "schedule {schedule:#b}: the last object sent plays");
            assert_eq!(rx.refused_retirements(), 0, "schedule {schedule:#b}");
        }
    }

    #[test]
    fn without_the_collection_the_slots_can_run_out() {
        // The invariant needs `send` to collect: publishing alone four times fills the slots.
        let drops = Arc::new(AtomicUsize::new(0));
        let (mut tx, mut rx) = Mailbox::create::<Plan>();
        let mut current = plan(0, &drops);
        for id in 1..=4 {
            tx.publish(plan(id, &drops));
            install(&mut rx, &mut current);
        }
        assert_eq!(rx.refused_retirements(), 1);
    }
}
