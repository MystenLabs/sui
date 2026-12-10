// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::thin::{TaggedThinSlice, ThinSlice, ThinVec};
use std::{cell::RefCell, mem::align_of, rc::Rc};

#[repr(align(64))]
#[derive(Debug, PartialEq)]
struct Aligned(u64);

#[test]
fn empty_collections_and_zero_sized_elements() {
    let mut vector = ThinVec::<Aligned>::new();
    assert!(vector.as_slice().is_empty());
    assert!(vector.as_mut_slice().is_empty());
    assert_eq!(vector.pop(), None);
    vector.keep_range(0, 0);
    assert!(vector.into_vec().is_empty());

    let mut slice = ThinSlice::<Aligned>::from_vec(vec![]);
    assert!(slice.as_slice().is_empty());
    assert!(slice.as_mut_slice().is_empty());
    assert!(slice.into_vec().is_empty());

    let tagged = TaggedThinSlice::<Aligned>::from_vec(7, vec![]);
    assert!(tagged.as_slice().is_empty());
    assert_eq!(tagged.into_parts(), (7, vec![]));

    let mut vector = ThinVec::from_vec(vec![(); 12]);
    vector.push(());
    assert_eq!(vector.pop(), Some(()));
    vector.keep_range(3, 9);
    assert_eq!(vector.into_vec(), vec![(); 6]);
    assert_eq!(ThinSlice::from_vec(vec![(); 5]).into_vec(), vec![(); 5]);
    assert_eq!(
        TaggedThinSlice::from_vec(2, vec![(); 5]).into_parts(),
        (2, vec![(); 5])
    );
}

#[test]
fn over_aligned_elements_survive_growth_and_ownership_transfer() {
    let mut vector = ThinVec::new();
    for value in 0..80 {
        vector.push(Aligned(value));
    }
    assert!(vector.has_split_storage());
    assert!((vector.as_slice().as_ptr() as usize).is_multiple_of(align_of::<Aligned>()));
    assert_eq!(vector.pop(), Some(Aligned(79)));
    vector.keep_range(3, 17);
    let values = vector.into_vec();
    assert_eq!(values, (3..17).map(Aligned).collect::<Vec<_>>());

    let slice = ThinSlice::from_vec(values);
    assert!((slice.as_slice().as_ptr() as usize).is_multiple_of(align_of::<Aligned>()));
    let tagged = TaggedThinSlice::from_vec(42, slice.into_vec());
    assert!((tagged.as_slice().as_ptr() as usize).is_multiple_of(align_of::<Aligned>()));
    assert_eq!(tagged.into_parts(), (42, (3..17).map(Aligned).collect()));
}

#[test]
#[allow(unsafe_code)]
fn large_vectors_keep_headers_out_of_element_allocations() {
    let mut small = ThinVec::from_vec(vec![0u8; 4000]);
    assert!(!small.has_split_storage());
    small.push(1);
    assert!(small.has_split_storage());

    let large = ThinVec::from_vec(vec![7u8; 64 * 1024]);
    assert!(large.has_split_storage());
    assert_eq!(large.element_allocation_size(), Some(64 * 1024));
    let pointer = large.into_raw();
    // [SAFETY] This pointer transfers ownership from the matching into_raw call exactly once.
    let large = unsafe { ThinVec::<u8>::from_raw(pointer) };
    assert_eq!(large.as_slice(), vec![7u8; 64 * 1024]);
}

struct DropProbe {
    id: usize,
    drops: Rc<RefCell<Vec<usize>>>,
    panic_on_drop: bool,
}

impl Drop for DropProbe {
    fn drop(&mut self) {
        self.drops.borrow_mut().push(self.id);
        assert!(!self.panic_on_drop, "drop probe");
    }
}

#[test]
fn elements_drop_once_across_growth_ranges_and_transfers() {
    let drops = Rc::new(RefCell::new(vec![]));
    let mut vector = ThinVec::new();
    for id in 0..256 {
        vector.push(DropProbe {
            id,
            drops: drops.clone(),
            panic_on_drop: false,
        });
    }
    assert!(vector.has_split_storage());
    vector.keep_range(3, 25);
    assert_eq!(vector.len(), 22);
    let mut slice = ThinSlice::from_vec(vector.into_vec());
    slice.as_mut_slice().reverse();
    let tagged = TaggedThinSlice::from_vec(1, slice.into_vec());
    drop(tagged);
    drops.borrow_mut().sort_unstable();
    assert_eq!(*drops.borrow(), (0..256).collect::<Vec<_>>());
}

#[test]
fn keep_range_preserves_retained_elements_when_a_destructor_panics() {
    let drops = Rc::new(RefCell::new(vec![]));
    let mut vector = ThinVec::from_vec(
        (0..5)
            .map(|id| DropProbe {
                id,
                drops: drops.clone(),
                panic_on_drop: id == 3,
            })
            .collect(),
    );
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| vector.keep_range(1, 3)));
    assert!(result.is_err());
    assert_eq!(
        vector.iter().map(|value| value.id).collect::<Vec<_>>(),
        vec![1, 2]
    );
    drop(vector);
    drops.borrow_mut().sort_unstable();
    assert_eq!(*drops.borrow(), vec![0, 1, 2, 3, 4]);
}

#[test]
fn fixed_storage_does_not_retain_iterator_growth_capacity() {
    let values: ThinSlice<_> = (0..19).filter(|value| value % 2 == 0).collect();
    assert_eq!(values.len(), 10);
    assert_eq!(values.storage_capacity(), values.len());
    assert_eq!(
        values.into_iter().collect::<Vec<_>>(),
        (0..19).step_by(2).collect::<Vec<_>>()
    );
    let values: ThinSlice<_> = (0..19).filter(|_| false).collect();
    assert_eq!(values.storage_capacity(), 0);
}

#[test]
fn owning_iteration_drops_consumed_and_remaining_elements_once() {
    for fixed in [false, true] {
        let drops = Rc::new(RefCell::new(vec![]));
        let values: ThinVec<_> = (0..5)
            .filter(|_| true)
            .map(|id| DropProbe {
                id,
                drops: drops.clone(),
                panic_on_drop: false,
            })
            .collect();
        let mut values = if fixed {
            ThinSlice::from_vec(values.into_vec()).into_iter()
        } else {
            values.into_iter()
        };
        assert_eq!(values.len(), 5);
        drop(values.next());
        assert_eq!(values.len(), 4);
        drop(values);
        drops.borrow_mut().sort_unstable();
        assert_eq!(*drops.borrow(), [0, 1, 2, 3, 4]);
    }
    let mut empty = ThinSlice::<Aligned>::from_vec(vec![]).into_iter();
    assert_eq!(empty.next(), None);
    assert_eq!(empty.next(), None);
    let mut empty = ThinVec::<Aligned>::new().into_iter();
    assert_eq!(empty.next(), None);
    assert_eq!(empty.next(), None);
    let mut values = ThinVec::from_vec(vec![Aligned(7)]).into_iter();
    assert_eq!(values.next(), Some(Aligned(7)));
    assert_eq!(values.len(), 0);
    assert_eq!(values.size_hint(), (0, Some(0)));
    assert_eq!(values.next(), None);
    let mut values = ThinVec::from_vec(vec![Aligned(7)]);
    assert_eq!(values.pop(), Some(Aligned(7)));
    assert_eq!(values.into_iter().next(), None);
    assert_eq!(ThinSlice::from_vec(vec![(); 5]).into_iter().count(), 5);
    assert_eq!(ThinVec::from_vec(vec![(); 5]).into_iter().count(), 5);
    let values: ThinVec<_> = (0..8).map(Aligned).collect();
    assert_eq!(
        values.into_iter().collect::<Vec<_>>(),
        (0..8).map(Aligned).collect::<Vec<_>>()
    );
}

#[test]
fn owning_iteration_cleans_up_after_a_destructor_panics() {
    for fixed in [false, true] {
        let drops = Rc::new(RefCell::new(vec![]));
        let values: ThinVec<_> = (0..5)
            .filter(|_| true)
            .map(|id| DropProbe {
                id,
                drops: drops.clone(),
                panic_on_drop: id == 2,
            })
            .collect();
        let mut values = if fixed {
            ThinSlice::from_vec(values.into_vec()).into_iter()
        } else {
            values.into_iter()
        };
        drop(values.next());
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(values))).is_err());
        drops.borrow_mut().sort_unstable();
        assert_eq!(*drops.borrow(), [0, 1, 2, 3, 4]);
    }
}

#[test]
fn collection_cleans_up_after_an_iterator_panics() {
    let drops = Rc::new(RefCell::new(vec![]));
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _: ThinSlice<_> = (0..5)
                .map(|id| {
                    assert!(id != 3, "iterator panic");
                    DropProbe {
                        id,
                        drops: drops.clone(),
                        panic_on_drop: false,
                    }
                })
                .collect();
        }))
        .is_err()
    );
    drops.borrow_mut().sort_unstable();
    assert_eq!(*drops.borrow(), [0, 1, 2]);
    let values: ThinSlice<_> = (0..8).map(Aligned).collect();
    assert!((values.as_slice().as_ptr() as usize).is_multiple_of(align_of::<Aligned>()));
    assert_eq!(
        values.into_iter().collect::<Vec<_>>(),
        (0..8).map(Aligned).collect::<Vec<_>>()
    );
}

#[test]
#[allow(unsafe_code)]
fn raw_roundtrips_preserve_collection_ownership() {
    let pointer = ThinVec::from_vec(vec![1u8, 2, 3]).into_raw();
    // [SAFETY] This pointer transfers ownership from the matching into_raw call exactly once.
    let vector = unsafe { ThinVec::<u8>::from_raw(pointer) };
    assert_eq!(vector.into_vec(), vec![1, 2, 3]);

    let pointer = ThinSlice::from_vec(vec![1u8, 2, 3]).into_raw();
    // [SAFETY] This pointer transfers ownership from the matching into_raw call exactly once.
    let slice = unsafe { ThinSlice::<u8>::from_raw(pointer) };
    assert_eq!(slice.into_vec(), vec![1, 2, 3]);

    let pointer = TaggedThinSlice::from_vec(7, vec![1u8, 2, 3]).into_raw();
    // [SAFETY] This pointer transfers ownership from the matching into_raw call exactly once.
    let tagged = unsafe { TaggedThinSlice::<u8>::from_raw(pointer) };
    assert_eq!(tagged.into_parts(), (7, vec![1, 2, 3]));
}

#[test]
fn range_replacement_matches_vec_for_all_small_ranges() {
    for len in 0..=6 {
        for spare in [0, 3] {
            for start in 0..=len {
                for end in start..=len {
                    for inserted in 0..=4 {
                        let mut actual = ThinVec::from_vec((0..len + spare).collect());
                        for _ in 0..spare {
                            actual.pop();
                        }
                        let incoming: Vec<_> = (100..100 + inserted).collect();
                        let mut expected: Vec<_> = (0..len).collect();
                        let expected_removed: Vec<_> = expected
                            .splice(start..end, incoming.iter().copied())
                            .collect();
                        let removed = actual.replace_range(start, end, ThinVec::from_vec(incoming));
                        assert_eq!(actual.as_slice(), expected);
                        assert_eq!(removed.as_slice(), expected_removed);
                    }
                }
            }
        }
    }
}

#[test]
fn range_replacement_retains_spare_capacity_and_amortized_growth() {
    for len in [16, 8192] {
        let mut values = ThinVec::from_vec((0..len + 4).collect());
        for _ in 0..4 {
            values.pop();
        }
        let pointer = values.as_slice().as_ptr();
        let capacity = values.capacity();
        assert!(values.replace_range(1, 1, ThinVec::new()).is_empty());
        assert_eq!(values.capacity(), capacity);
        assert_eq!(values.as_slice().as_ptr(), pointer);

        let removed = values.replace_range(1, 2, ThinVec::from_vec(vec![usize::MAX]));
        assert_eq!(removed.as_slice(), &[1]);
        assert_eq!(values.capacity(), capacity);
        assert_eq!(values.as_slice().as_ptr(), pointer);

        for _ in 0..4 {
            let end = values.len();
            assert!(
                values
                    .replace_range(end, end, ThinVec::from_vec(vec![7]))
                    .is_empty()
            );
            assert_eq!(values.capacity(), capacity);
            assert_eq!(values.as_slice().as_ptr(), pointer);
        }
        let end = values.len();
        values.replace_range(end, end, ThinVec::from_vec(vec![8]));
        assert!(values.capacity() >= 2 * capacity);
        let grown_capacity = values.capacity();
        let grown_pointer = values.as_slice().as_ptr();
        let end = values.len();
        values.replace_range(end, end, ThinVec::from_vec(vec![9]));
        assert_eq!(values.capacity(), grown_capacity);
        assert_eq!(values.as_slice().as_ptr(), grown_pointer);
    }
}

#[test]
fn empty_range_replacement_retains_an_empty_vectors_capacity() {
    let mut values = ThinVec::from_vec(vec![7u64; 8]);
    let pointer = values.as_slice().as_ptr();
    let capacity = values.capacity();
    while values.pop().is_some() {}
    assert!(values.replace_range(0, 0, ThinVec::new()).is_empty());
    assert_eq!(values.capacity(), capacity);
    values.push(9);
    assert_eq!(values.as_slice(), &[9]);
    assert_eq!(values.as_slice().as_ptr(), pointer);
}

#[test]
fn whole_range_replacement_transfers_both_allocations() {
    let mut values = ThinVec::from_vec(vec![1, 2, 3, 4]);
    let other = ThinVec::from_vec(vec![5, 6]);
    let original_pointer = values.as_slice().as_ptr();
    let other_pointer = other.as_slice().as_ptr();
    let removed = values.replace_range(0, 4, other);
    assert_eq!(values.as_slice(), &[5, 6]);
    assert_eq!(removed.as_slice(), &[1, 2, 3, 4]);
    assert_eq!(values.as_slice().as_ptr(), other_pointer);
    assert_eq!(removed.as_slice().as_ptr(), original_pointer);
}

#[test]
fn range_replacement_handles_overaligned_and_zero_sized_elements() {
    let mut expected: Vec<_> = (0..80).map(Aligned).collect();
    let expected_removed: Vec<_> = expected.splice(7..9, (100..228).map(Aligned)).collect();
    let mut actual = ThinVec::from_vec((0..80).map(Aligned).collect());
    let removed = actual.replace_range(7, 9, ThinVec::from_vec((100..228).map(Aligned).collect()));
    assert_eq!(actual.as_slice(), expected);
    assert_eq!(removed.as_slice(), expected_removed);
    assert!((actual.as_slice().as_ptr() as usize).is_multiple_of(align_of::<Aligned>()));

    for (start, end, inserted) in [(1, 3, 4), (1, 4, 1), (3, 3, 2), (2, 5, 0)] {
        let mut values = ThinVec::from_vec(vec![(); 5]);
        let removed = values.replace_range(start, end, ThinVec::from_vec(vec![(); inserted]));
        assert_eq!(values.len(), 5 - (end - start) + inserted);
        assert_eq!(removed.len(), end - start);
    }
}

#[test]
fn range_replacement_drops_each_element_once() {
    for (start, end, inserted) in [
        (0, 0, 0),
        (1, 3, 2),
        (1, 2, 4),
        (1, 4, 1),
        (3, 3, 2),
        (2, 5, 0),
        (0, 5, 3),
    ] {
        let drops = Rc::new(RefCell::new(vec![]));
        let make = |id| DropProbe {
            id,
            drops: drops.clone(),
            panic_on_drop: false,
        };
        let mut values: ThinVec<_> = (0..5).map(make).collect();
        let other = (5..5 + inserted).map(make).collect();
        let removed = values.replace_range(start, end, other);
        assert!(drops.borrow().is_empty());
        drop(values);
        drop(removed);
        drops.borrow_mut().sort_unstable();
        assert_eq!(*drops.borrow(), (0..5 + inserted).collect::<Vec<_>>());
    }
}

#[test]
fn range_replacement_drops_zero_sized_elements_once() {
    thread_local! {
        static DROPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
    struct ZeroSized;
    impl Drop for ZeroSized {
        fn drop(&mut self) {
            DROPS.with(|count| {
                count.set(
                    count
                        .get()
                        .checked_add(1)
                        .unwrap_or_else(|| std::process::abort()),
                );
            });
        }
    }
    for (start, end, inserted) in [(1, 3, 4), (1, 4, 1), (3, 3, 2), (2, 5, 0), (0, 5, 3)] {
        DROPS.set(0);
        let mut values: ThinVec<_> = (0..5).map(|_| ZeroSized).collect();
        let other = (0..inserted).map(|_| ZeroSized).collect();
        let removed = values.replace_range(start, end, other);
        assert_eq!(DROPS.get(), 0);
        drop(values);
        drop(removed);
        assert_eq!(
            DROPS.get(),
            5usize
                .checked_add(inserted)
                .unwrap_or_else(|| std::process::abort())
        );
    }
}
