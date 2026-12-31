// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use move_binary_format::{errors::*, partial_vm_error};
use smallvec::SmallVec;
use std::{
    cell::{Cell, RefCell},
    fmt::{self, Debug, Formatter},
    marker::PhantomData,
    mem::ManuallyDrop,
    ptr::NonNull,
    rc::Rc,
};

// -------------------------------------------------------------------------------------------------
// Thread Locals
// -------------------------------------------------------------------------------------------------

thread_local! {
    static RELEASE: Cell<*const ReleaseQueue> = const { Cell::new(std::ptr::null()) };
}

// -------------------------------------------------------------------------------------------------
// Types
// -------------------------------------------------------------------------------------------------

/// [SAFETY] Storage must own its payload and contain a stable, initially unborrowed header with
/// one strong reference.
/// Replacement must preserve the header's reference count and borrow state.
#[allow(unsafe_code, clippy::missing_safety_doc)]
pub unsafe trait CellValue: Sized + 'static {
    type Kind: Copy;
    type Storage: 'static;

    fn into_storage(self) -> Self::Storage;
    fn header(storage: &Self::Storage) -> &CellHeader<Self::Kind>;
    fn replace(guard: &mut MemBoxRefMut<'_, Self>, value: Self) -> Self;

    /// Returns whether dropping storage cannot drop another cell.
    fn is_leaf(_storage: &Self::Storage) -> bool {
        false
    }
}

#[derive(Clone, Copy)]
pub(in super::super) struct ThreadBound(PhantomData<Rc<()>>);

impl ThreadBound {
    pub(in super::super) const fn new() -> Self {
        Self(PhantomData)
    }
}

/// A mutable borrow sets bit 15 alone, while shared borrows occupy the lower 15 bits.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct BorrowState(u16);

#[repr(C)]
pub struct CellHeader<K> {
    strong_ref_count: Cell<u32>,
    borrow_state: Cell<BorrowState>,
    value_kind: Cell<K>,
}

#[repr(C)]
pub struct MemBox<T: CellValue> {
    storage: NonNull<T::Storage>,
    thread_bound: ThreadBound,
}

pub struct MemBoxRef<'a, T: CellValue> {
    storage: &'a T::Storage,
    _thread_bound: ThreadBound,
}

pub struct MemBoxRefMut<'a, T: CellValue> {
    storage: &'a T::Storage,
    _thread_bound: ThreadBound,
}

// -----------------------------------------------
// Release queue types

type PendingReleases = SmallVec<[ReleasedCell; 8]>;
type ReleaseQueue = RefCell<PendingReleases>;

struct ReleasedCell {
    pointer: NonNull<()>,
    release: unsafe fn(NonNull<()>),
}

struct DrainReleases<'a> {
    queue: &'a ReleaseQueue,
    active: &'a Cell<*const ReleaseQueue>,
}

struct ResetReleaseQueue<'a>(&'a Cell<*const ReleaseQueue>);

// -------------------------------------------------------------------------------------------------
// Impls
// -------------------------------------------------------------------------------------------------

impl BorrowState {
    const MUT_BORROW_BIT: u16 = 1 << 15;
    const SHARED_COUNT_MASK: u16 = !Self::MUT_BORROW_BIT;
    const MUTABLY_BORROWED: Self = Self(Self::MUT_BORROW_BIT);
    pub(super) const UNBORROWED: Self = Self(0);

    pub(super) fn is_mut_borrowed(&self) -> bool {
        self.0 & Self::MUT_BORROW_BIT != 0
    }

    pub(super) fn has_borrows(&self) -> bool {
        *self != Self::UNBORROWED
    }

    pub(super) fn try_borrow(&mut self) -> PartialVMResult<()> {
        if self.is_mut_borrowed() {
            return Err(partial_vm_error!(
                UNKNOWN_INVARIANT_VIOLATION_ERROR,
                "failed to borrow reference due to existing mutable borrow"
            ));
        }
        let new_count = self
            .0
            .checked_add(1)
            .filter(|count| *count <= Self::SHARED_COUNT_MASK)
            .ok_or_else(|| {
                partial_vm_error!(
                    UNKNOWN_INVARIANT_VIOLATION_ERROR,
                    "shared value borrow count overflow"
                )
            })?;
        self.0 = new_count;
        Ok(())
    }

    pub(super) fn try_borrow_mut(&mut self) -> PartialVMResult<()> {
        if self.has_borrows() {
            return Err(partial_vm_error!(
                UNKNOWN_INVARIANT_VIOLATION_ERROR,
                "failed to borrow mutable reference due to previous borrow"
            ));
        }
        *self = Self::MUTABLY_BORROWED;
        Ok(())
    }

    pub(super) fn release_borrow(&mut self) -> PartialVMResult<()> {
        let new_state = if self.is_mut_borrowed() {
            Self::UNBORROWED
        } else {
            Self(self.0.checked_sub(1).ok_or_else(|| {
                partial_vm_error!(UNKNOWN_INVARIANT_VIOLATION_ERROR, "no borrow to release")
            })?)
        };
        *self = new_state;
        Ok(())
    }
}

impl<K: Copy> CellHeader<K> {
    pub(in super::super) fn new(value_kind: K) -> Self {
        Self {
            strong_ref_count: Cell::new(1),
            borrow_state: Cell::new(BorrowState::UNBORROWED),
            value_kind: Cell::new(value_kind),
        }
    }

    pub(in super::super) fn value_kind(&self) -> K {
        self.value_kind.get()
    }

    fn has_borrows(&self) -> bool {
        self.borrow_state.get().has_borrows()
    }

    fn is_mut_borrowed(&self) -> bool {
        self.borrow_state.get().is_mut_borrowed()
    }

    fn try_borrow(&self) -> PartialVMResult<()> {
        let mut state = self.borrow_state.get();
        state.try_borrow()?;
        self.borrow_state.set(state);
        Ok(())
    }

    fn try_borrow_mut(&self) -> PartialVMResult<()> {
        let mut state = self.borrow_state.get();
        state.try_borrow_mut()?;
        self.borrow_state.set(state);
        Ok(())
    }

    fn release_borrow(&self) -> PartialVMResult<()> {
        let mut state = self.borrow_state.get();
        state.release_borrow()?;
        self.borrow_state.set(state);
        Ok(())
    }
}

pub(in super::super) const fn cell_layout<T: CellValue>() -> (usize, usize) {
    (size_of::<T::Storage>(), align_of::<T::Storage>())
}

impl<T: CellValue> MemBox<T> {
    pub fn new(value: T) -> Self {
        let storage = value.into_storage();
        debug_assert_eq!(T::header(&storage).strong_ref_count.get(), 1);
        debug_assert!(!T::header(&storage).has_borrows());
        Self {
            storage: NonNull::from(Box::leak(Box::new(storage))),
            thread_bound: ThreadBound::new(),
        }
    }

    pub fn try_borrow(&self) -> PartialVMResult<MemBoxRef<'_, T>> {
        let storage = self.storage();
        T::header(storage).try_borrow()?;
        Ok(MemBoxRef {
            storage,
            _thread_bound: ThreadBound::new(),
        })
    }

    /// Borrows the cell, panicking on conflicts or exhausted shared-borrow capacity.
    /// Use `try_borrow` in fallible production paths, reserving this for formatting, diagnostics, and tests.
    #[allow(clippy::expect_used)]
    pub fn borrow(&self) -> MemBoxRef<'_, T> {
        self.try_borrow()
            .expect("value is already mutably borrowed")
    }

    pub fn try_borrow_mut(&self) -> PartialVMResult<MemBoxRefMut<'_, T>> {
        let storage = self.storage();
        T::header(storage).try_borrow_mut()?;
        Ok(MemBoxRefMut {
            storage,
            _thread_bound: ThreadBound::new(),
        })
    }

    #[allow(clippy::expect_used)]
    pub fn replace(&mut self, value: T) -> T {
        self.try_replace(value).expect("value is already borrowed")
    }

    pub(crate) fn try_replace(&mut self, value: T) -> PartialVMResult<T> {
        let mut guard = self.try_borrow_mut().map_err(|_| {
            partial_vm_error!(
                UNKNOWN_INVARIANT_VIOLATION_ERROR,
                "failed to replace value due to existing borrow"
            )
        })?;
        Ok(T::replace(&mut guard, value))
    }

    pub(in super::super) fn value_kind(&self) -> T::Kind {
        T::header(self.storage()).value_kind()
    }

    pub(in super::super) fn ptr_clone(&self) -> Self {
        let header = T::header(self.storage());
        let count = header
            .strong_ref_count
            .get()
            .checked_add(1)
            .unwrap_or_else(|| std::process::abort());
        header.strong_ref_count.set(count);
        Self {
            storage: self.storage,
            thread_bound: ThreadBound::new(),
        }
    }

    pub(in super::super) fn ptr_eq(&self, other: &Self) -> bool {
        self.storage == other.storage
    }

    pub(in super::super) fn into_raw(self) -> NonNull<()> {
        ManuallyDrop::new(self).storage.cast()
    }
}

// -------------------------------------------------------------------------------------------------
// UNSAFE Impls
// -------------------------------------------------------------------------------------------------

impl<K: Copy> CellHeader<K> {
    /// [SAFETY] The caller must preserve the storage's kind and payload agreement without
    /// outstanding payload views.
    #[allow(unsafe_code)]
    pub(in super::super) unsafe fn replace_kind(&self, value_kind: K) -> K {
        self.value_kind.replace(value_kind)
    }
}

impl<T: CellValue> MemBox<T> {
    /// [SAFETY] The pointer must transfer one matching live strong reference previously returned
    /// by `into_raw`.
    #[allow(unsafe_code)]
    pub(in super::super) unsafe fn from_raw(pointer: NonNull<()>) -> Self {
        Self {
            storage: pointer.cast(),
            thread_bound: ThreadBound::new(),
        }
    }

    #[allow(unsafe_code)]
    fn storage(&self) -> &T::Storage {
        // [SAFETY] This handle retains a strong reference to the initialized storage.
        unsafe { self.storage.as_ref() }
    }
}

// -------------------------------------------------------------------------------------------------
// Trait Impls
// -------------------------------------------------------------------------------------------------

// -----------------------------------------------
// Ref impls

impl<T: CellValue> MemBoxRef<'_, T> {
    pub(in super::super) fn storage(&self) -> &T::Storage {
        self.storage
    }
}

impl<T: CellValue> MemBoxRefMut<'_, T> {
    pub(in super::super) fn storage(&self) -> &T::Storage {
        self.storage
    }
}

// -----------------------------------------------
// Drop impls

impl<T: CellValue> Drop for MemBoxRef<'_, T> {
    fn drop(&mut self) {
        let header = T::header(self.storage);
        assert!(
            header.has_borrows() && !header.is_mut_borrowed(),
            "shared guard has no shared borrow"
        );
        if header.release_borrow().is_err() {
            std::process::abort();
        }
    }
}

impl<T: CellValue> Drop for MemBoxRefMut<'_, T> {
    fn drop(&mut self) {
        let header = T::header(self.storage);
        assert!(
            header.is_mut_borrowed(),
            "mutable guard has no mutable borrow"
        );
        if header.release_borrow().is_err() {
            std::process::abort();
        }
    }
}

impl<T: CellValue> Drop for MemBox<T> {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        let header = T::header(self.storage());
        let count = header
            .strong_ref_count
            .get()
            .checked_sub(1)
            .unwrap_or_else(|| std::process::abort());
        header.strong_ref_count.set(count);
        if count != 0 {
            return;
        }
        assert!(!header.has_borrows(), "dropping a borrowed value cell");
        if T::is_leaf(self.storage()) {
            // [SAFETY] This unborrowed zero-count allocation has no child cell destructors and
            // retains its original storage type.
            unsafe { release_storage::<T>(self.storage.cast()) };
            return;
        }
        let released = ReleasedCell {
            pointer: self.storage.cast(),
            release: release_storage::<T>,
        };
        enqueue_release(released);
    }
}

impl Drop for DrainReleases<'_> {
    fn drop(&mut self) {
        let _reset = ResetReleaseQueue(self.active);
        drain_releases(self.queue);
    }
}

impl Drop for ResetReleaseQueue<'_> {
    fn drop(&mut self) {
        self.0.set(std::ptr::null());
    }
}

impl<T: CellValue> Debug for MemBox<T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(f, "MemBox[{:p}]", self.storage)
    }
}

// -------------------------------------------------------------------------------------------------
// UNSAFE Functions
// -------------------------------------------------------------------------------------------------

// -----------------------------------------------
// Release queue functions

#[allow(unsafe_code)]
// Enqueue a new cell to be released into the local thread's release queue, draining the queue if
// it was previously empty.
fn enqueue_release(released: ReleasedCell) {
    RELEASE.with(|active| {
        let current = active.get();
        if !current.is_null() {
            // [SAFETY] The outer release retains this queue and its reset guard throughout nested
            // destructor calls.
            unsafe { &*current }.borrow_mut().push(released);
            return;
        }
        let queue = RefCell::new(PendingReleases::new());
        let _drain = DrainReleases {
            queue: &queue,
            active,
        };
        active.set(&queue);
        queue.borrow_mut().push(released);
        drain_releases(&queue);
    });
}

#[allow(unsafe_code)]
// Drain all pending releases from the given queue, invoking each cell's original destructor.
fn drain_releases(queue: &ReleaseQueue) {
    loop {
        let next = queue.borrow_mut().pop();
        let Some(released) = next else {
            break;
        };
        // [SAFETY] Each entry owns one unborrowed zero-count storage allocation paired with its
        // original destructor.
        unsafe { (released.release)(released.pointer) };
    }
}

#[allow(unsafe_code)]
// Release the given storage allocation, invoking its original destructor and freeing its memory.
unsafe fn release_storage<T: CellValue>(pointer: NonNull<()>) {
    // [SAFETY] The caller owns this original zero-count storage allocation without outstanding
    // borrows.
    let storage = unsafe { Box::from_raw(pointer.cast::<T::Storage>().as_ptr()) };
    debug_assert_eq!(T::header(&storage).strong_ref_count.get(), 0);
    debug_assert!(!T::header(&storage).has_borrows());
    drop(storage);
}

// -------------------------------------------------------------------------------------------------
// Static size assertions
// -------------------------------------------------------------------------------------------------

const _: () = {
    assert!(size_of::<BorrowState>() == 2);
    assert!(align_of::<BorrowState>() == 2);
    assert!(size_of::<CellHeader<u16>>() == 8);
    assert!(std::mem::offset_of!(CellHeader<u16>, value_kind) == 6);
};

// -------------------------------------------------------------------------------------------------
// Test-only accessors
// -------------------------------------------------------------------------------------------------

#[cfg(test)]
impl BorrowState {
    pub(super) fn bits(&self) -> u16 {
        self.0
    }
}

#[cfg(test)]
impl<K: Copy> CellHeader<K> {
    pub(in super::super) fn counts(&self) -> (u32, u16) {
        (self.strong_ref_count.get(), self.borrow_state.get().bits())
    }
}

#[cfg(test)]
impl<T: CellValue> MemBox<T> {
    /// [SAFETY] This cycle-dropping helper can create reference cycles and must remain test-only.
    /// If you ever mark this not #[cfg(test)] you will have your VM implementor card revoked.
    #[allow(non_snake_case)]
    pub(crate) fn UNSAFE_ptr_clone(&self) -> Self {
        self.ptr_clone()
    }
}

#[cfg(test)]
pub(super) fn release_queue_is_idle() -> bool {
    RELEASE.with(|active| active.get().is_null())
}
