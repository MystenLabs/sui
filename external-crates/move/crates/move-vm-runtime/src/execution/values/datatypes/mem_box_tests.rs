// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::mem_box::{
    BorrowState, CellHeader, CellValue, MemBox, MemBoxRef, MemBoxRefMut, cell_layout,
    release_queue_is_idle,
};
use move_binary_format::errors::{Location, PartialVMResult};
use move_core_types::vm_status::StatusCode;
use static_assertions::assert_not_impl_any;
use std::{
    cell::{Cell, RefCell, UnsafeCell},
    rc::Rc,
};

fn assert_borrow_error(result: PartialVMResult<()>, expected_message: &str) {
    let error = result.err().map(|error| error.finish(Location::Undefined));
    assert_eq!(
        error.as_ref().map(|error| error.major_status()),
        Some(StatusCode::UNKNOWN_INVARIANT_VIOLATION_ERROR)
    );
    assert_eq!(
        error.as_ref().and_then(|error| error.message()),
        Some(expected_message)
    );
}

#[repr(C)]
pub struct TestStorage<T> {
    header: CellHeader<u16>,
    value: UnsafeCell<T>,
}

macro_rules! cell_value {
    ($name:ty) => {
        #[allow(unsafe_code)]
        // [SAFETY] TestStorage owns its value, initializes its header, and replacement only exchanges the exclusively borrowed payload.
        unsafe impl CellValue for $name {
            type Kind = u16;
            type Storage = TestStorage<Self>;
            fn into_storage(self) -> Self::Storage {
                TestStorage {
                    header: CellHeader::new(0),
                    value: UnsafeCell::new(self),
                }
            }
            fn header(storage: &Self::Storage) -> &CellHeader<u16> {
                &storage.header
            }
            fn replace(guard: &mut MemBoxRefMut<'_, Self>, value: Self) -> Self {
                // [SAFETY] The mutable guard borrow excludes outstanding payload views.
                unsafe { guard.storage().value.get().replace(value) }
            }
        }
    };
}

impl<T: CellValue<Storage = TestStorage<T>>> MemBoxRef<'_, T> {
    #[allow(unsafe_code)]
    fn get(&self) -> &T {
        // [SAFETY] The guard retains the initialized payload's shared borrow.
        unsafe { &*self.storage().value.get() }
    }
}

impl<T: CellValue<Storage = TestStorage<T>>> MemBoxRefMut<'_, T> {
    #[allow(unsafe_code)]
    fn get_mut(&mut self) -> &mut T {
        // [SAFETY] The mutable guard borrow excludes overlapping payload views.
        unsafe { &mut *self.storage().value.get() }
    }
}

struct Word(u64);
cell_value!(Word);

assert_not_impl_any!(MemBox<Word>: Send, Sync);
assert_not_impl_any!(MemBoxRef<'static, Word>: Send, Sync);
assert_not_impl_any!(MemBoxRefMut<'static, Word>: Send, Sync);

#[test]
fn compact_cell_layout() {
    assert_eq!(size_of::<BorrowState>(), 2);
    assert_eq!(align_of::<BorrowState>(), 2);
    assert_eq!(cell_layout::<Word>(), (16, 8));
    assert_eq!(size_of::<MemBox<Word>>(), 8);
}

#[test]
fn borrow_state_encoding_and_transitions() -> PartialVMResult<()> {
    let mut state = BorrowState::UNBORROWED;
    assert_eq!(state.bits(), 0);
    assert!(!state.has_borrows());
    assert!(!state.is_mut_borrowed());

    state.try_borrow()?;
    assert_eq!(state.bits(), 1);
    assert!(state.has_borrows());
    assert!(!state.is_mut_borrowed());
    state.release_borrow()?;
    assert_eq!(state, BorrowState::UNBORROWED);

    state.try_borrow_mut()?;
    assert_eq!(state.bits(), 0x8000);
    assert!(state.has_borrows());
    assert!(state.is_mut_borrowed());
    state.release_borrow()?;
    assert_eq!(state, BorrowState::UNBORROWED);
    Ok(())
}

#[test]
fn shared_borrow_counts_never_set_the_mutable_flag() -> PartialVMResult<()> {
    let mut state = BorrowState::UNBORROWED;
    for count in 1..=0x7fffu16 {
        state.try_borrow()?;
        assert_eq!(state.bits(), count);
        assert!(state.has_borrows());
        assert!(!state.is_mut_borrowed());
    }
    assert_borrow_error(state.try_borrow(), "shared value borrow count overflow");
    assert_eq!(state.bits(), 0x7fff);
    assert!(!state.is_mut_borrowed());
    for count in (0..0x7fffu16).rev() {
        state.release_borrow()?;
        assert_eq!(state.bits(), count);
        assert!(!state.is_mut_borrowed());
    }
    assert_eq!(state, BorrowState::UNBORROWED);
    state.try_borrow_mut()?;
    state.release_borrow()?;
    assert_eq!(state, BorrowState::UNBORROWED);
    Ok(())
}

#[test]
fn borrow_state_rejects_conflicting_borrows() -> PartialVMResult<()> {
    let mut shared = BorrowState::UNBORROWED;
    shared.try_borrow()?;
    let shared_before = shared;
    assert_borrow_error(
        shared.try_borrow_mut(),
        "failed to borrow mutable reference due to previous borrow",
    );
    assert_eq!(shared, shared_before);

    let mut mutable = BorrowState::UNBORROWED;
    mutable.try_borrow_mut()?;
    assert_borrow_error(
        mutable.try_borrow(),
        "failed to borrow reference due to existing mutable borrow",
    );
    assert_eq!(mutable.bits(), 0x8000);
    assert_borrow_error(
        mutable.try_borrow_mut(),
        "failed to borrow mutable reference due to previous borrow",
    );
    assert_eq!(mutable.bits(), 0x8000);
    Ok(())
}

#[test]
fn borrow_state_rejects_releasing_an_unborrowed_state() -> PartialVMResult<()> {
    let mut state = BorrowState::UNBORROWED;
    assert_borrow_error(state.release_borrow(), "no borrow to release");
    assert_eq!(state, BorrowState::UNBORROWED);
    state.try_borrow_mut()?;
    state.release_borrow()?;
    assert_eq!(state, BorrowState::UNBORROWED);
    Ok(())
}

#[test]
fn shared_handles_enforce_exclusive_borrowing() -> PartialVMResult<()> {
    let mut cell = MemBox::new(Word(42));
    let alias = cell.ptr_clone();
    assert!(cell.ptr_eq(&alias));
    let shared = alias.try_borrow()?;
    assert_eq!(shared.get().0, 42);
    assert!(cell.try_borrow_mut().is_err());
    assert!(cell.try_replace(Word(3)).is_err());
    drop(shared);

    let mut exclusive = alias.try_borrow_mut()?;
    assert!(cell.try_borrow().is_err());
    assert!(cell.try_borrow_mut().is_err());
    exclusive.get_mut().0 = 7;
    drop(exclusive);
    assert_eq!(cell.try_replace(Word(9))?.0, 7);
    assert_eq!(alias.try_borrow()?.get().0, 9);
    Ok(())
}

#[test]
fn dropping_one_shared_borrow_does_not_allow_mutable_borrowing() -> PartialVMResult<()> {
    let value = MemBox::new(Word(42));
    let first_borrow = value.try_borrow()?;
    let second_borrow = value.try_borrow()?;
    drop(first_borrow);
    assert!(value.try_borrow_mut().is_err());
    assert_eq!(second_borrow.get().0, 42);
    drop(second_borrow);
    assert!(value.try_borrow_mut().is_ok());
    Ok(())
}

#[test]
fn shared_borrow_overflow_does_not_corrupt_the_count() -> PartialVMResult<()> {
    let cell = MemBox::new(Word(1));
    let guards = (0..i16::MAX)
        .map(|_| cell.try_borrow())
        .collect::<PartialVMResult<Vec<_>>>()?;
    assert!(cell.try_borrow().is_err());
    assert!(cell.try_borrow_mut().is_err());
    drop(guards);
    assert!(cell.try_borrow_mut().is_ok());
    Ok(())
}

#[test]
#[allow(unsafe_code)]
fn raw_roundtrip_preserves_one_strong_reference() -> PartialVMResult<()> {
    let cell = MemBox::new(Word(42));
    let alias = cell.ptr_clone();
    let pointer = cell.into_raw();
    // [SAFETY] This pointer transfers ownership from the matching into_raw call exactly once.
    let cell = unsafe { MemBox::<Word>::from_raw(pointer) };
    assert!(cell.ptr_eq(&alias));
    drop(alias);
    assert_eq!(cell.try_borrow()?.get().0, 42);
    Ok(())
}

struct Record {
    id: usize,
    drops: Rc<RefCell<Vec<usize>>>,
}
impl Drop for Record {
    fn drop(&mut self) {
        self.drops.borrow_mut().push(self.id);
    }
}
cell_value!(Record);

struct Link {
    previous: Option<MemBox<Link>>,
    record: MemBox<Record>,
}
cell_value!(Link);

#[test]
fn mixed_payload_types_drop_iteratively_and_exactly_once() {
    let drops = Rc::new(RefCell::new(vec![]));
    let mut head = None;
    for id in 0..20_000 {
        head = Some(MemBox::new(Link {
            previous: head,
            record: MemBox::new(Record {
                id,
                drops: drops.clone(),
            }),
        }));
    }
    assert!(head.as_ref().is_some_and(|cell| {
        let borrowed = cell.borrow();
        let link = borrowed.get();
        link.previous.is_some() && link.record.borrow().get().id == 19_999
    }));
    drop(head);
    drops.borrow_mut().sort_unstable();
    assert_eq!(*drops.borrow(), (0..20_000).collect::<Vec<_>>());
    assert!(release_queue_is_idle());
}

struct Fanout(Vec<MemBox<Record>>);
cell_value!(Fanout);

#[test]
fn wide_destruction_releases_its_worklist_allocation() {
    let drops = Rc::new(RefCell::new(vec![]));
    let node = Fanout(
        (0..4096)
            .map(|id| {
                MemBox::new(Record {
                    id,
                    drops: drops.clone(),
                })
            })
            .collect(),
    );
    assert_eq!(node.0.len(), 4096);
    drop(MemBox::new(node));
    assert_eq!(drops.borrow().len(), 4096);
    assert!(release_queue_is_idle());
}

#[test]
fn cells_can_be_released_during_thread_local_destruction() {
    assert!(
        std::thread::spawn(|| {
            thread_local! {
                static ROOT: RefCell<Option<MemBox<Word>>> = const { RefCell::new(None) };
            }
            ROOT.with(|root| *root.borrow_mut() = Some(MemBox::new(Word(7))));
            drop(MemBox::new(Word(8)));
            assert!(release_queue_is_idle());
        })
        .join()
        .is_ok()
    );
}

struct PanicNode {
    child: MemBox<Record>,
    should_panic: Rc<Cell<bool>>,
}
impl Drop for PanicNode {
    fn drop(&mut self) {
        assert!(
            !self.should_panic.replace(false),
            "payload destructor panic"
        );
    }
}
cell_value!(PanicNode);

#[test]
fn destructor_unwinding_drains_children_and_restores_the_queue() {
    let drops = Rc::new(RefCell::new(vec![]));
    let node = MemBox::new(PanicNode {
        child: MemBox::new(Record {
            id: 0,
            drops: drops.clone(),
        }),
        should_panic: Rc::new(Cell::new(true)),
    });
    assert_eq!(node.borrow().get().child.borrow().get().id, 0);
    assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(node))).is_err());
    assert_eq!(*drops.borrow(), [0]);
    assert!(release_queue_is_idle());
    drop(MemBox::new(Record {
        id: 1,
        drops: drops.clone(),
    }));
    assert_eq!(*drops.borrow(), [0, 1]);
}
