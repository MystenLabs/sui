// Copyright (c) The Diem Core Contributors
// Copyright (c) The Move Contributors
// SPDX-License-Identifier: Apache-2.0

use std::{
    alloc::{self, Layout},
    marker::PhantomData,
    mem::{ManuallyDrop, align_of, size_of},
    ptr::{self, NonNull},
    slice,
};

// -------------------------------------------------------------------------------------------------
// Constants
// -------------------------------------------------------------------------------------------------

const SPLIT_STORAGE_MIN_ALLOCATION: usize = 4096;

// -------------------------------------------------------------------------------------------------
// Types
// -------------------------------------------------------------------------------------------------

#[repr(C)]
struct VecHeader {
    len: u32,
    cap: u32,
}

#[repr(C)]
struct SplitVecHeader {
    header: VecHeader,
    data: NonNull<()>,
}

#[repr(transparent)]
pub struct ThinVec<T> {
    header: NonNull<VecHeader>,
    marker: PhantomData<T>,
}

#[repr(transparent)]
pub(in super::super) struct ThinSlice<T>(ThinVec<T>);

/// Exhausted iterators retain no allocation.
pub struct ThinIntoIter<T> {
    values: ThinVec<T>,
    front: usize,
}

#[repr(C)]
struct TaggedHeader {
    len: u32,
    tag: u16,
    padding: u16,
}

#[repr(transparent)]
pub(in super::super) struct TaggedThinSlice<T> {
    header: NonNull<TaggedHeader>,
    marker: PhantomData<T>,
}

// -------------------------------------------------------------------------------------------------
// Impls
// -------------------------------------------------------------------------------------------------

impl<T> ThinVec<T> {
    const OFFSET: usize = size_of::<VecHeader>().next_multiple_of(align_of::<T>());

    const SPLIT_CAPACITY: usize = if size_of::<T>() == 0 {
        usize::MAX
    } else {
        let remaining = SPLIT_STORAGE_MIN_ALLOCATION.saturating_sub(Self::OFFSET);
        remaining / size_of::<T>() + (remaining % size_of::<T>() != 0) as usize
    };

    pub fn new() -> Self {
        Self {
            header: Self::dangling(),
            marker: PhantomData,
        }
    }

    fn dangling() -> NonNull<VecHeader> {
        NonNull::dangling()
    }

    fn uses_split_storage(capacity: usize) -> bool {
        size_of::<T>() != 0 && capacity >= Self::SPLIT_CAPACITY
    }

    fn split_storage(&self) -> bool {
        self.allocated() && Self::uses_split_storage(self.header().cap as usize)
    }

    pub fn from_vec(values: Vec<T>) -> Self {
        let mut result = Self::with_capacity(values.len());
        for value in values {
            result.push(value);
        }
        result
    }

    fn allocated(&self) -> bool {
        self.header != Self::dangling()
    }

    pub fn len(&self) -> usize {
        self.header().len as usize
    }

    pub fn capacity(&self) -> usize {
        self.header().cap as usize
    }

    pub fn is_empty(&self) -> bool {
        self.header().len == 0
    }

    pub fn iter(&self) -> slice::Iter<'_, T> {
        self.as_slice().iter()
    }

    pub fn reverse(&mut self) {
        self.as_mut_slice().reverse();
    }

    pub fn swap(&mut self, a: usize, b: usize) {
        self.as_mut_slice().swap(a, b);
    }

    pub fn into_raw(self) -> NonNull<()> {
        ManuallyDrop::new(self).header.cast()
    }
}

impl<T> ThinSlice<T> {
    pub fn from_vec(values: Vec<T>) -> Self {
        Self(ThinVec::from_vec(values))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn as_slice(&self) -> &[T] {
        self.0.as_slice()
    }

    pub fn into_raw(self) -> NonNull<()> {
        self.0.into_raw()
    }
}

impl<T> TaggedThinSlice<T> {
    const OFFSET: usize = size_of::<TaggedHeader>().next_multiple_of(align_of::<T>());

    fn data(&self) -> *mut T {
        self.header
            .as_ptr()
            .cast::<u8>()
            .wrapping_add(Self::OFFSET)
            .cast()
    }

    pub fn into_raw(self) -> NonNull<()> {
        ManuallyDrop::new(self).header.cast()
    }
}

// -------------------------------------------------------------------------------------------------
// UNSAFE Impls
// -------------------------------------------------------------------------------------------------

impl<T> ThinVec<T> {
    #[allow(unsafe_code)]
    fn with_capacity(capacity: usize) -> Self {
        if capacity == 0 {
            return Self::new();
        }
        let cap = header_len(capacity);
        if Self::uses_split_storage(capacity) {
            let data_layout =
                Layout::array::<T>(capacity).unwrap_or_else(|_| std::process::abort());
            // [SAFETY] The nonzero layout contains capacity aligned element slots.
            let data = NonNull::new(unsafe { alloc::alloc(data_layout) }.cast())
                .unwrap_or_else(|| alloc::handle_alloc_error(data_layout));
            let header_layout = Layout::new::<SplitVecHeader>();
            // [SAFETY] The layout contains one split header.
            let split_header =
                NonNull::new(unsafe { alloc::alloc(header_layout) }.cast::<SplitVecHeader>())
                    .unwrap_or_else(|| alloc::handle_alloc_error(header_layout));
            // [SAFETY] Both allocations are live and the split header is uninitialized.
            unsafe {
                split_header.as_ptr().write(SplitVecHeader {
                    header: VecHeader { len: 0, cap },
                    data,
                })
            };
            Self {
                header: split_header.cast(),
                marker: PhantomData,
            }
        } else {
            let layout = allocation_layout::<VecHeader, T>(capacity);
            // [SAFETY] The nonzero layout contains an aligned header and capacity elements.
            let raw = unsafe { alloc::alloc(layout) };
            let header = NonNull::new(raw.cast::<VecHeader>())
                .unwrap_or_else(|| alloc::handle_alloc_error(layout));
            // [SAFETY] The allocation has space and alignment for this initialized header.
            unsafe { header.as_ptr().write(VecHeader { len: 0, cap }) };
            Self {
                header,
                marker: PhantomData,
            }
        }
    }

    #[allow(unsafe_code)]
    fn header(&self) -> &VecHeader {
        if !self.allocated() {
            static EMPTY: VecHeader = VecHeader { len: 0, cap: 0 };
            &EMPTY
        } else {
            // [SAFETY] An allocated vector owns a live initialized header for its entire lifetime.
            unsafe { self.header.as_ref() }
        }
    }

    #[allow(unsafe_code)]
    fn header_mut(&mut self) -> &mut VecHeader {
        assert!(self.allocated());
        // [SAFETY] The vector exclusively owns this initialized header through its mutable borrow.
        unsafe { self.header.as_mut() }
    }

    #[allow(unsafe_code)]
    fn data(&self) -> *mut T {
        if !self.allocated() {
            return NonNull::<T>::dangling().as_ptr();
        }
        if self.split_storage() {
            // [SAFETY] A split header contains the live element allocation selected by its capacity.
            unsafe {
                self.header
                    .cast::<SplitVecHeader>()
                    .as_ref()
                    .data
                    .as_ptr()
                    .cast()
            }
        } else {
            self.header
                .as_ptr()
                .cast::<u8>()
                .wrapping_add(Self::OFFSET)
                .cast()
        }
    }

    #[allow(unsafe_code)]
    pub fn as_slice(&self) -> &[T] {
        if self.is_empty() {
            return &[];
        }
        // [SAFETY] The allocation contains len initialized aligned elements, shared-borrowed through self.
        unsafe { slice::from_raw_parts(self.data(), self.len()) }
    }

    #[allow(unsafe_code)]
    pub fn as_mut_slice(&mut self) -> &mut [T] {
        if self.is_empty() {
            return &mut [];
        }
        // [SAFETY] The allocation contains len initialized aligned elements, exclusively borrowed through self.
        unsafe { slice::from_raw_parts_mut(self.data(), self.len()) }
    }

    #[allow(unsafe_code)]
    pub fn push(&mut self, value: T) {
        if self.len() == self.capacity() {
            self.reserve(1);
        }
        let len = self.len();
        let new_len = self
            .header()
            .len
            .checked_add(1)
            .unwrap_or_else(|| std::process::abort());
        // [SAFETY] Reservation leaves an uninitialized slot at len, and self owns the allocation exclusively.
        unsafe { self.data().add(len).write(value) };
        self.header_mut().len = new_len;
    }

    #[allow(unsafe_code)]
    fn reserve(&mut self, additional: usize) {
        let required = self
            .header()
            .len
            .checked_add(header_len(additional))
            .unwrap_or_else(|| std::process::abort()) as usize;
        let old_cap = self.capacity();
        if required <= old_cap {
            return;
        }
        let new_cap = old_cap
            .checked_mul(2)
            .unwrap_or_else(|| std::process::abort())
            .max(required)
            .max(4)
            .min(u32::MAX as usize);
        assert!(new_cap > old_cap, "thin vector capacity exhausted");
        let mut replacement = Self::with_capacity(new_cap);
        let len = self.len();
        if len != 0 {
            // [SAFETY] Separate allocations contain len initialized source elements and enough uninitialized destination slots.
            unsafe { ptr::copy_nonoverlapping(self.data(), replacement.data(), len) };
        }
        replacement.header_mut().len = header_len(len);
        if self.allocated() {
            self.header_mut().len = 0;
        }
        std::mem::swap(self, &mut replacement);
    }

    #[allow(unsafe_code)]
    pub fn pop(&mut self) -> Option<T> {
        let new_len = self.len().checked_sub(1)?;
        self.header_mut().len = header_len(new_len);
        // [SAFETY] The former last element is initialized and no longer belongs to the vector's live prefix.
        Some(unsafe { self.data().add(new_len).read() })
    }

    #[allow(unsafe_code)]
    pub fn keep_range(&mut self, start: usize, end: usize) {
        let old_len = self.len();
        assert!(start <= end && end <= old_len);
        if old_len == 0 {
            return;
        }
        let kept = end
            .checked_sub(start)
            .unwrap_or_else(|| std::process::abort());
        self.as_mut_slice().rotate_left(start);
        self.header_mut().len = header_len(kept);
        let removed = old_len
            .checked_sub(kept)
            .unwrap_or_else(|| std::process::abort());
        // [SAFETY] Rotation preserves initialization, and the removed tail is excluded from len before any destructor runs.
        unsafe {
            ptr::drop_in_place(ptr::slice_from_raw_parts_mut(
                self.data().add(kept),
                removed,
            ))
        };
    }

    #[allow(unsafe_code)]
    pub fn into_vec(mut self) -> Vec<T> {
        let len = self.len();
        let mut values = Vec::with_capacity(len);
        if len != 0 {
            // [SAFETY] Both allocations have len slots, and setting the source length to zero transfers element ownership.
            unsafe {
                ptr::copy_nonoverlapping(self.data(), values.as_mut_ptr(), len);
                self.header_mut().len = 0;
                values.set_len(len);
            }
        }
        values
    }

    #[allow(unsafe_code)]
    pub fn replace_range(&mut self, i: usize, j: usize, mut other: Self) -> Self {
        let len = self.len();
        assert!(i <= j && j <= len);
        if i == j && other.is_empty() {
            return other;
        }
        if i == 0 && j == len {
            return std::mem::replace(self, other);
        }
        let removed_len = j.checked_sub(i).unwrap_or_else(|| std::process::abort());
        let other_len = other.len();
        if other_len == removed_len {
            self.as_mut_slice()
                .get_mut(i..j)
                .unwrap_or_else(|| std::process::abort())
                .swap_with_slice(other.as_mut_slice());
            return other;
        }
        let new_len = len
            .checked_sub(removed_len)
            .and_then(|kept| kept.checked_add(other_len))
            .map(header_len)
            .unwrap_or_else(|| std::process::abort());
        let tail_len = len.checked_sub(j).unwrap_or_else(|| std::process::abort());
        let tail_start = i
            .checked_add(other_len)
            .unwrap_or_else(|| std::process::abort());
        let removed_header_len = header_len(removed_len);
        let mut removed = Self::with_capacity(removed_len);
        self.reserve(other_len.saturating_sub(removed_len));
        // [SAFETY] Reserved slots contain the relocated tail and replacement, and lengths transfer each initialized element's ownership exactly once.
        unsafe {
            let data = self.data();
            if removed_len != 0 {
                ptr::copy_nonoverlapping(data.add(i), removed.data(), removed_len);
                removed.header_mut().len = removed_header_len;
            }
            ptr::copy(data.add(j), data.add(tail_start), tail_len);
            ptr::copy_nonoverlapping(other.data(), data.add(i), other_len);
            self.header_mut().len = new_len;
            if other.allocated() {
                other.header_mut().len = 0;
            }
        }
        removed
    }

    /// [SAFETY] The pointer must transfer ownership from one `ThinVec<T>::into_raw` call exactly once.
    #[allow(unsafe_code)]
    pub unsafe fn from_raw(pointer: NonNull<()>) -> Self {
        Self {
            header: pointer.cast(),
            marker: PhantomData,
        }
    }
}

impl<T> ThinSlice<T> {
    /// [SAFETY] The pointer must transfer ownership from one matching `into_raw` call exactly once.
    #[allow(unsafe_code)]
    pub unsafe fn from_raw(pointer: NonNull<()>) -> Self {
        // [SAFETY] ThinSlice retains its ThinVec allocation and element type unchanged.
        Self(unsafe { ThinVec::from_raw(pointer) })
    }
}

impl<T> TaggedThinSlice<T> {
    #[allow(unsafe_code)]
    pub fn from_vec(tag: u16, values: Vec<T>) -> Self {
        let len = header_len(values.len());
        let layout = allocation_layout::<TaggedHeader, T>(values.len());
        // [SAFETY] The nonzero layout contains an aligned header followed by space for every input element.
        let raw = unsafe { alloc::alloc(layout) };
        let header = NonNull::new(raw.cast::<TaggedHeader>())
            .unwrap_or_else(|| alloc::handle_alloc_error(layout));
        // [SAFETY] The allocation has space and alignment for this initialized header, including empty variants.
        unsafe {
            header.as_ptr().write(TaggedHeader {
                len,
                tag,
                padding: 0,
            })
        };
        let result = Self {
            header,
            marker: PhantomData,
        };
        for (index, value) in values.into_iter().enumerate() {
            // [SAFETY] Each index names a distinct allocated slot initialized exactly once by this loop.
            unsafe { result.data().add(index).write(value) };
        }
        result
    }

    #[allow(unsafe_code)]
    pub fn tag(&self) -> u16 {
        // [SAFETY] Every tagged slice owns an initialized header, even when it contains no elements.
        unsafe { self.header.as_ref().tag }
    }

    #[allow(unsafe_code)]
    pub fn len(&self) -> usize {
        // [SAFETY] Every tagged slice owns an initialized header, even when it contains no elements.
        unsafe { self.header.as_ref().len as usize }
    }

    #[allow(unsafe_code)]
    pub fn as_slice(&self) -> &[T] {
        // [SAFETY] The allocation contains len initialized aligned elements, shared-borrowed through self.
        unsafe { slice::from_raw_parts(self.data(), self.len()) }
    }

    #[allow(unsafe_code)]
    pub fn into_parts(self) -> (u16, Vec<T>) {
        let this = ManuallyDrop::new(self);
        let tag = this.tag();
        let len = this.len();
        let mut values = Vec::with_capacity(len);
        // [SAFETY] Both allocations have len slots, and ManuallyDrop transfers element ownership before freeing the source allocation.
        unsafe {
            ptr::copy_nonoverlapping(this.data(), values.as_mut_ptr(), len);
            values.set_len(len);
            alloc::dealloc(
                this.header.as_ptr().cast(),
                allocation_layout::<TaggedHeader, T>(len),
            );
        }
        (tag, values)
    }

    /// [SAFETY] The pointer must transfer ownership from one `TaggedThinSlice<T>::into_raw` call exactly once.
    #[allow(unsafe_code)]
    pub unsafe fn from_raw(pointer: NonNull<()>) -> Self {
        Self {
            header: pointer.cast(),
            marker: PhantomData,
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Trait Impls
// -------------------------------------------------------------------------------------------------

// -----------------------------------------------
// Iteration impls

impl<T> FromIterator<T> for ThinVec<T> {
    fn from_iter<I: IntoIterator<Item = T>>(input: I) -> Self {
        let input = input.into_iter();
        let mut result = Self::with_capacity(input.size_hint().0);
        for value in input {
            result.push(value);
        }
        result
    }
}

impl<T> FromIterator<T> for ThinSlice<T> {
    fn from_iter<I: IntoIterator<Item = T>>(input: I) -> Self {
        let values: ThinVec<T> = input.into_iter().collect();
        if values.len() == values.capacity() {
            Self(values)
        } else {
            Self(Self(values).into_iter().collect())
        }
    }
}

impl<T> IntoIterator for ThinVec<T> {
    type Item = T;
    type IntoIter = ThinIntoIter<T>;

    fn into_iter(self) -> Self::IntoIter {
        ThinIntoIter {
            values: if self.is_empty() { Self::new() } else { self },
            front: 0,
        }
    }
}

impl<T> IntoIterator for ThinSlice<T> {
    type Item = T;
    type IntoIter = ThinIntoIter<T>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<T> Iterator for ThinIntoIter<T> {
    type Item = T;

    #[allow(unsafe_code)]
    fn next(&mut self) -> Option<T> {
        if self.front == self.values.len() {
            return None;
        }
        let index = self.front;
        self.front = self
            .front
            .checked_add(1)
            .unwrap_or_else(|| std::process::abort());
        // [SAFETY] Each initialized slot transfers ownership once, and the iterator retains the original allocation.
        let value = unsafe { self.values.data().add(index).read() };
        if self.front == self.values.len() {
            *self = Self {
                values: ThinVec::new(),
                front: 0,
            };
        }
        Some(value)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let len = self
            .values
            .len()
            .checked_sub(self.front)
            .unwrap_or_else(|| std::process::abort());
        (len, Some(len))
    }
}

impl<T> ExactSizeIterator for ThinIntoIter<T> {}

// -----------------------------------------------
// Collection impls

impl<T> Default for ThinVec<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Clone> Clone for ThinVec<T> {
    fn clone(&self) -> Self {
        Self::from_vec(self.as_slice().to_vec())
    }
}

impl<T> AsRef<[T]> for ThinVec<T> {
    fn as_ref(&self) -> &[T] {
        self.as_slice()
    }
}

impl<T> std::ops::Deref for ThinVec<T> {
    type Target = [T];
    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl<T> std::ops::DerefMut for ThinVec<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.as_mut_slice()
    }
}

impl<T> AsRef<[T]> for ThinSlice<T> {
    fn as_ref(&self) -> &[T] {
        self.as_slice()
    }
}

// -----------------------------------------------
// Drop impls

impl<T> Drop for ThinVec<T> {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        if !self.allocated() {
            return;
        }
        let capacity = self.capacity();
        let data = self.data();
        let header = self.header;
        let split_storage = self.split_storage();
        // [SAFETY] The vector owns its live elements and both allocations use their original layouts.
        unsafe {
            ptr::drop_in_place(ptr::slice_from_raw_parts_mut(data, self.len()));
            if split_storage {
                alloc::dealloc(
                    data.cast(),
                    Layout::array::<T>(capacity).unwrap_or_else(|_| std::process::abort()),
                );
                alloc::dealloc(header.as_ptr().cast(), Layout::new::<SplitVecHeader>());
            } else {
                alloc::dealloc(
                    header.as_ptr().cast(),
                    allocation_layout::<VecHeader, T>(capacity),
                );
            }
        }
    }
}

impl<T> Drop for ThinIntoIter<T> {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        let remaining = self.len();
        if self.values.allocated() {
            self.values.header_mut().len = 0;
        }
        // [SAFETY] Only the initialized unconsumed suffix remains owned, and ThinVec retains the original allocation capacity.
        unsafe {
            ptr::drop_in_place(ptr::slice_from_raw_parts_mut(
                self.values.data().add(self.front),
                remaining,
            ));
        }
    }
}

impl<T> Drop for TaggedThinSlice<T> {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        let len = self.len();
        // [SAFETY] The tagged slice owns every initialized element and deallocates its header with the original layout.
        unsafe {
            ptr::drop_in_place(ptr::slice_from_raw_parts_mut(self.data(), len));
            alloc::dealloc(
                self.header.as_ptr().cast(),
                allocation_layout::<TaggedHeader, T>(len),
            );
        }
    }
}

// -----------------------------------------------
// Formatting impls

impl<T: std::fmt::Debug> std::fmt::Debug for ThinVec<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_slice().fmt(f)
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for ThinSlice<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.as_slice().fmt(f)
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for TaggedThinSlice<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaggedThinSlice")
            .field("tag", &self.tag())
            .field("values", &self.as_slice())
            .finish()
    }
}

// -------------------------------------------------------------------------------------------------
// Functions
// -------------------------------------------------------------------------------------------------

fn allocation_layout<H, T>(len: usize) -> Layout {
    Layout::array::<T>(len)
        .and_then(|elements| {
            Layout::new::<H>()
                .extend(elements)
                .map(|(layout, _)| layout)
        })
        .unwrap_or_else(|_| std::process::abort())
}

fn header_len(len: usize) -> u32 {
    u32::try_from(len).unwrap_or_else(|_| std::process::abort())
}

// -------------------------------------------------------------------------------------------------
// Static size assertions
// -------------------------------------------------------------------------------------------------

const _: () = {
    assert!(size_of::<ThinVec<u8>>() == size_of::<usize>());
    assert!(size_of::<ThinSlice<u8>>() == size_of::<usize>());
    assert!(size_of::<TaggedThinSlice<u8>>() == size_of::<usize>());
};

// -------------------------------------------------------------------------------------------------
// Test-only accessors
// -------------------------------------------------------------------------------------------------

#[cfg(test)]
impl<T> ThinVec<T> {
    pub(super) fn has_split_storage(&self) -> bool {
        self.split_storage()
    }

    pub(super) fn element_allocation_size(&self) -> Option<usize> {
        self.split_storage().then(|| {
            Layout::array::<T>(self.capacity())
                .unwrap_or_else(|_| std::process::abort())
                .size()
        })
    }
}

#[cfg(test)]
impl<T> ThinSlice<T> {
    pub fn as_mut_slice(&mut self) -> &mut [T] {
        self.0.as_mut_slice()
    }

    pub fn into_vec(self) -> Vec<T> {
        self.0.into_vec()
    }

    pub(super) fn storage_capacity(&self) -> usize {
        self.0.capacity()
    }
}
