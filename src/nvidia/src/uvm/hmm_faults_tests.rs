//! Tests of `hmm_faults` (HMM H3b): the deferred pageable pages and the answers to the GPU's faults on them.
use super::hmm_faults::*;
use super::r620_service::Serviced;

const K: PageKey = PageKey {
    gpu: 0xd00,
    va_space: 0x1_2345_6000,
    page: 0x5500_0000_1000,
};

/// Page `i` of a full table, spread over as many VA spaces of K's GPU as their share of the table needs.
fn spread(i: u64) -> PageKey {
    PageKey {
        va_space: K.va_space + (i / DEFERRED_PAGES_PER_VA_SPACE as u64) * 0x1000_0000,
        page: i << 12,
        ..K
    }
}

/// A page in a VA space of K's GPU that no [`spread`] page uses.
fn elsewhere(n: u64, page: u64) -> PageKey {
    PageKey {
        va_space: 0x9_0000_0000 + n * 0x1000_0000,
        page,
        ..K
    }
}

#[test]
fn a_fault_is_deferred_until_the_driver_answers() {
    let mut d = DeferredPages::EMPTY;
    assert_eq!(d.on_fault(K, false), Serviced::Deferred);
    assert!(d.has_queued());
    // the GPU faults again before the driver ran: still deferred, queued once
    assert_eq!(d.on_fault(K, false), Serviced::Deferred);
    assert_eq!(d.next_queued(), Some((K, false)));
    assert_eq!(d.next_queued(), None);
    assert_eq!(d.on_fault(K, false), Serviced::Deferred);
    d.resolved(K, false, true);
    assert_eq!(d.state(&K), Some(State::Mapped));
    // the next fault is replayed and the entry goes
    assert_eq!(d.on_fault(K, false), Serviced::Mapped);
    assert_eq!(d.state(&K), None);
}

#[test]
fn a_failed_page_stays_failed_until_the_pass_of_its_cancel_ended() {
    let mut d = DeferredPages::EMPTY;
    assert_eq!(d.on_fault(K, true), Serviced::Deferred);
    assert_eq!(d.next_queued(), Some((K, true)));
    d.resolved(K, true, false);
    assert!(
        d.recheck(K, false),
        "confirmed under the locks it depends on"
    );
    assert_eq!(d.on_fault(K, true), Serviced::WritesDenied);
    // the precise cancel refetches the fault: it finds the same answer
    assert_eq!(d.on_fault(K, true), Serviced::WritesDenied);
    assert!(!d.has_queued(), "a refetch queued the page again");
    // a pass whose cancel failed (no cancel completed) keeps the answer for the next attempt
    d.pass_ended(K.gpu);
    assert_eq!(d.state(&K), Some(State::Failed));
    // a cancel of another page, or of a page not failed, changes nothing
    d.cancelled(PageKey {
        page: K.page + 0x1000,
        ..K
    });
    // (its fault is looked up again in that pass, so it does not age out)
    assert_eq!(d.on_fault(K, true), Serviced::WritesDenied);
    d.pass_ended(K.gpu);
    assert_eq!(d.state(&K), Some(State::Failed));
    d.cancelled(K);
    // another engine's write on the page in the same pass is cancelled too
    assert_eq!(d.on_fault(K, true), Serviced::WritesDenied);
    // another GPU's pass ending leaves it
    d.pass_ended(K.gpu + 1);
    assert_eq!(d.state(&K), Some(State::Failed));
    d.pass_ended(K.gpu);
    assert_eq!(d.state(&K), None);
    // a later fault there is a new attempt
    assert_eq!(d.on_fault(K, true), Serviced::Deferred);
    d.cancelled(K);
    d.pass_ended(K.gpu);
    assert_eq!(d.state(&K), Some(State::Queued));
    // and a cancel left from an earlier failure does not end a new one
    assert_eq!(d.next_queued(), Some((K, true)));
    d.resolved(K, true, false);
    d.pass_ended(K.gpu);
    assert_eq!(d.state(&K), Some(State::Failed));
}

#[test]
fn a_full_table_makes_room_from_a_mapped_page_first() {
    let mut d = DeferredPages::EMPTY;
    for i in 0..DEFERRED_PAGES as u64 {
        assert_eq!(d.on_fault(spread(i), false), Serviced::Deferred);
    }
    while let Some((k, _)) = d.next_queued() {
        // the first page is mapped, every other one failed
        d.resolved(k, false, k == spread(0));
    }
    let late = elsewhere(0, 0x7fff_f000);
    assert_eq!(d.on_fault(late, false), Serviced::Deferred);
    assert_eq!(d.state(&late), Some(State::Queued));
    assert_eq!(d.state(&spread(0)), None, "the mapped page made room");
    // never a failed one: the cancels of its faults depend on it
    let later = elsewhere(1, 0x7ffe_f000);
    assert_eq!(d.on_fault(later, false), Serviced::Deferred);
    assert_eq!(d.state(&later), None);
    let failed = (1..DEFERRED_PAGES as u64)
        .filter(|&i| d.state(&spread(i)) == Some(State::Failed))
        .count();
    assert_eq!(failed, DEFERRED_PAGES - 1);
}

#[test]
fn one_va_space_holds_at_most_its_share_of_the_table() {
    let mut d = DeferredPages::EMPTY;
    for i in 0..DEFERRED_PAGES_PER_VA_SPACE as u64 {
        assert_eq!(
            d.on_fault(PageKey { page: i << 12, ..K }, false),
            Serviced::Deferred
        );
    }
    let over = PageKey {
        page: 0x7fff_f000,
        ..K
    };
    assert_eq!(d.on_fault(over, false), Serviced::Deferred);
    assert_eq!(
        d.state(&over),
        None,
        "not queued: its VA space holds its share"
    );
    // the same VA space on another GPU, and another VA space, still get entries
    let other_gpu = PageKey {
        gpu: K.gpu + 1,
        ..over
    };
    assert_eq!(d.on_fault(other_gpu, false), Serviced::Deferred);
    assert_eq!(d.state(&other_gpu), Some(State::Queued));
    let other = elsewhere(0, over.page);
    assert_eq!(d.on_fault(other, false), Serviced::Deferred);
    assert_eq!(d.state(&other), Some(State::Queued));
    // an entry of its own that goes makes room again
    let first = PageKey { page: 0, ..K };
    assert_eq!(d.next_queued(), Some((first, false)));
    d.resolved(first, false, true);
    assert_eq!(d.on_fault(first, false), Serviced::Mapped);
    assert_eq!(d.on_fault(over, false), Serviced::Deferred);
    assert_eq!(d.state(&over), Some(State::Queued));
}

#[test]
fn a_released_channel_takes_the_failed_pages_of_its_va_space() {
    let mut d = DeferredPages::EMPTY;
    let mapped = PageKey {
        page: K.page + 0x1000,
        ..K
    };
    let other = elsewhere(0, K.page);
    for k in [K, mapped, other] {
        assert_eq!(d.on_fault(k, false), Serviced::Deferred);
    }
    while let Some((k, _)) = d.next_queued() {
        d.resolved(k, false, k == mapped);
    }
    // unfinished work of the VA space: one page being resolved, one queued
    let resolving = PageKey {
        page: K.page + 0x2000,
        ..K
    };
    let queued = PageKey {
        page: K.page + 0x3000,
        ..K
    };
    for k in [resolving, queued] {
        assert_eq!(d.on_fault(k, false), Serviced::Deferred);
    }
    assert_eq!(d.next_queued(), Some((resolving, false)));
    d.channel_released(K.gpu, K.va_space);
    // the released channel's late failure is not recorded for a successor's fault
    d.resolved(resolving, false, false);
    assert_eq!(d.state(&resolving), None);
    assert_eq!(d.state(&queued), None);
    assert_eq!(
        d.state(&K),
        None,
        "no answer left for another channel's fault after the page became pageable"
    );
    assert_eq!(d.state(&mapped), Some(State::Mapped));
    assert_eq!(d.state(&other), Some(State::Failed));
    assert_eq!(d.on_fault(K, false), Serviced::Deferred);
}

/// A VA space at its share makes room from its own mapped pages, so answers no fault came back for do not keep its
/// new pages from HMM; its failed pages stay for their cancels, and another VA space's mapped page does not make room
/// for it.
#[test]
fn a_va_space_at_its_share_replaces_its_own_mapped_pages() {
    let mut d = DeferredPages::EMPTY;
    let page = |i: u64| PageKey { page: i << 12, ..K };
    let share = DEFERRED_PAGES_PER_VA_SPACE as u64;
    let other = elsewhere(0, K.page);
    assert_eq!(d.on_fault(other, false), Serviced::Deferred);
    for i in 0..share {
        assert_eq!(d.on_fault(page(i), false), Serviced::Deferred);
    }
    // page 0 and the other VA space's page mapped, the rest failed
    while let Some((k, _)) = d.next_queued() {
        d.resolved(k, false, k == page(0) || k == other);
    }
    let failed = |d: &DeferredPages| {
        (1..share)
            .filter(|&i| d.state(&page(i)) == Some(State::Failed))
            .count()
    };
    assert_eq!(d.on_fault(page(100), false), Serviced::Deferred);
    assert_eq!(d.state(&page(100)), Some(State::Queued));
    assert_eq!(d.state(&page(0)), None, "its mapped page made room");
    assert_eq!(d.state(&other), Some(State::Mapped));
    assert_eq!(failed(&d), DEFERRED_PAGES_PER_VA_SPACE - 1);
    assert_eq!(d.on_fault(page(101), false), Serviced::Deferred);
    assert_eq!(d.state(&page(101)), None, "not in place of a failed one");
    assert_eq!(failed(&d), DEFERRED_PAGES_PER_VA_SPACE - 1);
    // once a cancel's pass released a failed page, the share has room again
    d.cancelled(page(1));
    d.pass_ended(K.gpu);
    assert_eq!(d.on_fault(page(101), false), Serviced::Deferred);
    assert_eq!(d.state(&page(101)), Some(State::Queued));
    assert_eq!(d.state(&other), Some(State::Mapped));
}

/// A failure covers the access it was resolved for: a failed read every access, a failed write (a read-only VMA,
/// say) only writes and atomics, so another engine's read of the page is not cancelled with the write.
#[test]
fn a_failed_write_does_not_cancel_a_read_of_the_page() {
    let mut d = DeferredPages::EMPTY;
    // a write and a read together: the entry is resolved for the write, which fails
    assert_eq!(d.on_fault(K, true), Serviced::Deferred);
    assert_eq!(d.on_fault(K, false), Serviced::Deferred);
    assert_eq!(d.next_queued(), Some((K, true)));
    d.resolved(K, true, false);
    assert!(d.recheck(K, false));
    assert_eq!(d.on_fault(K, true), Serviced::WritesDenied);
    assert_eq!(d.on_fault(K, false), Serviced::Deferred, "the read waits");
    assert_eq!(d.state(&K), Some(State::Failed));
    // the write's cancel released the entry: the read is resolved on its own
    d.cancelled(K);
    d.pass_ended(K.gpu);
    assert_eq!(d.on_fault(K, false), Serviced::Deferred);
    assert_eq!(d.next_queued(), Some((K, false)));
    d.resolved(K, false, true);
    assert_eq!(d.on_fault(K, false), Serviced::Mapped);
    // a failed read covers a write too
    assert_eq!(d.on_fault(K, false), Serviced::Deferred);
    assert_eq!(d.next_queued(), Some((K, false)));
    d.resolved(K, false, false);
    assert!(d.recheck(K, false));
    assert_eq!(d.on_fault(K, true), Serviced::NotManaged);
}

/// A failed answer no fault looks up (its faults were cancelled instance-wide, or a refetch found none) goes after
/// [`FAILED_IDLE_PASSES`] complete passes of its GPU, so it does not keep its slot from the table for good; one that
/// a fault looks up stays for its cancel.
#[test]
fn a_failed_page_no_fault_looks_up_goes_after_idle_passes() {
    let mut d = DeferredPages::EMPTY;
    assert_eq!(d.on_fault(K, true), Serviced::Deferred);
    assert_eq!(d.next_queued(), Some((K, true)));
    d.resolved(K, true, false);
    assert!(d.recheck(K, false));
    // another GPU's passes do not age it
    for _ in 0..FAILED_IDLE_PASSES {
        d.pass_ended(K.gpu + 1);
    }
    assert_eq!(d.state(&K), Some(State::Failed));
    // a pass whose fault looked it up keeps it
    for _ in 0..FAILED_IDLE_PASSES {
        assert_eq!(d.on_fault(K, true), Serviced::WritesDenied);
        d.pass_ended(K.gpu);
    }
    assert_eq!(d.state(&K), Some(State::Failed));
    for _ in 1..FAILED_IDLE_PASSES {
        d.pass_ended(K.gpu);
    }
    assert_eq!(d.state(&K), Some(State::Failed));
    d.pass_ended(K.gpu);
    assert_eq!(d.state(&K), None, "idle for FAILED_IDLE_PASSES passes");
    // a later fault there is a new attempt
    assert_eq!(d.on_fault(K, true), Serviced::Deferred);
}

/// A GPU whose pass no longer runs gives back every slot it held, and the driver's late answer is not recorded;
/// other GPUs' pages stay.
#[test]
fn a_skipped_gpu_gives_back_its_slots() {
    let mut d = DeferredPages::EMPTY;
    let other = PageKey {
        gpu: K.gpu + 1,
        ..K
    };
    assert_eq!(d.on_fault(K, false), Serviced::Deferred);
    assert_eq!(d.on_fault(other, false), Serviced::Deferred);
    assert_eq!(d.next_queued(), Some((K, false)));
    d.forget_gpu(K.gpu);
    assert_eq!(d.state(&K), None);
    d.resolved(K, false, false);
    assert_eq!(d.state(&K), None, "a late failure is not recorded");
    assert_eq!(d.state(&other), Some(State::Queued));
}

#[test]
fn a_write_after_a_read_is_resolved_again_for_the_write() {
    let mut d = DeferredPages::EMPTY;
    assert_eq!(d.on_fault(K, false), Serviced::Deferred);
    assert_eq!(d.next_queued(), Some((K, false)));
    // a write arrives while the read resolves: the read's result does not stand for it
    assert_eq!(d.on_fault(K, true), Serviced::Deferred);
    d.resolved(K, false, true);
    assert_eq!(d.state(&K), Some(State::Queued));
    assert_eq!(d.next_queued(), Some((K, true)));
    d.resolved(K, true, true);
    // and a write fault on a page mapped for a read only
    let r = PageKey {
        page: K.page + 0x1000,
        ..K
    };
    assert_eq!(d.on_fault(r, false), Serviced::Deferred);
    let _ = d.next_queued();
    d.resolved(r, false, true);
    assert_eq!(d.on_fault(r, true), Serviced::Deferred);
    assert_eq!(d.next_queued(), Some((r, true)));
    assert_eq!(d.on_fault(K, true), Serviced::Mapped);
}

#[test]
fn pages_of_a_gone_va_space_and_invalidated_pages_go() {
    let mut d = DeferredPages::EMPTY;
    let other = PageKey {
        va_space: 0x9_0000_0000,
        ..K
    };
    for k in [K, other] {
        assert_eq!(d.on_fault(k, false), Serviced::Deferred);
    }
    let (a, _) = d.next_queued().unwrap();
    d.forget_va_space(K.gpu, K.va_space);
    // its answer comes too late and is dropped
    d.resolved(a, false, true);
    assert_eq!(d.state(&K), None);
    assert_eq!(d.state(&other), Some(State::Queued));
    let _ = d.next_queued();
    d.resolved(other, false, true);
    d.invalidated(other);
    assert_eq!(d.on_fault(other, false), Serviced::Deferred);
}

#[test]
fn a_full_table_still_defers() {
    let mut d = DeferredPages::EMPTY;
    for i in 0..DEFERRED_PAGES as u64 {
        assert_eq!(d.on_fault(spread(i), false), Serviced::Deferred);
    }
    let late = elsewhere(0, 0x7fff_f000);
    assert_eq!(d.on_fault(late, false), Serviced::Deferred);
    assert_eq!(d.state(&late), None);
}

#[test]
fn a_page_the_driver_could_not_finish_is_queued_again() {
    let mut d = DeferredPages::EMPTY;
    assert_eq!(d.on_fault(K, false), Serviced::Deferred);
    assert_eq!(d.next_queued(), Some((K, false)));
    d.requeue(K);
    assert_eq!(d.state(&K), Some(State::Queued));
    assert_eq!(d.next_queued(), Some((K, false)));
    // only a page being resolved goes back to the queue
    d.resolved(K, false, true);
    d.requeue(K);
    assert_eq!(d.state(&K), Some(State::Mapped));
    // a pass that ended without answering: all its pages are queued again
    let other = PageKey {
        page: K.page + 0x2000,
        ..K
    };
    assert_eq!(d.on_fault(other, true), Serviced::Deferred);
    assert_eq!(d.next_queued(), Some((other, true)));
    d.requeue_resolving();
    assert_eq!(d.state(&other), Some(State::Queued));
    assert_eq!(d.state(&K), Some(State::Mapped));
}

/// Every entry answered (mapped): a new page takes an answered entry's place instead of going unqueued.
#[test]
fn a_full_table_of_answered_pages_makes_room_for_a_new_one() {
    let mut pages = DeferredPages::EMPTY;
    let key = |page: u64| PageKey {
        gpu: 1,
        va_space: 2 + (page / DEFERRED_PAGES_PER_VA_SPACE as u64) * 0x1000,
        page: page << 12,
    };
    for page in 0..DEFERRED_PAGES as u64 {
        assert_eq!(pages.on_fault(key(page), false), Serviced::Deferred);
        let (taken, _) = pages.next_queued().unwrap();
        pages.resolved(taken, false, true);
    }
    assert_eq!(pages.on_fault(key(1000), false), Serviced::Deferred);
    assert_eq!(pages.next_queued(), Some((key(1000), false)));
    // with every entry still queued, a new page is not queued
    let mut busy = DeferredPages::EMPTY;
    for page in 0..DEFERRED_PAGES as u64 {
        busy.on_fault(key(page), false);
    }
    assert_eq!(busy.on_fault(key(1000), false), Serviced::Deferred);
    assert_eq!(busy.state(&key(1000)), None);
}

/// #2975 review: a failure is decided under locks the driver drops before the GPU's fault comes back. Until the driver
/// confirmed it again under them, a fault it covers is deferred, not answered failed, and the page is wanted for
/// confirmation once per fault.
#[test]
fn an_unconfirmed_failure_is_deferred_and_wanted_for_confirmation() {
    let mut d = DeferredPages::EMPTY;
    assert_eq!(d.on_fault(K, false), Serviced::Deferred);
    assert_eq!(d.next_queued(), Some((K, false)));
    d.resolved(K, false, false);
    // a new failure is wanted at once, before any fault looked it up
    assert_eq!(d.next_denied(), Some((K, false)));
    assert_eq!(d.next_denied(), None, "given once");
    // the driver could not take the locks: the next fault is deferred and wants it again
    assert_eq!(d.on_fault(K, false), Serviced::Deferred);
    assert_eq!(d.on_fault(K, true), Serviced::Deferred);
    assert_eq!(d.state(&K), Some(State::Failed));
    assert_eq!(d.next_denied(), Some((K, false)));
    assert_eq!(d.next_denied(), None);
    // a looked-up unconfirmed answer does not age out under the faults that want it
    for _ in 0..FAILED_IDLE_PASSES {
        assert_eq!(d.on_fault(K, false), Serviced::Deferred);
        d.pass_ended(K.gpu);
    }
    assert_eq!(d.state(&K), Some(State::Failed));
}

/// #2975 review, the interleaving: HMM fails a page (no VMA), the process maps the page before the precise cancel's
/// refetch, and the refetched fault is serviced instead of cancelled: the confirmation under the mm's lock finds the
/// mapping and resolves the page again.
#[test]
fn a_page_mapped_after_its_failure_is_resolved_again_not_cancelled() {
    let mut d = DeferredPages::EMPTY;
    assert_eq!(d.on_fault(K, true), Serviced::Deferred);
    assert_eq!(d.next_queued(), Some((K, true)));
    d.failed_by_mapping(K, true);
    // the mapping changes here; the GPU's fault comes back
    assert_eq!(d.on_fault(K, true), Serviced::Deferred, "not WritesDenied");
    assert_eq!(d.next_denied(), Some((K, true)));
    assert!(!d.recheck(K, true), "serviceable now: not confirmed");
    assert_eq!(d.state(&K), Some(State::Queued));
    assert!(d.has_queued());
    assert_eq!(d.on_fault(K, true), Serviced::Deferred);
    assert_eq!(d.next_queued(), Some((K, true)));
    d.resolved(K, true, true);
    assert_eq!(d.on_fault(K, true), Serviced::Mapped);
    assert_eq!(d.state(&K), None);
}

/// A confirmed failure is answered while the driver holds the locks it was confirmed under, and only then: once it
/// dropped them ([`DeferredPages::disarm`]) a fault is deferred again until the next confirmation.
#[test]
fn a_confirmed_failure_is_answered_until_the_driver_drops_its_locks() {
    let mut d = DeferredPages::EMPTY;
    assert_eq!(d.on_fault(K, false), Serviced::Deferred);
    assert_eq!(d.next_queued(), Some((K, false)));
    d.resolved(K, false, false);
    assert_eq!(d.next_denied(), Some((K, false)));
    assert!(d.recheck(K, false));
    assert_eq!(d.on_fault(K, false), Serviced::NotManaged);
    assert_eq!(
        d.next_denied(),
        None,
        "a confirmed failure is not asked for"
    );
    d.disarm();
    assert_eq!(d.on_fault(K, false), Serviced::Deferred);
    assert_eq!(d.next_denied(), Some((K, false)));
    // a page not failed is not confirmed
    let other = PageKey {
        page: K.page + 0x1000,
        ..K
    };
    assert!(!d.recheck(other, false));
    assert_eq!(d.on_fault(other, false), Serviced::Deferred);
    assert!(!d.recheck(other, false), "queued, not failed");
    assert_eq!(d.state(&other), Some(State::Queued));
}

/// A page whose mapping allows the access but that fails again after it was resolved again (its `hmm_range_fault` or
/// DMA mapping fails) is confirmed the second time, so its fault is cancelled rather than deferred for ever.
#[test]
fn a_page_failing_again_after_its_retry_is_confirmed() {
    let mut d = DeferredPages::EMPTY;
    assert_eq!(d.on_fault(K, false), Serviced::Deferred);
    assert_eq!(d.next_queued(), Some((K, false)));
    d.resolved(K, false, false);
    assert_eq!(d.next_denied(), Some((K, false)));
    assert!(!d.recheck(K, true));
    assert_eq!(d.next_queued(), Some((K, false)));
    d.resolved(K, false, false);
    assert_eq!(d.next_denied(), Some((K, false)));
    assert!(d.recheck(K, true), "retried once already");
    assert_eq!(d.on_fault(K, false), Serviced::NotManaged);
    // the page's entry goes with its cancel; a later fault there starts over, with a retry of its own
    d.cancelled(K);
    d.pass_ended(K.gpu);
    assert_eq!(d.state(&K), None);
    assert_eq!(d.on_fault(K, false), Serviced::Deferred);
    assert_eq!(d.next_queued(), Some((K, false)));
    d.resolved(K, false, false);
    assert!(!d.recheck(K, true));
}

/// #2975 review (CodeRabbit, the second interleaving): a page failing for want of a VMA is resolved again once a VMA
/// is there, the VMA goes again while it is resolved, so HMM records a second failure the mapping caused, and a VMA
/// comes back before that failure's confirmation. The retry the first round spent does not confirm it: the mapping
/// changed since, so the page is resolved again, and its fault is not cancelled.
#[test]
fn a_retry_spent_under_one_mapping_does_not_confirm_a_failure_under_another() {
    let mut d = DeferredPages::EMPTY;
    assert_eq!(d.on_fault(K, false), Serviced::Deferred);
    assert_eq!(d.next_queued(), Some((K, false)));
    // an unchanged failure first (the DMA mapping failed): its one retry is spent
    d.resolved(K, false, false);
    assert_eq!(d.next_denied(), Some((K, false)));
    assert!(!d.recheck(K, true));
    assert_eq!(d.next_queued(), Some((K, false)));
    // the VMA is gone while the page is resolved again
    d.failed_by_mapping(K, false);
    assert_eq!(d.next_denied(), Some((K, false)));
    // and back at the confirmation: resolved again, not cancelled
    assert!(
        !d.recheck(K, true),
        "a mapping change since the failure is not confirmed"
    );
    assert_eq!(d.state(&K), Some(State::Queued));
    assert_eq!(d.on_fault(K, false), Serviced::Deferred);
    // as often as the process changes the mapping between a failure and its check
    assert_eq!(d.next_queued(), Some((K, false)));
    d.failed_by_mapping(K, false);
    assert_eq!(d.next_denied(), Some((K, false)));
    assert!(!d.recheck(K, true));
    // failures under the mapping that is there now: its own one retry, then confirmed
    assert_eq!(d.next_queued(), Some((K, false)));
    d.resolved(K, false, false);
    assert_eq!(d.next_denied(), Some((K, false)));
    assert!(
        !d.recheck(K, true),
        "the retry an earlier mapping spent is not this one's"
    );
    assert_eq!(d.next_queued(), Some((K, false)));
    d.resolved(K, false, false);
    assert_eq!(d.next_denied(), Some((K, false)));
    assert!(
        d.recheck(K, true),
        "an unchanged failure stops after its one retry"
    );
    assert_eq!(d.on_fault(K, false), Serviced::NotManaged);
    d.disarm();
}

/// #2975 review (JoshyDo): a page past the end of its mapped file fails in `hmm_range_fault` under a mapping that allows
/// the access, and the file grows after the failure, without an unmap that would report it. The confirmation looks the
/// page up again: while it still fails its fault is cancelled, and once it is there the page is resolved again, however
/// often it was before.
#[test]
fn a_page_that_came_without_an_unmap_is_resolved_again_not_cancelled() {
    let mut d = DeferredPages::EMPTY;
    assert_eq!(d.on_fault(K, false), Serviced::Deferred);
    assert_eq!(d.next_queued(), Some((K, false)));
    // a DMA mapping that failed first: the retry is spent
    d.resolved(K, false, false);
    assert_eq!(d.next_denied(), Some((K, false)));
    assert!(!d.recheck(K, true));
    // the file was truncated below the page meanwhile, and grows again before the confirmation, twice
    for _ in 0..2 {
        assert_eq!(d.next_queued(), Some((K, false)));
        d.failed_by_mapping(K, false);
        assert_eq!(d.next_denied(), Some((K, false)));
        assert!(!d.recheck(K, true), "the page is there now");
        assert_eq!(d.on_fault(K, false), Serviced::Deferred);
    }
    // it does not grow: the page still fails at the confirmation
    assert_eq!(d.next_queued(), Some((K, false)));
    d.failed_by_mapping(K, false);
    assert_eq!(d.next_denied(), Some((K, false)));
    assert!(d.recheck(K, false));
    assert_eq!(d.on_fault(K, false), Serviced::NotManaged);
    d.disarm();
}

/// A failure the mapping caused that is still the mapping's at its check (no VMA there yet) is confirmed; one whose
/// mapping changed spends no retry, so the first failure under a mapping that allows the access still has its own.
#[test]
fn a_failure_the_mapping_caused_is_confirmed_while_the_mapping_stays_and_spends_no_retry() {
    let mut d = DeferredPages::EMPTY;
    assert_eq!(d.on_fault(K, true), Serviced::Deferred);
    assert_eq!(d.next_queued(), Some((K, true)));
    d.failed_by_mapping(K, true);
    assert_eq!(d.next_denied(), Some((K, true)));
    assert!(d.recheck(K, false), "the mapping still refuses the write");
    assert_eq!(d.on_fault(K, true), Serviced::WritesDenied);
    d.disarm();
    // the process makes the page writable before the next check
    assert_eq!(d.on_fault(K, true), Serviced::Deferred);
    assert_eq!(d.next_denied(), Some((K, true)));
    assert!(!d.recheck(K, true));
    assert_eq!(d.next_queued(), Some((K, true)));
    // the DMA mapping fails under the writable mapping: the retry is still there
    d.resolved(K, true, false);
    assert_eq!(d.next_denied(), Some((K, true)));
    assert!(!d.recheck(K, true), "the mapping change spent no retry");
    assert_eq!(d.next_queued(), Some((K, true)));
    d.resolved(K, true, false);
    assert_eq!(d.next_denied(), Some((K, true)));
    assert!(d.recheck(K, true));
    d.disarm();
}

/// #2975 review (CodeRabbit): a failure under a mapping that allowed the access, its retry spent, then that mapping
/// replaced by another that allows it too: the failure is not confirmed under the new mapping, whether the old one
/// went after the failure, while the page was resolved, or while it was queued for that retry (its next resolution is
/// then the new mapping's first). Failures under the new mapping stop after its one retry.
#[test]
fn a_failure_is_not_confirmed_under_a_mapping_that_replaced_an_allowing_one() {
    let end = K.page + 0x1000;
    for gone_in in [State::Queued, State::Resolving, State::Failed] {
        let mut d = DeferredPages::EMPTY;
        assert_eq!(d.on_fault(K, false), Serviced::Deferred);
        assert_eq!(d.next_queued(), Some((K, false)));
        d.resolved(K, false, false);
        assert_eq!(d.next_denied(), Some((K, false)));
        assert!(!d.recheck(K, true), "the first mapping's retry");
        let unmap = |d: &mut DeferredPages| {
            if d.state(&K) == Some(gone_in) {
                d.mapping_gone(K.gpu, K.va_space, K.page, end);
            }
        };
        unmap(&mut d);
        assert_eq!(d.next_queued(), Some((K, false)));
        unmap(&mut d);
        if gone_in != State::Queued {
            d.resolved(K, false, false);
            unmap(&mut d);
            assert_eq!(d.next_denied(), Some((K, false)));
            assert!(!d.recheck(K, true), "another mapping is there now");
            assert_eq!(d.state(&K), Some(State::Queued));
            assert_eq!(d.next_queued(), Some((K, false)));
        }
        // the new mapping fails too: one retry of its own, then confirmed
        d.resolved(K, false, false);
        assert_eq!(d.next_denied(), Some((K, false)));
        assert!(!d.recheck(K, true));
        assert_eq!(d.next_queued(), Some((K, false)));
        d.resolved(K, false, false);
        assert_eq!(d.next_denied(), Some((K, false)));
        assert!(d.recheck(K, true), "an unchanged failure stops");
        assert_eq!(d.on_fault(K, false), Serviced::NotManaged);
        d.disarm();
    }
}

/// The mapping goes while the page is being resolved, and the resolution ends without an answer: the next one starts
/// with the new mapping's retry. Without an unmap a page queued again keeps the retry it spent.
#[test]
fn a_page_queued_again_after_an_unmap_has_the_new_mappings_retry() {
    let requeues: [fn(&mut DeferredPages); 2] = [|d| d.requeue(K), |d| d.requeue_resolving()];
    for requeue in requeues {
        for unmapped in [true, false] {
            let mut d = DeferredPages::EMPTY;
            assert_eq!(d.on_fault(K, false), Serviced::Deferred);
            assert_eq!(d.next_queued(), Some((K, false)));
            d.resolved(K, false, false);
            assert!(!d.recheck(K, true), "the first mapping's retry");
            assert_eq!(d.next_queued(), Some((K, false)));
            if unmapped {
                d.mapping_gone(K.gpu, K.va_space, K.page, K.page + 0x1000);
            }
            requeue(&mut d);
            assert_eq!(d.next_queued(), Some((K, false)));
            d.resolved(K, false, false);
            if unmapped {
                assert!(!d.recheck(K, true), "the new mapping's retry");
                assert_eq!(d.next_queued(), Some((K, false)));
                d.resolved(K, false, false);
            }
            assert!(d.recheck(K, true), "an unchanged failure stops");
        }
    }
}

/// An unmap changes only the pages it covers, in its own GPU VA space, and with no mapping there afterwards the
/// failure is confirmed.
#[test]
fn an_unmap_elsewhere_leaves_a_failure_and_an_unmapped_page_is_confirmed() {
    let mut d = DeferredPages::EMPTY;
    let end = K.page + 0x1000;
    assert_eq!(d.on_fault(K, false), Serviced::Deferred);
    assert_eq!(d.next_queued(), Some((K, false)));
    d.resolved(K, false, false);
    assert!(!d.recheck(K, true));
    assert_eq!(d.next_queued(), Some((K, false)));
    d.resolved(K, false, false);
    d.mapping_gone(K.gpu + 1, K.va_space, K.page, end);
    d.mapping_gone(K.gpu, K.va_space + 0x1000, K.page, end);
    d.mapping_gone(K.gpu, K.va_space, end, end + 0x1000);
    d.mapping_gone(K.gpu, K.va_space, K.page - 0x1000, K.page);
    assert!(d.recheck(K, true), "the mapping it failed under twice");
    d.disarm();
    d.mapping_gone(K.gpu, K.va_space, K.page - 0x1000, end);
    assert!(d.recheck(K, false), "nothing mapped there now");
    d.disarm();
    assert!(!d.recheck(K, true), "mapped again since");
}
