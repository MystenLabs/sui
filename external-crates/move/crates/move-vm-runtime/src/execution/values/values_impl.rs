// Copyright (c) Mysten Labs, Inc.
// Copyright (c) The Diem Core Contributors
// Copyright (c) The Move Contributors
// SPDX-License-Identifier: Apache-2.0

use super::datatypes::{
    mem_box::{self, CellHeader, CellValue},
    thin::{TaggedThinSlice, ThinIntoIter, ThinSlice, ThinVec},
};
use std::{cell::UnsafeCell, mem::ManuallyDrop, ptr::NonNull};

use crate::{
    cache::arena::{ArenaBuilder, ArenaVec},
    jit::execution::ast::{ArenaType, Type},
    shared::{
        safe_ops::{SafeArithmetic as _, SafeIndex as _},
        views::{STRUCT_SIZE, SizeConfig, ValueView, ValueVisitor, primitive_vector_abstract_size},
    },
};
use move_binary_format::{
    checked_as,
    errors::*,
    file_format::{Constant, SignatureToken, VariantTag},
    partial_vm_error,
};
use move_core_types::{
    VARIANT_TAG_MAX_VALUE,
    account_address::AccountAddress,
    gas_algebra::AbstractMemorySize,
    runtime_value::{MoveEnumLayout, MoveStructLayout, MoveTypeLayout},
    u256,
    vm_status::sub_status::NFE_VECTOR_ERROR_BASE,
};
use std::fmt::{self, Debug, Display, Formatter};

// -------------------------------------------------------------------------------------------------
// Value Types
// -------------------------------------------------------------------------------------------------
//  Internal representation of the Move value calculus. These types are abstractions over the
//  concrete Move concepts and may carry additional information that is not defined by the
//  language, but required by the implementation.

pub type MemBox<T = Value> = mem_box::MemBox<T>;
pub(super) type MemBoxRef<'a> = mem_box::MemBoxRef<'a, Value>;
pub(super) type MemBoxRefMut<'a> = mem_box::MemBoxRefMut<'a, Value>;

#[derive(Debug)]
pub enum Value {
    Invalid,

    // Primitives
    U8(u8),
    U16(u16),
    U32(u32),
    U64(u64),
    U128(Box<u128>),
    U256(Box<u256::U256>),
    Bool(bool),
    Address(Box<AccountAddress>),

    // Containers
    Vec(ThinVec<MemBox<Value>>),
    PrimVec(PrimVec),
    Struct(Struct),
    Variant(Variant),

    // References
    // Reference(Reference) needs an 8-byte encoding to preserve 16-byte values,
    // requiring low-bit pointer tagging or similar complexity.
    DirectReference(MemBox<Value>),
    IndexedReference(Box<IndexedRef>),
}

#[derive(Debug)]
pub enum PrimVec {
    VecU8(ThinVec<u8>),
    VecU16(ThinVec<u16>),
    VecU32(ThinVec<u32>),
    VecU64(ThinVec<u64>),
    VecU128(ThinVec<u128>),
    VecU256(ThinVec<u256::U256>),
    VecBool(ThinVec<bool>),
    VecAddress(ThinVec<AccountAddress>),
}

#[repr(transparent)]
#[derive(Debug)]
pub struct FixedSizeVec(ThinSlice<MemBox<Value>>);

/// A direct or indexed Move reference.
#[derive(Debug)]
pub enum Reference {
    Value(MemBox<Value>),
    Indexed(Box<(MemBox<Value>, usize)>),
}

// -------------------------------------------------------------------------------------------------
// Alias Types
// -------------------------------------------------------------------------------------------------
// Types visible from outside the module, representing more-precise views of the Value type
// (structs, vectors, etc). They are almost exclusively wrappers around the internal
// representation, acting as public interfaces. The methods they provide closely resemble the Move
// concepts their names suggest: move_local, borrow_field, pack, unpack, etc.
//
/// An integer value in Move.

#[derive(Debug)]
pub enum IntegerValue {
    U8(u8),
    U16(u16),
    U32(u32),
    U64(u64),
    U128(u128),
    U256(u256::U256),
}

#[repr(transparent)]
#[derive(Debug)]
pub struct Struct(FixedSizeVec);

#[repr(transparent)]
#[derive(Debug)]
pub struct Variant(TaggedThinSlice<MemBox<Value>>);

// A vector. This is an alias for a Container for now but we may change
// it once Containers are restructured.
// It's used from vector native functions to get a vector and operate on that.
// There is an impl for Vector which implements the API private to this module.
#[derive(Debug)]
pub struct Vector(Value);

/// A reference to a Move struct that allows you to take a reference to one of its fields.
#[derive(Debug)]
pub struct StructRef(MemBox<Value>);

// A reference to a signer. Clients can attempt a cast to this struct if they are
// expecting a Signer on the stack or as an argument.
#[derive(Debug)]
pub struct SignerRef(MemBox<Value>);

// A reference to a vector. This is an alias for a ContainerRef for now but we may change
// it once Containers are restructured.
// It's used from vector native functions to get a reference to a vector and operate on that.
// There is an impl for VectorRef which implements the API private to this module.
#[derive(Debug)]
pub struct VectorRef(MemBox<Value>);

#[derive(Debug)]
pub struct VariantRef(MemBox<Value>);

// Internal type to ease writing vector operations.
enum VectorMatch<Vec, PrimVec> {
    Vec(Vec),
    PrimVec(PrimVec),
}

#[repr(transparent)]
struct VectorMatchRef<'v>(VectorMatch<&'v ThinVec<MemBox<Value>>, PrimVecRef<'v>>);
#[repr(transparent)]
struct VectorMatchRefMut<'v>(VectorMatch<&'v mut ThinVec<MemBox<Value>>, PrimVecMut<'v>>);

/// A special "slot" in global storage that can hold a resource. It also keeps track of the status
/// of the resource relative to the global state, which is necessary to compute the effects to emit
/// at the end of transaction execution.
#[derive(Debug)]
pub enum GlobalValueImpl {
    /// No resource resides in this slot or in storage.
    Empty,
    /// A resource exists at this slot. No information about the state of storage (e.g., if it is
    /// new or was an existing value that was loaded) as it relates to this value is implied.
    /// Determining if this is a new or mutated global value at the end of execution is the
    /// responsibility of the adapter and is outside the scope of the VM.
    Filled(MemBox<Value>),
}

/// A wrapper around `GlobalValueImpl`, representing a "slot" in global storage that can
/// hold a resource.
#[derive(Debug)]
pub struct GlobalValue(GlobalValueImpl);

/// Constant representation of a Move value.
#[derive(Debug)]
pub(crate) enum ConstantValue {
    U8(u8),
    U16(u16),
    U32(u32),
    U64(u64),
    U128(u128),
    U256(u256::U256),
    Bool(bool),
    Address(AccountAddress),
    Container(ConstantContainer),
}

/// A container is a collection of constant values. It is used to represent data structures like a
/// Move vector or struct.
#[derive(Debug)]
pub(crate) enum ConstantContainer {
    Vec(ArenaVec<ConstantValue>),
    Struct(ArenaVec<ConstantValue>),
    VecU8(ArenaVec<u8>),
    VecU64(ArenaVec<u64>),
    VecU128(ArenaVec<u128>),
    VecBool(ArenaVec<bool>),
    VecAddress(ArenaVec<AccountAddress>),
    VecU16(ArenaVec<u16>),
    VecU32(ArenaVec<u32>),
    VecU256(ArenaVec<u256::U256>),
    Variant(VariantTag, ArenaVec<ConstantValue>),
}

#[repr(C)]
#[derive(Clone, Copy)]
union Payload {
    bits: u64,
    pointer: NonNull<()>,
}

#[repr(u16)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ValueKind {
    Invalid,
    U8,
    U16,
    U32,
    U64,
    U128,
    U256,
    Bool,
    Address,
    Vec,
    VecU8,
    VecU16,
    VecU32,
    VecU64,
    VecU128,
    VecU256,
    VecBool,
    VecAddress,
    Struct,
    Variant,
    DirectReference,
    IndexedReference,
}

#[repr(C)]
pub struct StoredValue {
    header: CellHeader<ValueKind>,
    payload: UnsafeCell<Payload>,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum ValueRef<'a> {
    Invalid,
    U8(u8),
    U16(u16),
    U32(u32),
    U64(u64),
    U128(&'a u128),
    U256(&'a u256::U256),
    Bool(bool),
    Address(&'a AccountAddress),
    Vec(&'a ThinVec<MemBox<Value>>),
    PrimVec(PrimVecRef<'a>),
    Struct(&'a Struct),
    Variant(&'a Variant),
    DirectReference(&'a MemBox<Value>),
    IndexedReference(&'a IndexedRef),
}

pub(super) enum ValueMut<'a> {
    Other,
    Vec(&'a mut ThinVec<MemBox<Value>>),
    PrimVec(PrimVecMut<'a>),
}

#[derive(Clone, Copy, Debug)]
pub(super) enum PrimVecRef<'a> {
    VecU8(&'a ThinVec<u8>),
    VecU16(&'a ThinVec<u16>),
    VecU32(&'a ThinVec<u32>),
    VecU64(&'a ThinVec<u64>),
    VecU128(&'a ThinVec<u128>),
    VecU256(&'a ThinVec<u256::U256>),
    VecBool(&'a ThinVec<bool>),
    VecAddress(&'a ThinVec<AccountAddress>),
}

pub(super) enum PrimVecMut<'a> {
    VecU8(&'a mut ThinVec<u8>),
    VecU16(&'a mut ThinVec<u16>),
    VecU32(&'a mut ThinVec<u32>),
    VecU64(&'a mut ThinVec<u64>),
    VecU128(&'a mut ThinVec<u128>),
    VecU256(&'a mut ThinVec<u256::U256>),
    VecBool(&'a mut ThinVec<bool>),
    VecAddress(&'a mut ThinVec<AccountAddress>),
}

type IndexedRef = (MemBox<Value>, usize);

#[derive(Clone, Copy, Debug)]
enum ReferenceRef<'a> {
    Value(&'a MemBox<Value>),
    Indexed(&'a IndexedRef),
}

// -------------------------------------------------------------------------------------------------
// Helper Macros
// -------------------------------------------------------------------------------------------------
// Macros to ease writing code later. These appear here due to file ordering requirements.

macro_rules! match_prim_vec {
    ($prim_vec:expr, $items:ident, $rhs:expr) => {
        match_prim_vec!(PrimVec, $prim_vec, $items, $rhs)
    };
    ($kind:ident, $prim_vec:expr, $items:ident, $rhs:expr) => {
        match $prim_vec {
            $kind::VecU8($items) => $rhs,
            $kind::VecU16($items) => $rhs,
            $kind::VecU32($items) => $rhs,
            $kind::VecU64($items) => $rhs,
            $kind::VecU128($items) => $rhs,
            $kind::VecU256($items) => $rhs,
            $kind::VecBool($items) => $rhs,
            $kind::VecAddress($items) => $rhs,
        }
    };
}

macro_rules! match_prim_vec_pair {
    ($prim_vec_1:expr, $prim_vec_2:expr, $items_1:ident, $items_2:ident, $rhs:expr, $err:expr) => {
        match_prim_vec_pair!(
            PrimVec,
            $prim_vec_1,
            $prim_vec_2,
            $items_1,
            $items_2,
            $rhs,
            $err
        )
    };
    ($kind:ident, $prim_vec_1:expr, $prim_vec_2:expr, $items_1:ident, $items_2:ident, $rhs:expr, $err:expr) => {
        match ($prim_vec_1, $prim_vec_2) {
            ($kind::VecU8($items_1), $kind::VecU8($items_2)) => Ok($rhs),
            ($kind::VecU16($items_1), $kind::VecU16($items_2)) => Ok($rhs),
            ($kind::VecU32($items_1), $kind::VecU32($items_2)) => Ok($rhs),
            ($kind::VecU64($items_1), $kind::VecU64($items_2)) => Ok($rhs),
            ($kind::VecU128($items_1), $kind::VecU128($items_2)) => Ok($rhs),
            ($kind::VecU256($items_1), $kind::VecU256($items_2)) => Ok($rhs),
            ($kind::VecBool($items_1), $kind::VecBool($items_2)) => Ok($rhs),
            ($kind::VecAddress($items_1), $kind::VecAddress($items_2)) => Ok($rhs),
            _ => Err($err),
        }
    };
}

macro_rules! map_prim_vec {
    ($prim_vec:expr, $items:ident, $rhs:expr) => {
        map_prim_vec!(PrimVec, $prim_vec, $items, $rhs)
    };
    ($kind:ident, $prim_vec:expr, $items:ident, $rhs:expr) => {
        match $prim_vec {
            $kind::VecU8($items) => PrimVec::VecU8($rhs),
            $kind::VecU16($items) => PrimVec::VecU16($rhs),
            $kind::VecU32($items) => PrimVec::VecU32($rhs),
            $kind::VecU64($items) => PrimVec::VecU64($rhs),
            $kind::VecU128($items) => PrimVec::VecU128($rhs),
            $kind::VecU256($items) => PrimVec::VecU256($rhs),
            $kind::VecBool($items) => PrimVec::VecBool($rhs),
            $kind::VecAddress($items) => PrimVec::VecAddress($rhs),
        }
    };
}

macro_rules! map_prim_vec_pair {
    ($prim_vec_1:expr, $prim_vec_2:expr, $items_1:ident, $items_2:ident, $rhs:expr, $err:expr) => {
        map_prim_vec_pair!(
            PrimVec,
            PrimVec,
            $prim_vec_1,
            $prim_vec_2,
            $items_1,
            $items_2,
            $rhs,
            $err
        )
    };
    ($l:ident, $r:ident, $prim_vec_1:expr, $prim_vec_2:expr, $items_1:ident, $items_2:ident, $rhs:expr, $err:expr) => {
        match ($prim_vec_1, $prim_vec_2) {
            ($l::VecU8($items_1), $r::VecU8($items_2)) => Ok(PrimVec::VecU8($rhs)),
            ($l::VecU16($items_1), $r::VecU16($items_2)) => Ok(PrimVec::VecU16($rhs)),
            ($l::VecU32($items_1), $r::VecU32($items_2)) => Ok(PrimVec::VecU32($rhs)),
            ($l::VecU64($items_1), $r::VecU64($items_2)) => Ok(PrimVec::VecU64($rhs)),
            ($l::VecU128($items_1), $r::VecU128($items_2)) => Ok(PrimVec::VecU128($rhs)),
            ($l::VecU256($items_1), $r::VecU256($items_2)) => Ok(PrimVec::VecU256($rhs)),
            ($l::VecBool($items_1), $r::VecBool($items_2)) => Ok(PrimVec::VecBool($rhs)),
            ($l::VecAddress($items_1), $r::VecAddress($items_2)) => Ok(PrimVec::VecAddress($rhs)),
            _ => Err($err),
        }
    };
}

// -------------------------------------------------------------------------------------------------
// Helper Functions
// -------------------------------------------------------------------------------------------------

impl Value {
    pub fn invalid() -> Value {
        Value::Invalid
    }

    pub(super) fn view(&self) -> ValueRef<'_> {
        match self {
            Self::Invalid => ValueRef::Invalid,
            Self::U8(x) => ValueRef::U8(*x),
            Self::U16(x) => ValueRef::U16(*x),
            Self::U32(x) => ValueRef::U32(*x),
            Self::U64(x) => ValueRef::U64(*x),
            Self::U128(x) => ValueRef::U128(x),
            Self::U256(x) => ValueRef::U256(x),
            Self::Bool(x) => ValueRef::Bool(*x),
            Self::Address(x) => ValueRef::Address(x),
            Self::Vec(x) => ValueRef::Vec(x),
            Self::PrimVec(x) => ValueRef::PrimVec(x.as_ref()),
            Self::Struct(x) => ValueRef::Struct(x),
            Self::Variant(x) => ValueRef::Variant(x),
            Self::DirectReference(x) => ValueRef::DirectReference(x),
            Self::IndexedReference(x) => ValueRef::IndexedReference(x),
        }
    }

    fn vector_ref(&self) -> PartialVMResult<VectorMatchRef<'_>> {
        self.view().vector_ref()
    }

    pub(super) fn direct_reference(cell: MemBox<Value>) -> Self {
        Self::DirectReference(cell)
    }
}

impl<'a> ValueRef<'a> {
    fn variant_ref(self) -> PartialVMResult<&'a Variant> {
        if let Self::Variant(variant) = self {
            Ok(variant)
        } else {
            Err(partial_vm_error!(
                UNKNOWN_INVARIANT_VIOLATION_ERROR,
                "{:?} is not a variant",
                self
            ))
        }
    }

    fn prim_vec_ref(self) -> PartialVMResult<PrimVecRef<'a>> {
        if let Self::PrimVec(prim_vec) = self {
            Ok(prim_vec)
        } else {
            Err(partial_vm_error!(
                UNKNOWN_INVARIANT_VIOLATION_ERROR,
                "{:?} is not a primitive vector",
                self
            ))
        }
    }

    fn vector_ref(self) -> PartialVMResult<VectorMatchRef<'a>> {
        match self {
            Self::Vec(x) => Ok(VectorMatchRef(VectorMatch::Vec(x))),
            Self::PrimVec(x) => Ok(VectorMatchRef(VectorMatch::PrimVec(x))),
            value => Err(partial_vm_error!(
                UNKNOWN_INVARIANT_VIOLATION_ERROR,
                "{:?} is not a vector",
                value
            )),
        }
    }

    fn as_reference(self) -> Option<ReferenceRef<'a>> {
        match self {
            Self::DirectReference(x) => Some(ReferenceRef::Value(x)),
            Self::IndexedReference(x) => Some(ReferenceRef::Indexed(x)),
            _ => None,
        }
    }
}

impl MemBox<Value> {
    pub fn as_ref_value(&self) -> Value {
        Value::DirectReference(self.ptr_clone())
    }

    pub fn take(mut self) -> Value {
        self.replace(Value::Invalid)
    }

    pub(crate) fn is_invalid(&self) -> bool {
        self.value_kind() == ValueKind::Invalid
    }

    pub(crate) fn is_reference(&self) -> bool {
        matches!(
            self.value_kind(),
            ValueKind::DirectReference | ValueKind::IndexedReference
        )
    }
}

impl PrimVec {
    fn as_ref(&self) -> PrimVecRef<'_> {
        match self {
            Self::VecU8(x) => PrimVecRef::VecU8(x),
            Self::VecU16(x) => PrimVecRef::VecU16(x),
            Self::VecU32(x) => PrimVecRef::VecU32(x),
            Self::VecU64(x) => PrimVecRef::VecU64(x),
            Self::VecU128(x) => PrimVecRef::VecU128(x),
            Self::VecU256(x) => PrimVecRef::VecU256(x),
            Self::VecBool(x) => PrimVecRef::VecBool(x),
            Self::VecAddress(x) => PrimVecRef::VecAddress(x),
        }
    }

    /// Returns the length of the vector.
    pub fn len(&self) -> usize {
        match_prim_vec!(self, items, items.len())
    }

    /// Returns whether the vector is empty.
    pub fn is_empty(&self) -> bool {
        match_prim_vec!(self, items, items.is_empty())
    }
}

impl<'a> PrimVecRef<'a> {
    fn value_at(self, index: usize) -> Option<ValueRef<'a>> {
        match self {
            Self::VecU8(x) => x.get(index).copied().map(ValueRef::U8),
            Self::VecU16(x) => x.get(index).copied().map(ValueRef::U16),
            Self::VecU32(x) => x.get(index).copied().map(ValueRef::U32),
            Self::VecU64(x) => x.get(index).copied().map(ValueRef::U64),
            Self::VecU128(x) => x.get(index).map(ValueRef::U128),
            Self::VecU256(x) => x.get(index).map(ValueRef::U256),
            Self::VecBool(x) => x.get(index).copied().map(ValueRef::Bool),
            Self::VecAddress(x) => x.get(index).map(ValueRef::Address),
        }
    }

    fn len(&self) -> usize {
        match_prim_vec!(PrimVecRef, self, items, items.len())
    }
}

impl Reference {
    fn as_ref(&self) -> ReferenceRef<'_> {
        match self {
            Self::Value(x) => ReferenceRef::Value(x),
            Self::Indexed(x) => ReferenceRef::Indexed(x),
        }
    }

    pub fn into_value(self) -> Value {
        match self {
            Self::Value(x) => Value::DirectReference(x),
            Self::Indexed(x) => Value::IndexedReference(x),
        }
    }
}

impl MemBoxRef<'_> {
    fn variant_ref(&self) -> PartialVMResult<&Variant> {
        self.view().variant_ref()
    }

    fn prim_vec_ref(&self) -> PartialVMResult<PrimVecRef<'_>> {
        self.view().prim_vec_ref()
    }

    fn vector_ref(&self) -> PartialVMResult<VectorMatchRef<'_>> {
        self.view().vector_ref()
    }

    fn equals(&self, other: &Self) -> PartialVMResult<bool> {
        self.view().equals(&other.view())
    }

    pub fn copy_value(&self) -> Value {
        self.view().copy_value()
    }
}

impl Debug for MemBoxRef<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Debug::fmt(&self.view(), f)
    }
}

impl MemBoxRefMut<'_> {
    fn prim_vec_mut_ref(&mut self) -> PartialVMResult<PrimVecMut<'_>> {
        if !matches!(self.view(), ValueRef::PrimVec(_)) {
            return Err(partial_vm_error!(
                UNKNOWN_INVARIANT_VIOLATION_ERROR,
                "{:?} is not a primitive vector",
                self.view()
            ));
        }
        match self.view_mut() {
            ValueMut::PrimVec(x) => Ok(x),
            _ => Err(partial_vm_error!(
                UNKNOWN_INVARIANT_VIOLATION_ERROR,
                "primitive vector kind changed during exclusive borrow"
            )),
        }
    }

    fn vector_mut_ref(&mut self) -> PartialVMResult<VectorMatchRefMut<'_>> {
        self.view().vector_ref()?;
        match self.view_mut() {
            ValueMut::Vec(x) => Ok(VectorMatchRefMut(VectorMatch::Vec(x))),
            ValueMut::PrimVec(x) => Ok(VectorMatchRefMut(VectorMatch::PrimVec(x))),
            ValueMut::Other => Err(partial_vm_error!(
                UNKNOWN_INVARIANT_VIOLATION_ERROR,
                "vector kind changed during exclusive borrow"
            )),
        }
    }
}

impl FixedSizeVec {
    /// Returns the length of the fixed-size vector.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.len() == 0
    }

    /// Creates a fixed-size vector from owned value cells.
    pub fn from_vec(input: Vec<MemBox<Value>>) -> Self {
        FixedSizeVec(ThinSlice::from_vec(input))
    }

    /// Returns an iterator over the `FixedSizeVec`.
    pub fn iter(&self) -> std::slice::Iter<'_, MemBox<Value>> {
        self.0.as_slice().iter()
    }

    pub fn as_slice(&self) -> &[MemBox<Value>] {
        self.0.as_slice()
    }
}

impl std::iter::IntoIterator for FixedSizeVec {
    type Item = MemBox<Value>;
    type IntoIter = ThinIntoIter<MemBox<Value>>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl AsRef<[MemBox<Value>]> for FixedSizeVec {
    fn as_ref(&self) -> &[MemBox<Value>] {
        self.as_slice()
    }
}

trait IndexRef {
    fn copy_element(&self) -> PartialVMResult<Value>;
}

impl IndexRef for Box<IndexedRef> {
    fn copy_element(&self) -> PartialVMResult<Value> {
        let (parent, index) = self.as_ref();
        parent
            .try_borrow()?
            .prim_vec_ref()?
            .value_at(*index)
            .map(ValueRef::copy_value)
            .ok_or_else(|| partial_vm_error!(INDEX_OUT_OF_BOUNDS))
    }
}

// -------------------------------------------------------------------------------------------------
// Reference Conversions
// -------------------------------------------------------------------------------------------------
// Implementation of Move copy. It is intentional we avoid implementing the standard library trait
// Clone, to prevent surprising behaviors from happening.

impl Value {
    pub fn copy_value(&self) -> Self {
        self.view().copy_value()
    }
}

impl ValueRef<'_> {
    pub(super) fn copy_value(self) -> Value {
        match self {
            Self::Invalid => Value::Invalid,
            Self::U8(x) => Value::U8(x),
            Self::U16(x) => Value::U16(x),
            Self::U32(x) => Value::U32(x),
            Self::U64(x) => Value::U64(x),
            Self::U128(x) => Value::U128(Box::new(*x)),
            Self::U256(x) => Value::U256(Box::new(*x)),
            Self::Bool(x) => Value::Bool(x),
            Self::Address(x) => Value::Address(Box::new(*x)),
            // Container copies must not share their value cells.
            Self::Struct(x) => Value::Struct(Struct::from_cells(x.iter().map(MemBox::copy_value))),
            Self::Variant(x) => {
                Value::make_variant_boxed(x.tag(), x.iter().map(MemBox::copy_value))
            }
            Self::Vec(x) => Value::Vec(x.iter().map(MemBox::copy_value).collect()),
            Self::PrimVec(x) => Value::PrimVec(map_prim_vec!(PrimVecRef, x, items, items.clone())),
            Self::DirectReference(x) => Value::DirectReference(x.ptr_clone()),
            Self::IndexedReference((parent, index)) => {
                Value::IndexedReference(Box::new((parent.ptr_clone(), *index)))
            }
        }
    }
}

impl MemBox<Value> {
    pub fn copy_value(&self) -> Self {
        Self::new(self.borrow().copy_value())
    }
}

impl Reference {
    pub fn copy_value(&self) -> Self {
        self.as_ref().copy_value()
    }
}

impl ReferenceRef<'_> {
    fn copy_value(self) -> Reference {
        match self {
            Self::Value(x) => Reference::Value(x.ptr_clone()),
            Self::Indexed((parent, index)) => {
                Reference::Indexed(Box::new((parent.ptr_clone(), *index)))
            }
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Constant Value Conversions
// -------------------------------------------------------------------------------------------------
// Helpers to convert to and from Constant Values, which are what the execution AST holds for
// Constants.

impl Value {
    /// Allocates the constant in the provided arena
    pub(crate) fn into_constant_value(
        self,
        arena: &ArenaBuilder,
    ) -> PartialVMResult<ConstantValue> {
        macro_rules! alloc_vec {
            ($values:expr) => {
                arena.alloc_vec($values.into_iter())?
            };
        }
        match self {
            Value::Invalid => Err(partial_vm_error!(
                UNKNOWN_INVARIANT_VIOLATION_ERROR,
                "invalid value in constant"
            )),
            Value::DirectReference(_) | Value::IndexedReference(_) => Err(partial_vm_error!(
                UNKNOWN_INVARIANT_VIOLATION_ERROR,
                "invalid reference in constant"
            )),
            // TODO: auto-gen this?
            Value::U8(value) => Ok(ConstantValue::U8(value)),
            Value::U16(value) => Ok(ConstantValue::U16(value)),
            Value::U32(value) => Ok(ConstantValue::U32(value)),
            Value::U64(value) => Ok(ConstantValue::U64(value)),
            Value::U128(value) => Ok(ConstantValue::U128(*value)),
            Value::U256(value) => Ok(ConstantValue::U256(*value)),
            Value::Bool(value) => Ok(ConstantValue::Bool(value)),
            Value::Address(value) => Ok(ConstantValue::Address(*value)),

            Value::Vec(values) => {
                let constants = values
                    .into_iter()
                    .map(|v| v.take().into_constant_value(arena))
                    .collect::<PartialVMResult<Vec<_>>>()?;
                let constants = alloc_vec!(constants);
                Ok(ConstantValue::Container(ConstantContainer::Vec(constants)))
            }
            Value::PrimVec(prim_vec) => Ok(ConstantValue::Container(match prim_vec {
                PrimVec::VecU8(values) => ConstantContainer::VecU8(alloc_vec!(values)),
                PrimVec::VecU16(values) => ConstantContainer::VecU16(alloc_vec!(values)),
                PrimVec::VecU32(values) => ConstantContainer::VecU32(alloc_vec!(values)),
                PrimVec::VecU64(values) => ConstantContainer::VecU64(alloc_vec!(values)),
                PrimVec::VecU128(values) => ConstantContainer::VecU128(alloc_vec!(values)),
                PrimVec::VecU256(values) => ConstantContainer::VecU256(alloc_vec!(values)),
                PrimVec::VecBool(values) => ConstantContainer::VecBool(alloc_vec!(values)),
                PrimVec::VecAddress(values) => ConstantContainer::VecAddress(alloc_vec!(values)),
            })),
            Value::Struct(values) => {
                let constants = values
                    .0
                    .into_iter()
                    .map(|v| v.take().into_constant_value(arena))
                    .collect::<PartialVMResult<Vec<_>>>()?;
                let constants = alloc_vec!(constants);
                Ok(ConstantValue::Container(ConstantContainer::Struct(
                    constants,
                )))
            }
            Value::Variant(variant) => {
                let (tag, values) = variant.0.into_parts();
                let constants = values
                    .into_iter()
                    .map(|v| v.take().into_constant_value(arena))
                    .collect::<PartialVMResult<Vec<_>>>()?;
                let constants = alloc_vec!(constants);
                Ok(ConstantValue::Container(ConstantContainer::Variant(
                    tag, constants,
                )))
            }
        }
    }
}

impl ConstantValue {
    /// Performs a deep copy of the constant value
    pub fn to_value(&self) -> Value {
        match self {
            // TODO: auto-gen this?
            ConstantValue::U8(value) => Value::U8(*value),
            ConstantValue::U16(value) => Value::U16(*value),
            ConstantValue::U32(value) => Value::U32(*value),
            ConstantValue::U64(value) => Value::U64(*value),
            ConstantValue::U128(value) => Value::U128(Box::new(*value)),
            ConstantValue::U256(value) => Value::U256(Box::new(*value)),
            ConstantValue::Bool(value) => Value::Bool(*value),
            ConstantValue::Address(value) => Value::Address(Box::new(*value)),
            ConstantValue::Container(container) => container.to_value(),
        }
    }
}

impl ConstantContainer {
    /// Performs a deep copy of the constant value
    pub fn to_value(&self) -> Value {
        match self {
            ConstantContainer::Vec(const_values) => {
                let values = const_values
                    .iter()
                    .map(ConstantValue::to_value)
                    .map(MemBox::new)
                    .collect();
                Value::Vec(values)
            }
            ConstantContainer::Struct(const_values) => {
                let values = const_values
                    .iter()
                    .map(ConstantValue::to_value)
                    .map(MemBox::new)
                    .collect::<Vec<_>>();
                Value::Struct(Struct::pack_boxed(values))
            }
            // TODO: auto-gen this?
            ConstantContainer::VecU8(const_values) => {
                Value::PrimVec(PrimVec::VecU8(const_values.iter().copied().collect()))
            }
            ConstantContainer::VecU64(const_values) => {
                Value::PrimVec(PrimVec::VecU64(const_values.iter().copied().collect()))
            }
            ConstantContainer::VecU128(const_values) => {
                Value::PrimVec(PrimVec::VecU128(const_values.iter().copied().collect()))
            }
            ConstantContainer::VecBool(const_values) => {
                Value::PrimVec(PrimVec::VecBool(const_values.iter().copied().collect()))
            }
            ConstantContainer::VecAddress(const_values) => {
                Value::PrimVec(PrimVec::VecAddress(const_values.iter().copied().collect()))
            }
            ConstantContainer::VecU16(const_values) => {
                Value::PrimVec(PrimVec::VecU16(const_values.iter().copied().collect()))
            }
            ConstantContainer::VecU32(const_values) => {
                Value::PrimVec(PrimVec::VecU32(const_values.iter().copied().collect()))
            }
            ConstantContainer::VecU256(const_values) => {
                Value::PrimVec(PrimVec::VecU256(const_values.iter().copied().collect()))
            }
            ConstantContainer::Variant(tag, const_values) => {
                let values = const_values
                    .iter()
                    .map(ConstantValue::to_value)
                    .map(MemBox::new)
                    .collect::<Vec<_>>();
                Value::Variant(Variant::pack_boxed(*tag, values))
            }
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Equality
// -------------------------------------------------------------------------------------------------
// Equality tests of Move values. Errors are raised when types mismatch.
//
// It is intended to NOT use or even implement the standard library traits Eq and Partial Eq due
// to:
// 1. They do not allow errors to be returned.
// 2. They can be invoked without the user being noticed thanks to operator overloading.
//
// Eq and Partial Eq must also NOT be derived for the reasons above plus that the
// derived implementation differs from the semantics we want.

impl Value {
    pub fn equals(&self, other: &Value) -> PartialVMResult<bool> {
        self.view().equals(&other.view())
    }
}

impl ValueRef<'_> {
    fn equals(&self, other: &Self) -> PartialVMResult<bool> {
        if let (Some(lhs), Some(rhs)) = (self.as_reference(), other.as_reference()) {
            return lhs.equals(rhs);
        }
        match (self, other) {
            (Self::U8(v1), Self::U8(v2)) => Ok(v1 == v2),
            (Self::U16(v1), Self::U16(v2)) => Ok(v1 == v2),
            (Self::U32(v1), Self::U32(v2)) => Ok(v1 == v2),
            (Self::U64(v1), Self::U64(v2)) => Ok(v1 == v2),
            (Self::U128(v1), Self::U128(v2)) => Ok(v1 == v2),
            (Self::U256(v1), Self::U256(v2)) => Ok(v1 == v2),
            (Self::Bool(v1), Self::Bool(v2)) => Ok(v1 == v2),
            (Self::Address(v1), Self::Address(v2)) => Ok(v1 == v2),
            (Self::PrimVec(v1), Self::PrimVec(v2)) => Ok(v1.len() == v2.len()
                && match_prim_vec_pair!(
                    PrimVecRef,
                    v1,
                    v2,
                    lhs,
                    rhs,
                    lhs.as_slice() == rhs.as_slice(),
                    partial_vm_error!(
                        INTERNAL_TYPE_ERROR,
                        "cannot compare values: {:?}, {:?}",
                        v1,
                        v2
                    )
                )?),
            (Self::Vec(v1), Self::Vec(v2)) => Ok(v1.len() == v2.len()
                && v1.iter().zip(v2.iter()).try_fold(true, |acc, (a, b)| {
                    let a_ref = a.try_borrow()?;
                    let b_ref = b.try_borrow()?;
                    a_ref.equals(&b_ref).map(|eq| acc && eq)
                })?),
            (Self::Struct(v1), Self::Struct(v2)) => Ok(v1.len() == v2.len()
                && v1.iter().zip(v2.iter()).try_fold(true, |acc, (a, b)| {
                    let a_ref = a.try_borrow()?;
                    let b_ref = b.try_borrow()?;
                    a_ref.equals(&b_ref).map(|eq| acc && eq)
                })?),
            (Self::Variant(tv1), Self::Variant(tv2)) => {
                let (tag1, v1) = tv1.as_ref();
                let (tag2, v2) = tv2.as_ref();
                Ok(tag1 == tag2
                    && v1.len() == v2.len()
                    && v1.iter().zip(v2.iter()).try_fold(true, |acc, (a, b)| {
                        let a_ref = a.try_borrow()?;
                        let b_ref = b.try_borrow()?;
                        a_ref.equals(&b_ref).map(|eq| acc && eq)
                    })?)
            }
            _ => Err(partial_vm_error!(
                INTERNAL_TYPE_ERROR,
                "cannot compare values: {:?}, {:?}",
                self,
                other
            )),
        }
    }
}

impl Reference {
    pub fn equals(&self, other: &Reference) -> PartialVMResult<bool> {
        self.as_ref().equals(other.as_ref())
    }
}

impl ReferenceRef<'_> {
    fn equals(self, other: Self) -> PartialVMResult<bool> {
        match (self, other) {
            (Self::Value(lhs), Self::Value(rhs)) if lhs.ptr_eq(rhs) => Ok(true),
            (Self::Value(lhs), Self::Value(rhs)) => {
                let lhs = lhs.try_borrow()?;
                let rhs = rhs.try_borrow()?;
                lhs.equals(&rhs)
            }
            (Self::Indexed((lhs, i)), Self::Indexed((rhs, j))) if lhs.ptr_eq(rhs) => {
                let borrowed = lhs.try_borrow()?;
                Ok(match_prim_vec!(
                    PrimVecRef,
                    borrowed.prim_vec_ref()?,
                    items,
                    items.safe_get(*i)? == items.safe_get(*j)?
                ))
            }
            (Self::Indexed((lhs, i)), Self::Indexed((rhs, j))) => {
                let lhs = lhs.try_borrow()?;
                let rhs = rhs.try_borrow()?;
                match_prim_vec_pair!(
                    PrimVecRef,
                    lhs.prim_vec_ref()?,
                    rhs.prim_vec_ref()?,
                    a,
                    b,
                    a.safe_get(*i)? == b.safe_get(*j)?,
                    partial_vm_error!(
                        INTERNAL_TYPE_ERROR,
                        "cannot compare values: {:?}, {:?}",
                        self,
                        other
                    )
                )
            }
            (Self::Value(cell), Self::Indexed((parent, index)))
            | (Self::Indexed((parent, index)), Self::Value(cell)) => {
                let boxed = cell.try_borrow()?;
                let parent = parent.try_borrow()?;
                let ValueRef::PrimVec(vec) = parent.view() else {
                    return Err(partial_vm_error!(
                        INTERNAL_TYPE_ERROR,
                        "invalid indexed reference: {:?}",
                        parent
                    ));
                };
                match (vec, boxed.view()) {
                    (PrimVecRef::VecU8(lhs), ValueRef::U8(rhs)) => {
                        Ok(*lhs.safe_get(*index)? == rhs)
                    }
                    (PrimVecRef::VecU16(lhs), ValueRef::U16(rhs)) => {
                        Ok(*lhs.safe_get(*index)? == rhs)
                    }
                    (PrimVecRef::VecU32(lhs), ValueRef::U32(rhs)) => {
                        Ok(*lhs.safe_get(*index)? == rhs)
                    }
                    (PrimVecRef::VecU64(lhs), ValueRef::U64(rhs)) => {
                        Ok(*lhs.safe_get(*index)? == rhs)
                    }
                    (PrimVecRef::VecU128(lhs), ValueRef::U128(rhs)) => {
                        Ok(lhs.safe_get(*index)? == rhs)
                    }
                    (PrimVecRef::VecU256(lhs), ValueRef::U256(rhs)) => {
                        Ok(lhs.safe_get(*index)? == rhs)
                    }
                    (PrimVecRef::VecBool(lhs), ValueRef::Bool(rhs)) => {
                        Ok(*lhs.safe_get(*index)? == rhs)
                    }
                    (PrimVecRef::VecAddress(lhs), ValueRef::Address(rhs)) => {
                        Ok(lhs.safe_get(*index)? == rhs)
                    }
                    _ => Err(partial_vm_error!(
                        INTERNAL_TYPE_ERROR,
                        "cannot compare values: {:?}, {:?}",
                        self,
                        other
                    )),
                }
            }
        }
    }
}

impl FixedSizeVec {
    pub fn equals(&self, other: &FixedSizeVec) -> PartialVMResult<bool> {
        if self.len() != other.len() {
            return Err(partial_vm_error!(
                INTERNAL_TYPE_ERROR,
                "cannot compare fixed size vectors of different lengths: {:?}, {:?}",
                self,
                other
            ));
        }
        for (a, b) in self.iter().zip(other.iter()) {
            let a_ref = a.try_borrow()?;
            let b_ref = b.try_borrow()?;
            if !a_ref.equals(&b_ref)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

// -------------------------------------------------------------------------------------------------
// Read Ref
// -------------------------------------------------------------------------------------------------
// Implementation for the Move operation `read_ref` -- copies the value.

impl Reference {
    pub fn read_ref(self) -> PartialVMResult<Value> {
        match self {
            Reference::Value(mem_box) => Ok(mem_box.try_borrow()?.copy_value()),
            Reference::Indexed(index_ref) => index_ref.copy_element(),
        }
    }
}

impl StructRef {
    pub fn read_ref(self) -> PartialVMResult<Value> {
        Ok(self.0.try_borrow()?.copy_value())
    }
}

// -------------------------------------------------------------------------------------------------
// Write Ref
// -------------------------------------------------------------------------------------------------
// Implementation for the Move operation `write_ref`

impl Reference {
    pub fn write_ref(self, value: Value) -> PartialVMResult<()> {
        match self {
            // In this case, we assume a well-typed program, so just write it in
            Reference::Value(mut mem_box) => drop(mem_box.replace(value)),
            Reference::Indexed(index_ref) => {
                macro_rules! assign {
                    // Pattern for boxed assignment: dereference the boxed value.
                    (Box, $vec:expr, $ndx:expr, $variant:ident, $value:expr) => {{
                        let Some(target) = $vec.get_mut($ndx) else {
                            return Err(partial_vm_error!(
                                INDEX_OUT_OF_BOUNDS,
                                "failed in write_ref: index lookup failure"
                            ));
                        };
                        let Value::$variant(val_box) = $value else {
                            return Err(partial_vm_error!(
                                UNKNOWN_INVARIANT_VIOLATION_ERROR,
                                "failed in write_ref: type mismatch"
                            ));
                        };
                        *target = *val_box;
                    }};
                    // Pattern for direct assignment: assign the value directly.
                    ($vec:expr, $ndx:expr, $variant:ident, $value:expr) => {{
                        let Some(target) = $vec.get_mut($ndx) else {
                            return Err(partial_vm_error!(
                                INDEX_OUT_OF_BOUNDS,
                                "failed in write_ref: index lookup failure"
                            ));
                        };
                        let Value::$variant(inner_val) = $value else {
                            return Err(partial_vm_error!(
                                UNKNOWN_INVARIANT_VIOLATION_ERROR,
                                "failed in write_ref: type mismatch"
                            ));
                        };
                        *target = inner_val;
                    }};
                }
                let (vec, ndx) = &*index_ref;
                match vec.try_borrow_mut()?.prim_vec_mut_ref()? {
                    PrimVecMut::VecU8(items) => assign!(items, *ndx, U8, value),
                    PrimVecMut::VecU16(items) => assign!(items, *ndx, U16, value),
                    PrimVecMut::VecU32(items) => assign!(items, *ndx, U32, value),
                    PrimVecMut::VecU64(items) => assign!(items, *ndx, U64, value),
                    PrimVecMut::VecU128(items) => assign!(Box, items, *ndx, U128, value),
                    PrimVecMut::VecU256(items) => assign!(Box, items, *ndx, U256, value),
                    PrimVecMut::VecBool(items) => assign!(items, *ndx, Bool, value),
                    PrimVecMut::VecAddress(items) => assign!(Box, items, *ndx, Address, value),
                };
            }
        }
        Ok(())
    }
}

// -------------------------------------------------------------------------------------------------
// Borrowing
// -------------------------------------------------------------------------------------------------
// Implementation of borrowing in Move: convert a value to a reference, borrow field, and
// an element from a vector.

impl StructRef {
    pub fn borrow_field(&self, index: usize) -> PartialVMResult<Value> {
        // Borrow the inner Value from the MemBox.
        let container = self.0.try_borrow()?;
        match container.view() {
            // If the contained value is a Struct (i.e. a FixedSizeVec),
            // index into it to obtain the desired field.
            ValueRef::Struct(fixed_vec) => {
                // fixed_vec is a FixedSizeVec, so we can use the Index impl.
                let field: &MemBox<Value> = fixed_vec.safe_get(index)?;
                Ok(Value::DirectReference(field.ptr_clone()))
            }
            // If not a struct, return an error.
            _ => Err(partial_vm_error!(
                UNKNOWN_INVARIANT_VIOLATION_ERROR,
                "Container is not a struct"
            )),
        }
    }
}

impl VariantRef {
    /// Returns the variant tag if the contained value is a variant.
    pub fn get_tag(&self) -> PartialVMResult<VariantTag> {
        Ok(self.0.try_borrow()?.variant_ref()?.tag())
    }

    /// Checks that the variant tag matches the expected tag.
    pub fn check_tag(&self, expected_tag: VariantTag) -> PartialVMResult<()> {
        let tag = self.0.try_borrow()?.variant_ref()?.tag();
        if tag == expected_tag {
            Ok(())
        } else {
            Err(partial_vm_error!(
                VARIANT_TAG_MISMATCH,
                "Variant tag mismatch: expected {:?}, found {:?}",
                expected_tag,
                tag
            ))
        }
    }

    /// Borrows all variant fields in declaration order.
    pub fn unpack_variant(&self) -> PartialVMResult<Vec<Value>> {
        let value_ref = self.0.try_borrow()?;
        if let ValueRef::Variant(boxed_variant) = value_ref.view() {
            let (_tag, fixed_vec) = boxed_variant.as_ref();
            // fixed_vec is a FixedSizeVec; we iterate over its fields.
            let mut result = Vec::new();
            for field in fixed_vec.iter() {
                // Use ptr_clone() to create a new pointer to the field.
                result.push(Value::DirectReference(field.ptr_clone()));
            }
            Ok(result)
        } else {
            Err(partial_vm_error!(
                UNKNOWN_INVARIANT_VIOLATION_ERROR,
                "Value is not a variant"
            ))
        }
    }
}

impl VectorRef {
    /// Borrows the vector element at `index`.
    pub fn borrow_elem(&self, index: usize, type_param: &Type) -> PartialVMResult<Value> {
        self.borrow_elem_specialized(index, VectorSpecialization::try_from(type_param)?)
    }

    pub(crate) fn borrow_elem_specialized(
        &self,
        index: usize,
        specialization: VectorSpecialization,
    ) -> PartialVMResult<Value> {
        // Borrow the container inside the MemBox.
        let borrowed = self.0.try_borrow()?;
        let value = borrowed.view();
        check_elem_layout(specialization, value)?;
        match value {
            // For a Vec container, extract the element.
            ValueRef::Vec(vec) => {
                if index >= vec.len() {
                    return Err(partial_vm_error!(
                        VECTOR_OPERATION_ERROR,
                        "Index out of bounds in Vec"
                    )
                    .with_sub_status(INDEX_OUT_OF_BOUNDS));
                }
                let elem = vec.safe_get(index)?;
                // Return a reference value to the element.
                Ok(Value::DirectReference(elem.ptr_clone()))
            }
            // For a primitive vector, return an Indexed reference.
            ValueRef::PrimVec(prim_vec) => {
                // Determine the length of the inner vector.
                let len = match prim_vec {
                    PrimVecRef::VecU8(items) => items.len(),
                    PrimVecRef::VecU16(items) => items.len(),
                    PrimVecRef::VecU32(items) => items.len(),
                    PrimVecRef::VecU64(items) => items.len(),
                    PrimVecRef::VecU128(items) => items.len(),
                    PrimVecRef::VecU256(items) => items.len(),
                    PrimVecRef::VecBool(items) => items.len(),
                    PrimVecRef::VecAddress(items) => items.len(),
                };
                if index >= len {
                    return Err(partial_vm_error!(
                        VECTOR_OPERATION_ERROR,
                        "Index out of bounds in PrimVec"
                    )
                    .with_sub_status(INDEX_OUT_OF_BOUNDS));
                }
                // Return an indexed reference.
                Ok(Value::IndexedReference(Box::new((
                    self.0.ptr_clone(),
                    index,
                ))))
            }
            // If the container is neither a Vec nor a PrimVec, signal an error.
            _ => Err(partial_vm_error!(
                INTERNAL_TYPE_ERROR,
                "Container is not a vector"
            )),
        }
    }
}

impl SignerRef {
    /// Borrows the signer’s field (at index 0) as a reference.
    pub fn borrow_signer(&self) -> PartialVMResult<Value> {
        // Borrow the inner value from the MemBox.
        let container = self.0.try_borrow()?;
        match container.view() {
            // Expect a struct, i.e. a FixedSizeVec of fields.
            ValueRef::Struct(fixed_vec) => {
                // Ensure that the struct has exactly one field.
                if fixed_vec.len() != 1 {
                    return Err(partial_vm_error!(
                        UNKNOWN_INVARIANT_VIOLATION_ERROR,
                        "Signer struct must contain exactly one field"
                    ));
                }
                // Retrieve the 0th element.
                let field = fixed_vec.safe_get(0)?;
                // Check that the field is an address.
                let ValueRef::Address(_) = field.try_borrow()?.view() else {
                    return Err(partial_vm_error!(
                        UNKNOWN_INVARIANT_VIOLATION_ERROR,
                        "Signer struct field must be an address"
                    ));
                };

                // Return it as a reference by cloning its pointer.
                Ok(Value::DirectReference(field.ptr_clone()))
            }
            _ => Err(partial_vm_error!(
                UNKNOWN_INVARIANT_VIOLATION_ERROR,
                "Container is not a signer"
            )),
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Public Value Constructors
// -------------------------------------------------------------------------------------------------
// Constructors to allow the creation of values outside of this module.

// Define a macro to generate primitive vector constructors.
macro_rules! impl_vector_fn {
    ($fn_name:ident, $variant:ident, $item_ty:ty) => {
        pub fn $fn_name(it: impl IntoIterator<Item = $item_ty>) -> Self {
            let vec: ThinVec<$item_ty> = it.into_iter().collect();
            Value::PrimVec(PrimVec::$variant(vec))
        }
    };
}

impl Value {
    pub fn u8(x: u8) -> Self {
        Value::U8(x)
    }

    pub fn u16(x: u16) -> Self {
        Value::U16(x)
    }

    pub fn u32(x: u32) -> Self {
        Value::U32(x)
    }

    pub fn u64(x: u64) -> Self {
        Value::U64(x)
    }

    pub fn u128(x: u128) -> Self {
        Value::U128(Box::new(x))
    }

    pub fn u256(x: u256::U256) -> Self {
        Value::U256(Box::new(x))
    }

    pub fn bool(x: bool) -> Self {
        Value::Bool(x)
    }

    pub fn address(x: AccountAddress) -> Self {
        Value::Address(Box::new(x))
    }

    /// A signer is a special struct containing exactly one field.
    /// Here we represent it as a struct (FixedSizeVec) with one element,
    /// which is the address wrapped as a Value.
    pub fn signer(x: AccountAddress) -> Self {
        let fields = vec![MemBox::new(Value::address(x))];
        Value::Struct(Struct::pack_boxed(fields))
    }

    pub fn struct_(struct_: Struct) -> Self {
        Value::Struct(struct_)
    }

    pub fn make_struct<I: IntoIterator<Item = Value>>(values: I) -> Self {
        Value::Struct(Struct::pack(values))
    }

    pub fn variant(variant: Variant) -> Self {
        Value::Variant(variant)
    }

    pub fn make_variant_boxed<I: IntoIterator<Item = MemBox<Value>>>(
        tag: VariantTag,
        values: I,
    ) -> Self {
        Value::Variant(Variant::pack_boxed(tag, values))
    }

    pub fn make_variant<I: IntoIterator<Item = Value>>(tag: VariantTag, values: I) -> Self {
        Value::Variant(Variant::pack(tag, values))
    }

    impl_vector_fn!(vector_u8, VecU8, u8);
    impl_vector_fn!(vector_u16, VecU16, u16);
    impl_vector_fn!(vector_u32, VecU32, u32);
    impl_vector_fn!(vector_u64, VecU64, u64);
    impl_vector_fn!(vector_u128, VecU128, u128);
    impl_vector_fn!(vector_u256, VecU256, u256::U256);
    impl_vector_fn!(vector_bool, VecBool, bool);
    impl_vector_fn!(vector_address, VecAddress, AccountAddress);
}

// -------------------------------------------------------------------------------------------------
// Casting
// -------------------------------------------------------------------------------------------------
// Constructors to allow the creation of values outside of this module. Due to the public value
// types being opaque to an external user, the following public APIs are required to enable
// conversion between types in order to gain access to specific operations certain more refined
// types offer. For example, one must convert a `Value` to a `Struct` before unpack can be called.
//
// It is expected that the caller will keep track of the invariants and guarantee the conversion
// will succeed. An error will be raised in case of a violation.

pub trait VMValueCast<T> {
    fn cast(self) -> PartialVMResult<T>;
}

// Macro to implement casting for primitive Value variants.
macro_rules! impl_vm_value_cast_primitive {
    ($target_ty:ty, $variant:ident, $transform:expr) => {
        impl VMValueCast<$target_ty> for Value {
            fn cast(self) -> PartialVMResult<$target_ty> {
                match self {
                    Value::$variant(x) => Ok($transform(x)),
                    other => Err(partial_vm_error!(
                        INTERNAL_TYPE_ERROR,
                        "Expected Value::{} but found {:?}",
                        stringify!($variant),
                        other
                    )),
                }
            }
        }
    };
}

impl_vm_value_cast_primitive!(u8, U8, |x| x);
impl_vm_value_cast_primitive!(u16, U16, |x| x);
impl_vm_value_cast_primitive!(u32, U32, |x| x);
impl_vm_value_cast_primitive!(u64, U64, |x| x);
impl_vm_value_cast_primitive!(u128, U128, |x: Box<u128>| *x);
impl_vm_value_cast_primitive!(u256::U256, U256, |x: Box<u256::U256>| *x);
impl_vm_value_cast_primitive!(bool, Bool, |x| x);
impl_vm_value_cast_primitive!(AccountAddress, Address, |x: Box<AccountAddress>| *x);
impl VMValueCast<Reference> for Value {
    fn cast(self) -> PartialVMResult<Reference> {
        match self {
            Value::DirectReference(cell) => Ok(Reference::Value(cell)),
            Value::IndexedReference(indexed) => Ok(Reference::Indexed(indexed)),
            other => Err(partial_vm_error!(
                INTERNAL_TYPE_ERROR,
                "Expected Value::Reference but found {:?}",
                other
            )),
        }
    }
}

impl VMValueCast<StructRef> for Value {
    fn cast(self) -> PartialVMResult<StructRef> {
        match self {
            Value::DirectReference(mem_box) => {
                {
                    let inner = mem_box.try_borrow()?;
                    if !matches!(inner.view(), ValueRef::Struct(_)) {
                        return Err(partial_vm_error!(
                            INTERNAL_TYPE_ERROR,
                            "Expected a Struct in reference, found {:?}",
                            inner
                        ));
                    }
                }
                Ok(StructRef(mem_box))
            }
            Value::IndexedReference(_) => Err(partial_vm_error!(
                INTERNAL_TYPE_ERROR,
                "Expected a Struct reference, got an Indexed reference"
            )),
            other => Err(partial_vm_error!(
                INTERNAL_TYPE_ERROR,
                "Expected a Struct, found {:?}",
                other
            )),
        }
    }
}

impl VMValueCast<VariantRef> for Value {
    fn cast(self) -> PartialVMResult<VariantRef> {
        match self {
            Value::DirectReference(mem_box) => {
                {
                    let inner = mem_box.try_borrow()?;
                    if !matches!(inner.view(), ValueRef::Variant(_)) {
                        return Err(partial_vm_error!(
                            INTERNAL_TYPE_ERROR,
                            "Expected a Variant in reference, found {:?}",
                            inner
                        ));
                    }
                }
                Ok(VariantRef(mem_box))
            }
            Value::IndexedReference(_) => Err(partial_vm_error!(
                INTERNAL_TYPE_ERROR,
                "Expected a Variant reference, got an Indexed reference"
            )),
            other => Err(partial_vm_error!(
                INTERNAL_TYPE_ERROR,
                "Expected a Variant, found {:?}",
                other
            )),
        }
    }
}

impl VMValueCast<SignerRef> for Value {
    fn cast(self) -> PartialVMResult<SignerRef> {
        match self {
            Value::DirectReference(mem_box) => {
                {
                    let inner = mem_box.try_borrow()?;
                    if let ValueRef::Struct(struct_) = inner.view() {
                        if struct_.len() != 1 {
                            return Err(partial_vm_error!(
                                INTERNAL_TYPE_ERROR,
                                "Expected signer struct with one field, found {} fields",
                                struct_.len()
                            ));
                        }
                    } else {
                        return Err(partial_vm_error!(
                            INTERNAL_TYPE_ERROR,
                            "Expected a Struct in reference, found {:?}",
                            inner
                        ));
                    }
                }
                Ok(SignerRef(mem_box))
            }
            Value::IndexedReference(_) => Err(partial_vm_error!(
                INTERNAL_TYPE_ERROR,
                "Expected a Struct reference, got an Indexed reference"
            )),
            other => Err(partial_vm_error!(
                INTERNAL_TYPE_ERROR,
                "Expected a Struct, found {:?}",
                other
            )),
        }
    }
}

impl VMValueCast<VectorRef> for Value {
    fn cast(self) -> PartialVMResult<VectorRef> {
        match self {
            Value::Vec(_) | Value::PrimVec(_) => Ok(VectorRef(MemBox::new(self))),
            Value::DirectReference(mem_box) => {
                {
                    let inner = mem_box.try_borrow()?;
                    if !matches!(inner.view(), ValueRef::Vec(_) | ValueRef::PrimVec(_)) {
                        return Err(partial_vm_error!(
                            INTERNAL_TYPE_ERROR,
                            "Expected a vector container in reference, found {:?}",
                            inner
                        ));
                    }
                }
                Ok(VectorRef(mem_box))
            }
            Value::IndexedReference(_) => Err(partial_vm_error!(
                INTERNAL_TYPE_ERROR,
                "Expected a vector container, got an Indexed reference"
            )),
            other => Err(partial_vm_error!(
                INTERNAL_TYPE_ERROR,
                "Expected a vector container, found {:?}",
                other
            )),
        }
    }
}

impl VMValueCast<Vector> for Value {
    fn cast(self) -> PartialVMResult<Vector> {
        match self {
            // Accept both container forms.
            Value::Vec(_) | Value::PrimVec(_) => Ok(Vector(self)),
            other => Err(partial_vm_error!(
                INTERNAL_TYPE_ERROR,
                "Expected a Vector, found {:?}",
                other
            )),
        }
    }
}

impl VMValueCast<Struct> for Value {
    fn cast(self) -> PartialVMResult<Struct> {
        match self {
            // Accept both container forms.
            Value::Struct(struct_) => Ok(struct_),
            other => Err(partial_vm_error!(
                INTERNAL_TYPE_ERROR,
                "Expected a Struct, found {:?}",
                other
            )),
        }
    }
}

impl VMValueCast<Variant> for Value {
    fn cast(self) -> PartialVMResult<Variant> {
        match self {
            // Accept both container forms.
            Value::Variant(struct_) => Ok(struct_),
            other => Err(partial_vm_error!(
                INTERNAL_TYPE_ERROR,
                "Expected a Variant, found {:?}",
                other
            )),
        }
    }
}

impl VMValueCast<IntegerValue> for Value {
    fn cast(mut self) -> PartialVMResult<IntegerValue> {
        let value = std::mem::replace(&mut self, Value::Invalid);
        match value {
            Value::U8(x) => Ok(IntegerValue::U8(x)),
            Value::U16(x) => Ok(IntegerValue::U16(x)),
            Value::U32(x) => Ok(IntegerValue::U32(x)),
            Value::U64(x) => Ok(IntegerValue::U64(x)),
            Value::U128(x) => Ok(IntegerValue::U128(*x)),
            Value::U256(x) => Ok(IntegerValue::U256(*x)),
            v => Err(partial_vm_error!(
                INTERNAL_TYPE_ERROR,
                "cannot cast {:?} to integer",
                v
            )),
        }
    }
}

macro_rules! impl_vec_vm_value_cast {
    ($vec_type:ty, $prim_vec_type:ident, $error_msg:expr) => {
        impl VMValueCast<Vec<$vec_type>> for Value {
            fn cast(self) -> PartialVMResult<Vec<$vec_type>> {
                match self {
                    Value::PrimVec(prim_vec) => match prim_vec {
                        PrimVec::$prim_vec_type(vec) => Ok(vec.into_vec()),
                        v => Err(partial_vm_error!(INTERNAL_TYPE_ERROR, $error_msg, v)),
                    },
                    v => Err(partial_vm_error!(INTERNAL_TYPE_ERROR, $error_msg, v)),
                }
            }
        }
    };
}

impl_vec_vm_value_cast!(u8, VecU8, "cannot cast {:?} to vector<u8>");
impl_vec_vm_value_cast!(u64, VecU64, "cannot cast {:?} to vector<u64>");
impl_vec_vm_value_cast!(
    AccountAddress,
    VecAddress,
    "cannot cast {:?} to vector<address>"
);

impl VMValueCast<Vec<Value>> for Value {
    fn cast(self) -> PartialVMResult<Vec<Value>> {
        match self {
            Value::Vec(entries) => Ok(entries
                .into_iter()
                .map(|entry| entry.take())
                .collect::<Vec<_>>()),
            v => Err(partial_vm_error!(
                INTERNAL_TYPE_ERROR,
                "cannot cast {:?} to Vec<Value>",
                v
            )),
        }
    }
}

macro_rules! impl_vm_value_cast_integer {
    ($target_type:ty, $variant:ident, $error_msg:expr) => {
        impl VMValueCast<$target_type> for IntegerValue {
            fn cast(self) -> PartialVMResult<$target_type> {
                match self {
                    Self::$variant(x) => Ok(x),
                    v => Err(partial_vm_error!(INTERNAL_TYPE_ERROR, $error_msg, v)),
                }
            }
        }
    };
}

impl_vm_value_cast_integer!(u8, U8, "cannot cast {:?} to u8");
impl_vm_value_cast_integer!(u16, U16, "cannot cast {:?} to u16");
impl_vm_value_cast_integer!(u32, U32, "cannot cast {:?} to u32");
impl_vm_value_cast_integer!(u64, U64, "cannot cast {:?} to u64");
impl_vm_value_cast_integer!(u128, U128, "cannot cast {:?} to u128");
impl_vm_value_cast_integer!(u256::U256, U256, "cannot cast {:?} to u256");

impl IntegerValue {
    pub fn value_as<T>(self) -> PartialVMResult<T>
    where
        Self: VMValueCast<T>,
    {
        VMValueCast::cast(self)
    }
}

impl Value {
    pub fn value_as<T>(self) -> PartialVMResult<T>
    where
        Self: VMValueCast<T>,
    {
        VMValueCast::cast(self)
    }
}

// -------------------------------------------------------------------------------------------------
// Integer Operations
// -------------------------------------------------------------------------------------------------
// Arithmetic operations and conversions for integer values.

macro_rules! checked_arithmetic_op {
    ($func_name:ident, $op:ident, $error_msg:expr) => {
        pub fn $func_name(self, other: Self) -> PartialVMResult<Self> {
            use IntegerValue::*;
            let res = match (self, other) {
                (U8(l), U8(r)) => u8::$op(l, r).map(IntegerValue::U8),
                (U16(l), U16(r)) => u16::$op(l, r).map(IntegerValue::U16),
                (U32(l), U32(r)) => u32::$op(l, r).map(IntegerValue::U32),
                (U64(l), U64(r)) => u64::$op(l, r).map(IntegerValue::U64),
                (U128(l), U128(r)) => u128::$op(l, r).map(IntegerValue::U128),
                (U256(l), U256(r)) => u256::U256::$op(l, r).map(IntegerValue::U256),
                (l, r) => {
                    return Err(partial_vm_error!(INTERNAL_TYPE_ERROR, $error_msg, l, r));
                }
            };
            res.ok_or_else(|| partial_vm_error!(ARITHMETIC_ERROR))
        }
    };
}

macro_rules! simple_bitwise_op {
    ($func_name:ident, $op:tt, $error_msg:expr) => {
        pub fn $func_name(self, other: Self) -> PartialVMResult<Self> {
            use IntegerValue::*;
            Ok(match (self, other) {
                (U8(l), U8(r)) => IntegerValue::U8(l $op r),
                (U16(l), U16(r)) => IntegerValue::U16(l $op r),
                (U32(l), U32(r)) => IntegerValue::U32(l $op r),
                (U64(l), U64(r)) => IntegerValue::U64(l $op r),
                (U128(l), U128(r)) => IntegerValue::U128(l $op r),
                (U256(l), U256(r)) => IntegerValue::U256(l $op r),
                (l, r) => {
                    return Err(partial_vm_error!(INTERNAL_TYPE_ERROR,$error_msg, l, r));
                }
            })
        }
    };
}

macro_rules! shift_op {
    ($func_name:ident, $op:tt, $error_msg:expr) => {
        pub fn $func_name(self, n_bits: u8) -> PartialVMResult<Self> {
            use IntegerValue::*;
            Ok(match self {
                U8(x) => {
                    if n_bits >= 8 {
                        return Err(partial_vm_error!(ARITHMETIC_ERROR));
                    }
                    IntegerValue::U8(x.$op(n_bits)?)
                }
                U16(x) => {
                    if n_bits >= 16 {
                        return Err(partial_vm_error!(ARITHMETIC_ERROR));
                    }
                    IntegerValue::U16(x.$op(n_bits)?)
                }
                U32(x) => {
                    if n_bits >= 32 {
                        return Err(partial_vm_error!(ARITHMETIC_ERROR));
                    }
                    IntegerValue::U32(x.$op(n_bits)?)
                }
                U64(x) => {
                    if n_bits >= 64 {
                        return Err(partial_vm_error!(ARITHMETIC_ERROR));
                    }
                    IntegerValue::U64(x.$op(n_bits)?)
                }
                U128(x) => {
                    if n_bits >= 128 {
                        return Err(partial_vm_error!(ARITHMETIC_ERROR));
                    }
                    IntegerValue::U128(x.$op(n_bits)?)
                }
                U256(x) => IntegerValue::U256(x.$op(n_bits)?),
            })
        }
    };
}

macro_rules! comparison_op {
    ($func_name:ident, $op:tt, $error_msg:expr) => {
        pub fn $func_name(self, other: Self) -> PartialVMResult<bool> {
            use IntegerValue::*;
            Ok(match (self, other) {
                (U8(l), U8(r)) => l $op r,
                (U16(l), U16(r)) => l $op r,
                (U32(l), U32(r)) => l $op r,
                (U64(l), U64(r)) => l $op r,
                (U128(l), U128(r)) => l $op r,
                (U256(l), U256(r)) => l $op r,
                (l, r) => {
                    return Err(partial_vm_error!(INTERNAL_TYPE_ERROR, $error_msg, l, r));
                }
            })
        }
    };
}

macro_rules! cast_integer {
    ($func_name:ident, $target_type:ty) => {
        pub fn $func_name(self) -> PartialVMResult<$target_type> {
            use IntegerValue::*;

            match self {
                U8(x) => <$target_type>::try_from(x).map_err(|_| {
                    partial_vm_error!(
                        ARITHMETIC_ERROR,
                        "Cannot cast u8({}) to {}",
                        x,
                        stringify!($target_type)
                    )
                }),
                U16(x) => <$target_type>::try_from(x).map_err(|_| {
                    partial_vm_error!(
                        ARITHMETIC_ERROR,
                        "Cannot cast u16({}) to {}",
                        x,
                        stringify!($target_type)
                    )
                }),
                U32(x) => <$target_type>::try_from(x).map_err(|_| {
                    partial_vm_error!(
                        ARITHMETIC_ERROR,
                        "Cannot cast u32({}) to {}",
                        x,
                        stringify!($target_type)
                    )
                }),
                U64(x) => <$target_type>::try_from(x).map_err(|_| {
                    partial_vm_error!(
                        ARITHMETIC_ERROR,
                        "Cannot cast u64({}) to {}",
                        x,
                        stringify!($target_type)
                    )
                }),
                U128(x) => <$target_type>::try_from(x).map_err(|_| {
                    partial_vm_error!(
                        ARITHMETIC_ERROR,
                        "Cannot cast u128({}) to {}",
                        x,
                        stringify!($target_type)
                    )
                }),
                U256(x) => {
                    if x > move_core_types::u256::U256::from(<$target_type>::MAX) {
                        Err(partial_vm_error!(
                            ARITHMETIC_ERROR,
                            "Cannot cast u256({}) to {}",
                            x,
                            stringify!($target_type)
                        ))
                    } else {
                        move_binary_format::checked_as!(x, $target_type)
                    }
                }
            }
        }
    };
}

impl IntegerValue {
    // Define arithmetic operations using the checked_arithmetic_op! macro
    checked_arithmetic_op!(add_checked, checked_add, "Cannot add {:?} and {:?}");
    checked_arithmetic_op!(sub_checked, checked_sub, "Cannot sub {:?} from {:?}");
    checked_arithmetic_op!(mul_checked, checked_mul, "Cannot mul {:?} and {:?}");
    checked_arithmetic_op!(div_checked, checked_div, "Cannot div {:?} by {:?}");
    checked_arithmetic_op!(rem_checked, checked_rem, "Cannot rem {:?} by {:?}");

    // Define the bitwise operations using the simple_bitwise_op! macro
    simple_bitwise_op!(bit_or, |, "Cannot bit_or {:?} and {:?}");
    simple_bitwise_op!(bit_and, &, "Cannot bit_and {:?} and {:?}");
    simple_bitwise_op!(bit_xor, ^, "Cannot bit_xor {:?} and {:?}");

    // Define the shift operations using the shift_op! macro
    shift_op!(
        shl_checked,
        safe_shift_left,
        "Cannot left shift {:?} by {:?}"
    );
    shift_op!(
        shr_checked,
        safe_shift_right,
        "Cannot right shift {:?} by {:?}"
    );

    // Define the comparison operations using the comparison_op! macro
    comparison_op!(lt, <, "Cannot compare {:?} and {:?}: incompatible integer types");
    comparison_op!(le, <=, "Cannot compare {:?} and {:?}: incompatible integer types");
    comparison_op!(gt, >, "Cannot compare {:?} and {:?}: incompatible integer types");
    comparison_op!(ge, >=, "Cannot compare {:?} and {:?}: incompatible integer types");

    // Generate cast functions for all types up to u256
    cast_integer!(cast_u8, u8);
    cast_integer!(cast_u16, u16);
    cast_integer!(cast_u32, u32);
    cast_integer!(cast_u64, u64);
    cast_integer!(cast_u128, u128);

    pub fn cast_u256(self) -> PartialVMResult<u256::U256> {
        use IntegerValue::*;
        match self {
            U8(x) => Ok(u256::U256::from(x)),
            U16(x) => Ok(u256::U256::from(x)),
            U32(x) => Ok(u256::U256::from(x)),
            U64(x) => Ok(u256::U256::from(x)),
            U128(x) => Ok(u256::U256::from(x)),
            U256(x) => Ok(x),
        }
    }

    pub fn into_value(self) -> Value {
        use IntegerValue::*;
        match self {
            U8(x) => Value::u8(x),
            U16(x) => Value::u16(x),
            U32(x) => Value::u32(x),
            U64(x) => Value::u64(x),
            U128(x) => Value::u128(x),
            U256(x) => Value::u256(x),
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Owned Integer Operations
// -------------------------------------------------------------------------------------------------

macro_rules! owned_integer_op {
    ($name:ident) => {
        pub fn $name(self, other: Self) -> PartialVMResult<Self> {
            let rhs = other.value_as::<IntegerValue>()?;
            let lhs = self.integer_snapshot()?;
            self.with_integer_result(lhs.$name(rhs)?)
        }
    };
}

macro_rules! owned_integer_cast {
    ($name:ident, $variant:ident, $constructor:ident) => {
        pub fn $name(self) -> PartialVMResult<Self> {
            if matches!(&self, Value::$variant(_)) {
                return Ok(self);
            }
            let value = self.integer_snapshot()?.$name()?;
            drop(self);
            Ok(Self::$constructor(value))
        }
    };
}

impl Value {
    pub(crate) fn integer_snapshot(&self) -> PartialVMResult<IntegerValue> {
        Ok(match self {
            Value::U8(v) => IntegerValue::U8(*v),
            Value::U16(v) => IntegerValue::U16(*v),
            Value::U32(v) => IntegerValue::U32(*v),
            Value::U64(v) => IntegerValue::U64(*v),
            Value::U128(v) => IntegerValue::U128(**v),
            Value::U256(v) => IntegerValue::U256(**v),
            value @ (Value::Invalid
            | Value::Bool(_)
            | Value::Address(_)
            | Value::Vec(_)
            | Value::PrimVec(_)
            | Value::Struct(_)
            | Value::Variant(_)
            | Value::DirectReference(_)
            | Value::IndexedReference(_)) => {
                return Err(partial_vm_error!(
                    INTERNAL_TYPE_ERROR,
                    "cannot cast {:?} to integer",
                    value
                ));
            }
        })
    }

    pub(crate) fn with_integer_result(self, result: IntegerValue) -> PartialVMResult<Self> {
        Ok(match (self, result) {
            (Value::U8(_), IntegerValue::U8(v)) => Value::U8(v),
            (Value::U16(_), IntegerValue::U16(v)) => Value::U16(v),
            (Value::U32(_), IntegerValue::U32(v)) => Value::U32(v),
            (Value::U64(_), IntegerValue::U64(v)) => Value::U64(v),
            (Value::U128(mut payload), IntegerValue::U128(v)) => {
                *payload = v;
                Value::U128(payload)
            }
            (Value::U256(mut payload), IntegerValue::U256(v)) => {
                *payload = v;
                Value::U256(payload)
            }
            (value, result) => {
                return Err(partial_vm_error!(
                    INTERNAL_TYPE_ERROR,
                    "integer result type mismatch: {:?}, {:?}",
                    value,
                    result
                ));
            }
        })
    }

    owned_integer_op!(add_checked);

    owned_integer_op!(sub_checked);

    owned_integer_op!(mul_checked);

    owned_integer_op!(div_checked);

    owned_integer_op!(rem_checked);

    owned_integer_op!(bit_or);

    owned_integer_op!(bit_and);

    owned_integer_op!(bit_xor);

    owned_integer_cast!(cast_u8, U8, u8);

    owned_integer_cast!(cast_u16, U16, u16);

    owned_integer_cast!(cast_u32, U32, u32);

    owned_integer_cast!(cast_u64, U64, u64);

    owned_integer_cast!(cast_u128, U128, u128);

    owned_integer_cast!(cast_u256, U256, u256);

    pub fn shl_checked(self, bits: u8) -> PartialVMResult<Self> {
        let result = self.integer_snapshot()?.shl_checked(bits)?;
        self.with_integer_result(result)
    }

    pub fn shr_checked(self, bits: u8) -> PartialVMResult<Self> {
        let result = self.integer_snapshot()?.shr_checked(bits)?;
        self.with_integer_result(result)
    }
}

// -------------------------------------------------------------------------------------------------
// Struct Operations
// -------------------------------------------------------------------------------------------------

impl Struct {
    /// Returns the length of the fixed-size vector.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn pack<I: IntoIterator<Item = Value>>(input: I) -> Self {
        Self::from_cells(input.into_iter().map(MemBox::new))
    }

    pub fn pack_boxed(input: Vec<MemBox<Value>>) -> Self {
        Self::from_cells(input)
    }

    pub fn from_cells(input: impl IntoIterator<Item = MemBox<Value>>) -> Self {
        Struct(FixedSizeVec(input.into_iter().collect()))
    }

    pub fn unpack(self) -> impl Iterator<Item = Value> {
        self.0
            .into_iter()
            .map(|value| value.take())
            .collect::<Vec<_>>()
            .into_iter()
    }

    /// Returns an iterator over the fields
    pub fn iter(&self) -> std::slice::Iter<'_, MemBox<Value>> {
        self.0.iter()
    }

    pub fn as_slice(&self) -> &[MemBox<Value>] {
        self.0.as_slice()
    }
}

// Implement the `Index` trait to allow immutable indexing.
impl AsRef<[MemBox<Value>]> for Struct {
    fn as_ref(&self) -> &[MemBox<Value>] {
        self.as_slice()
    }
}

// -------------------------------------------------------------------------------------------------
// Variant Operations
// -------------------------------------------------------------------------------------------------

impl Variant {
    /// Returns the length of the fixed-size vector.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn pack<I: IntoIterator<Item = Value>>(tag: VariantTag, input: I) -> Self {
        Self::from_cells(tag, input.into_iter().map(MemBox::new))
    }

    pub fn pack_boxed<I: IntoIterator<Item = MemBox<Value>>>(tag: VariantTag, input: I) -> Self {
        Self::from_cells(tag, input)
    }

    pub fn from_cells(tag: VariantTag, input: impl IntoIterator<Item = MemBox<Value>>) -> Self {
        Variant(TaggedThinSlice::from_vec(tag, input.into_iter().collect()))
    }

    pub fn tag(&self) -> VariantTag {
        self.0.tag()
    }

    pub fn as_ref(&self) -> (VariantTag, &[MemBox<Value>]) {
        (self.tag(), self.as_slice())
    }

    /// Returns an iterator over the fields
    pub fn iter(&self) -> std::slice::Iter<'_, MemBox<Value>> {
        self.as_slice().iter()
    }

    pub fn as_slice(&self) -> &[MemBox<Value>] {
        self.0.as_slice()
    }

    pub fn unpack(self) -> impl Iterator<Item = Value> {
        let (_tag, fields) = self.0.into_parts();
        fields.into_iter().map(|value| value.take())
    }

    pub fn check_tag(&self, expected_tag: VariantTag) -> PartialVMResult<()> {
        let variant_tag = self.tag();
        if expected_tag != variant_tag {
            Err(partial_vm_error!(
                VARIANT_TAG_MISMATCH,
                "tag mismatch: expected {}, got {}",
                expected_tag,
                variant_tag
            ))
        } else {
            Ok(())
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Vector Operaitons
// -------------------------------------------------------------------------------------------------
// Implemented as a built-in data type.

pub const INDEX_OUT_OF_BOUNDS: u64 = NFE_VECTOR_ERROR_BASE + 1;
pub const POP_EMPTY_VEC: u64 = NFE_VECTOR_ERROR_BASE + 2;
pub const VEC_UNPACK_PARITY_MISMATCH: u64 = NFE_VECTOR_ERROR_BASE + 3;
pub const VEC_SIZE_LIMIT_REACHED: u64 = NFE_VECTOR_ERROR_BASE + 4;

fn range_out_of_bounds(i: usize, j: usize, len: usize) -> PartialVMError {
    partial_vm_error!(
        VECTOR_OPERATION_ERROR,
        "range [{i}, {j}) out of bounds for vector of length {len}",
    )
    .with_sub_status(INDEX_OUT_OF_BOUNDS)
}

fn check_vector_range(i: usize, j: usize, len: usize) -> PartialVMResult<()> {
    if i > j || j > len {
        return Err(range_out_of_bounds(i, j, len));
    }
    Ok(())
}

fn checked_range<T>(v: &[T], i: usize, j: usize) -> PartialVMResult<&[T]> {
    let len = v.len();
    v.get(i..j).ok_or_else(|| range_out_of_bounds(i, j, len))
}

fn replace_range_impl<T>(v: &mut ThinVec<T>, i: usize, j: usize, other: ThinVec<T>) -> ThinVec<T> {
    v.replace_range(i, j, other)
}

fn check_elem_layout(specialization: VectorSpecialization, v: ValueRef<'_>) -> PartialVMResult<()> {
    use PrimVecRef as PV;
    use VectorSpecialization as S;
    // Mirrors the original type-based check: a container value expects a `Container` element, and
    // each primitive-vector value expects its own primitive specialization. The specialization is
    // a faithful summary of the element type's vector representation, so the accept/reject verdict
    // is unchanged; the mismatch error names the expected specialization.
    macro_rules! expect {
        ($expected:expr) => {
            if specialization == $expected {
                Ok(())
            } else {
                Err(partial_vm_error!(
                    UNKNOWN_INVARIANT_VIOLATION_ERROR,
                    "vector elem layout mismatch, expected {:?}, got {:?}",
                    specialization,
                    v
                ))
            }
        };
    }
    match v {
        ValueRef::Vec(_) => expect!(S::Container),
        ValueRef::PrimVec(PV::VecU8(_)) => expect!(S::U8),
        ValueRef::PrimVec(PV::VecU16(_)) => expect!(S::U16),
        ValueRef::PrimVec(PV::VecU32(_)) => expect!(S::U32),
        ValueRef::PrimVec(PV::VecU64(_)) => expect!(S::U64),
        ValueRef::PrimVec(PV::VecU128(_)) => expect!(S::U128),
        ValueRef::PrimVec(PV::VecU256(_)) => expect!(S::U256),
        ValueRef::PrimVec(PV::VecBool(_)) => expect!(S::Bool),
        ValueRef::PrimVec(PV::VecAddress(_)) => expect!(S::Address),
        ValueRef::U8(_)
        | ValueRef::U16(_)
        | ValueRef::U32(_)
        | ValueRef::U64(_)
        | ValueRef::U128(_)
        | ValueRef::U256(_)
        | ValueRef::Bool(_)
        | ValueRef::Address(_)
        | ValueRef::Struct(_)
        | ValueRef::Variant(_)
        | ValueRef::Invalid
        | ValueRef::DirectReference(_)
        | ValueRef::IndexedReference(_) => Err(partial_vm_error!(
            UNKNOWN_INVARIANT_VIOLATION_ERROR,
            "value {:?} is not a vector",
            v
        )),
    }
}

macro_rules! match_vec_ref_container {
    (
        (mut $vec:ident)
        prim $r:ident => $prim_expr:expr;
        vec $r_vec:ident => $vec_expr:expr;
    ) => {
        match $vec.0 {
            VectorMatch::PrimVec(prim_vec) => {
                match_prim_vec!(PrimVecMut, prim_vec, $r, $prim_expr)
            }
            VectorMatch::Vec($r_vec) => $vec_expr,
        }
    };

    (
        ($vec:ident)
        prim $r:ident => $prim_expr:expr;
        vec $r_vec:ident => $vec_expr:expr;
    ) => {
        match $vec.0 {
            VectorMatch::PrimVec(prim_vec) => {
                match_prim_vec!(PrimVecRef, prim_vec, $r, $prim_expr)
            }
            VectorMatch::Vec($r_vec) => $vec_expr,
        }
    };
}

impl VectorMatchRef<'_> {
    fn len(&self) -> usize {
        match &self.0 {
            VectorMatch::Vec(vec) => vec.len(),
            VectorMatch::PrimVec(prim_vec) => (*prim_vec).len(),
        }
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl VectorMatchRefMut<'_> {
    fn len(&self) -> usize {
        match &self.0 {
            VectorMatch::Vec(vec) => vec.len(),
            VectorMatch::PrimVec(prim_vec) => {
                match_prim_vec!(PrimVecMut, prim_vec, items, items.len())
            }
        }
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

// A custom type that holds the vector's shared borrow.
pub struct VecU8Ref<'a> {
    guard: MemBoxRef<'a>,
}

impl VecU8Ref<'_> {
    pub fn as_slice(&self) -> &[u8] {
        self
    }
}

impl std::ops::Deref for VecU8Ref<'_> {
    type Target = [u8];

    #[allow(clippy::unreachable)]
    fn deref(&self) -> &Self::Target {
        let ValueRef::PrimVec(PrimVecRef::VecU8(vec)) = self.guard.view() else {
            unreachable!("INTERNAL PANIC: Value changed between matching and borrowing.");
        };
        vec.as_slice()
    }
}

impl VectorRef {
    pub fn elem_len(&self, type_param: &Type) -> PartialVMResult<usize> {
        self.elem_len_specialized(VectorSpecialization::try_from(type_param)?)
    }

    pub fn len(&self, type_param: &Type) -> PartialVMResult<Value> {
        Ok(Value::U64(checked_as!(self.elem_len(type_param)?, u64)?))
    }

    pub(crate) fn len_specialized(
        &self,
        specialization: VectorSpecialization,
    ) -> PartialVMResult<Value> {
        Ok(Value::U64(checked_as!(
            self.elem_len_specialized(specialization)?,
            u64
        )?))
    }

    fn elem_len_specialized(&self, specialization: VectorSpecialization) -> PartialVMResult<usize> {
        let value = self.0.try_borrow()?;
        check_elem_layout(specialization, value.view())?;
        Ok(value.vector_ref()?.len())
    }

    pub fn push_back(&self, e: Value, type_param: &Type, capacity: u64) -> PartialVMResult<()> {
        self.push_back_specialized(e, VectorSpecialization::try_from(type_param)?, capacity)
    }

    pub(crate) fn push_back_specialized(
        &self,
        e: Value,
        specialization: VectorSpecialization,
        capacity: u64,
    ) -> PartialVMResult<()> {
        let mut value = self.0.try_borrow_mut()?;
        check_elem_layout(specialization, value.view())?;
        let vec = value.vector_mut_ref()?;
        let size = vec.len();

        if size >= checked_as!(capacity, usize)? {
            return Err(partial_vm_error!(
                VECTOR_OPERATION_ERROR,
                "vector size limit is {capacity}",
            )
            .with_sub_status(VEC_SIZE_LIMIT_REACHED));
        }

        match_vec_ref_container!(
            (mut vec)
            prim r => r.push(VMValueCast::cast(e)?);
            vec r => r.push(MemBox::new(e));
        );
        Ok(())
    }

    /// Retains `v[start..end)`, moving the retained elements to the front and dropping all
    /// elements outside the range.
    pub fn keep_range(&self, start: usize, end: usize, type_param: &Type) -> PartialVMResult<()> {
        let specialization = VectorSpecialization::try_from(type_param)?;
        let mut value = self.0.try_borrow_mut()?;
        check_elem_layout(specialization, value.view())?;
        let vec = value.vector_mut_ref()?;
        check_vector_range(start, end, vec.len())?;
        match_vec_ref_container!(
            (mut vec)
            prim r => r.keep_range(start, end);
            vec r => r.keep_range(start, end);
        );
        Ok(())
    }

    /// Reverses `v` in place.
    pub fn reverse(&self, type_param: &Type) -> PartialVMResult<()> {
        let specialization = VectorSpecialization::try_from(type_param)?;
        let mut value = self.0.try_borrow_mut()?;
        check_elem_layout(specialization, value.view())?;
        let vec = value.vector_mut_ref()?;
        match_vec_ref_container!(
            (mut vec)
            prim r => r.reverse();
            vec r => r.reverse();
        );
        Ok(())
    }

    /// Copies `v[i..j)` into a new vector; `v` is untouched. Elements of boxed vectors are
    /// deep-copied.
    pub fn copy_range(&self, i: usize, j: usize, type_param: &Type) -> PartialVMResult<Value> {
        let specialization = VectorSpecialization::try_from(type_param)?;
        let value = self.0.try_borrow()?;
        check_elem_layout(specialization, value.view())?;
        Ok(match value.vector_ref()?.0 {
            VectorMatch::PrimVec(prim_vec) => Value::PrimVec(map_prim_vec!(
                PrimVecRef,
                prim_vec,
                items,
                checked_range(items, i, j)?.iter().cloned().collect()
            )),
            VectorMatch::Vec(items) => Value::Vec(
                checked_range(items, i, j)?
                    .iter()
                    .map(MemBox::copy_value)
                    .collect(),
            ),
        })
    }

    #[allow(clippy::arithmetic_side_effects)]
    pub fn copy_range_abstract_memory_size(
        &self,
        i: usize,
        j: usize,
        type_param: &Type,
    ) -> PartialVMResult<AbstractMemorySize> {
        let specialization = VectorSpecialization::try_from(type_param)?;
        let value = &*self.0.try_borrow()?;
        check_elem_layout(specialization, value)?;
        let config = SizeConfig {
            traverse_references: false,
            include_vector_size: true,
        };

        Ok(match value.vector_ref()?.0 {
            VectorMatch::PrimVec(prim_vec) => match_prim_vec!(
                prim_vec,
                items,
                primitive_vector_abstract_size(checked_range(items, i, j)?, true)
            ),
            VectorMatch::Vec(items) => checked_range(items, i, j)?.iter().try_fold(
                STRUCT_SIZE,
                |size, item| -> PartialVMResult<_> {
                    Ok(size + item.try_borrow()?.abstract_memory_size(&config)?)
                },
            )?,
        })
    }

    /// Removes `v[i..j)`, inserts all elements of `other` at position `i`, and returns the
    /// removed elements. The vector grows or shrinks by `other.len() - (j - i)`.
    pub fn replace_range(
        &self,
        i: usize,
        j: usize,
        other: Vector,
        type_param: &Type,
        capacity: u64,
    ) -> PartialVMResult<Value> {
        let specialization = VectorSpecialization::try_from(type_param)?;
        let mut value = self.0.try_borrow_mut()?;
        check_elem_layout(specialization, value.view())?;
        let Vector(other) = other;
        check_elem_layout(specialization, other.view())?;

        let other_len = other.vector_ref()?.len();
        let len = value.vector_mut_ref()?.len();
        check_vector_range(i, j, len)?;
        let new_len = len
            .checked_sub(j.saturating_sub(i))
            .and_then(|kept| kept.checked_add(other_len))
            .ok_or_else(|| {
                partial_vm_error!(
                    UNKNOWN_INVARIANT_VIOLATION_ERROR,
                    "vector length overflow during splice"
                )
            })?;
        if new_len > checked_as!(capacity, usize)? {
            return Err(partial_vm_error!(
                VECTOR_OPERATION_ERROR,
                "vector size limit is {capacity}",
            )
            .with_sub_status(VEC_SIZE_LIMIT_REACHED));
        }

        let mismatch = || {
            partial_vm_error!(
                INTERNAL_TYPE_ERROR,
                "vector::splice called on mismatched or non-vector containers"
            )
        };
        match (value.vector_mut_ref()?.0, other) {
            (VectorMatch::PrimVec(vec), Value::PrimVec(other_vec)) => {
                Ok(Value::PrimVec(map_prim_vec_pair!(
                    PrimVecMut,
                    PrimVec,
                    vec,
                    other_vec,
                    items,
                    other_items,
                    replace_range_impl(items, i, j, other_items),
                    mismatch()
                )?))
            }
            (VectorMatch::Vec(vec), Value::Vec(other_vec)) => {
                Ok(Value::Vec(replace_range_impl(vec, i, j, other_vec)))
            }
            _ => Err(mismatch()),
        }
    }

    pub fn as_bytes_ref(&self) -> PartialVMResult<VecU8Ref<'_>> {
        let guard = self.0.try_borrow()?;
        if !matches!(guard.view(), ValueRef::PrimVec(PrimVecRef::VecU8(_))) {
            return Err(partial_vm_error!(
                INTERNAL_TYPE_ERROR,
                "expected vector<u8>, found {:?}",
                self
            ));
        }
        Ok(VecU8Ref { guard })
    }

    pub fn pop(&self, type_param: &Type) -> PartialVMResult<Value> {
        self.pop_specialized(VectorSpecialization::try_from(type_param)?)
    }

    pub(crate) fn pop_specialized(
        &self,
        specialization: VectorSpecialization,
    ) -> PartialVMResult<Value> {
        let mut value = self.0.try_borrow_mut()?;
        check_elem_layout(specialization, value.view())?;

        macro_rules! pop_vec_item {
            ($items:expr, $value:ident, $rhs:expr) => {
                match $items.pop() {
                    Some($value) => Ok($rhs),
                    None => {
                        Err(partial_vm_error!(VECTOR_OPERATION_ERROR)
                            .with_sub_status(POP_EMPTY_VEC))
                    }
                }
            };
        }

        use PrimVecMut as PV;
        use VectorMatch as V;

        match value.vector_mut_ref()?.0 {
            V::PrimVec(PV::VecU8(xs)) => pop_vec_item!(xs, x, Value::U8(x)),
            V::PrimVec(PV::VecU16(xs)) => pop_vec_item!(xs, x, Value::U16(x)),
            V::PrimVec(PV::VecU32(xs)) => pop_vec_item!(xs, x, Value::U32(x)),
            V::PrimVec(PV::VecU64(xs)) => pop_vec_item!(xs, x, Value::U64(x)),
            V::PrimVec(PV::VecU128(xs)) => pop_vec_item!(xs, x, Value::U128(Box::new(x))),
            V::PrimVec(PV::VecU256(xs)) => pop_vec_item!(xs, x, Value::U256(Box::new(x))),
            V::PrimVec(PV::VecBool(xs)) => pop_vec_item!(xs, x, Value::Bool(x)),
            V::PrimVec(PV::VecAddress(xs)) => {
                pop_vec_item!(xs, x, Value::Address(Box::new(x)))
            }
            V::Vec(items) => pop_vec_item!(items, value, value.take()),
        }
    }

    pub fn swap(&self, idx1: usize, idx2: usize, type_param: &Type) -> PartialVMResult<()> {
        self.swap_specialized(idx1, idx2, VectorSpecialization::try_from(type_param)?)
    }

    pub(crate) fn swap_specialized(
        &self,
        idx1: usize,
        idx2: usize,
        specialization: VectorSpecialization,
    ) -> PartialVMResult<()> {
        let mut value = self.0.try_borrow_mut()?;
        check_elem_layout(specialization, value.view())?;

        macro_rules! swap {
            ($v: expr) => {{
                let v = $v;
                if idx1 >= v.len() || idx2 >= v.len() {
                    return Err(partial_vm_error!(VECTOR_OPERATION_ERROR)
                        .with_sub_status(INDEX_OUT_OF_BOUNDS));
                }
                v.swap(idx1, idx2);
            }};
        }

        use PrimVecMut as PV;
        use VectorMatch as V;

        match value.vector_mut_ref()?.0 {
            V::PrimVec(PV::VecU8(xs)) => swap!(xs),
            V::PrimVec(PV::VecU16(xs)) => swap!(xs),
            V::PrimVec(PV::VecU32(xs)) => swap!(xs),
            V::PrimVec(PV::VecU64(xs)) => swap!(xs),
            V::PrimVec(PV::VecU128(xs)) => swap!(xs),
            V::PrimVec(PV::VecU256(xs)) => swap!(xs),
            V::PrimVec(PV::VecBool(xs)) => swap!(xs),
            V::PrimVec(PV::VecAddress(xs)) => swap!(xs),
            V::Vec(items) => swap!(items),
        }
        Ok(())
    }
}

macro_rules! pack_vector {
    ($elements:expr, $vector_fn:expr) => {
        $vector_fn(
            $elements
                .into_iter()
                .map(|v| VMValueCast::cast(v))
                .collect::<PartialVMResult<Vec<_>>>()?,
        )
    };
}

macro_rules! take_and_map {
    ($container:expr, $map_fn:expr) => {
        $container.into_iter().map($map_fn).collect::<Vec<_>>()
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorSpecialization {
    U8,
    U16,
    U32,
    U64,
    U128,
    U256,
    Bool,
    Address,
    Container,
}

impl TryFrom<&Type> for VectorSpecialization {
    type Error = PartialVMError;

    fn try_from(ty: &Type) -> Result<Self, Self::Error> {
        Ok(match ty {
            Type::U8 => VectorSpecialization::U8,
            Type::U16 => VectorSpecialization::U16,
            Type::U32 => VectorSpecialization::U32,
            Type::U64 => VectorSpecialization::U64,
            Type::U128 => VectorSpecialization::U128,
            Type::U256 => VectorSpecialization::U256,
            Type::Bool => VectorSpecialization::Bool,
            Type::Address => VectorSpecialization::Address,
            Type::Vector(_) | Type::Signer | Type::Datatype(_) | Type::DatatypeInstantiation(_) => {
                VectorSpecialization::Container
            }
            Type::Reference(_) | Type::MutableReference(_) => {
                return Err(partial_vm_error!(
                    UNKNOWN_INVARIANT_VIOLATION_ERROR,
                    "invalid type param for vector: {:?}",
                    ty
                ));
            }
        })
    }
}

impl VectorSpecialization {
    /// Determine a vector's specialization directly from its element type term, resolving a
    /// type-parameter element through the frame's arguments — without realizing (or sizing) the
    /// element type. Only the element's outermost constructor matters.
    pub(crate) fn from_element(elem: &ArenaType, ty_args: &[Type]) -> PartialVMResult<Self> {
        Ok(match elem {
            ArenaType::U8 => VectorSpecialization::U8,
            ArenaType::U16 => VectorSpecialization::U16,
            ArenaType::U32 => VectorSpecialization::U32,
            ArenaType::U64 => VectorSpecialization::U64,
            ArenaType::U128 => VectorSpecialization::U128,
            ArenaType::U256 => VectorSpecialization::U256,
            ArenaType::Bool => VectorSpecialization::Bool,
            ArenaType::Address => VectorSpecialization::Address,
            ArenaType::Vector(_)
            | ArenaType::Signer
            | ArenaType::Datatype(_)
            | ArenaType::DatatypeInstantiation(_) => VectorSpecialization::Container,
            ArenaType::TyParam(idx) => {
                let ty = ty_args.get(*idx as usize).ok_or_else(|| {
                    partial_vm_error!(
                        UNKNOWN_INVARIANT_VIOLATION_ERROR,
                        "type parameter {idx} out of bounds -- len {}",
                        ty_args.len()
                    )
                })?;
                VectorSpecialization::try_from(ty)?
            }
            ArenaType::Reference(_) | ArenaType::MutableReference(_) => {
                return Err(partial_vm_error!(
                    UNKNOWN_INVARIANT_VIOLATION_ERROR,
                    "invalid type param for vector: {:?}",
                    elem
                ));
            }
        })
    }
}

impl Vector {
    pub fn pack(
        specialization: VectorSpecialization,
        elements: impl IntoIterator<Item = Value>,
    ) -> PartialVMResult<Value> {
        let container = match specialization {
            VectorSpecialization::U8 => pack_vector!(elements, Value::vector_u8),
            VectorSpecialization::U16 => pack_vector!(elements, Value::vector_u16),
            VectorSpecialization::U32 => pack_vector!(elements, Value::vector_u32),
            VectorSpecialization::U64 => pack_vector!(elements, Value::vector_u64),
            VectorSpecialization::U128 => pack_vector!(elements, Value::vector_u128),
            VectorSpecialization::U256 => pack_vector!(elements, Value::vector_u256),
            VectorSpecialization::Bool => pack_vector!(elements, Value::vector_bool),
            VectorSpecialization::Address => pack_vector!(elements, Value::vector_address),

            VectorSpecialization::Container => {
                Value::Vec(elements.into_iter().map(MemBox::new).collect())
            }
        };

        Ok(container)
    }

    pub fn empty(specialization: VectorSpecialization) -> PartialVMResult<Value> {
        Self::pack(specialization, vec![])
    }

    pub fn into_value(self) -> Value {
        self.0
    }

    pub fn unpack(self, type_param: &Type, expected_num: u64) -> PartialVMResult<Vec<Value>> {
        self.unpack_specialized(VectorSpecialization::try_from(type_param)?, expected_num)
    }

    pub(crate) fn unpack_specialized(
        self,
        specialization: VectorSpecialization,
        expected_num: u64,
    ) -> PartialVMResult<Vec<Value>> {
        check_elem_layout(specialization, self.0.view())?;

        use PrimVec as PV;
        use Value as V;

        let elements: Vec<Value> = match self.0 {
            V::PrimVec(PV::VecU8(xs)) => take_and_map!(xs, Value::U8),
            V::PrimVec(PV::VecU16(xs)) => take_and_map!(xs, Value::U16),
            V::PrimVec(PV::VecU32(xs)) => take_and_map!(xs, Value::U32),
            V::PrimVec(PV::VecU64(xs)) => take_and_map!(xs, Value::U64),
            V::PrimVec(PV::VecU128(xs)) => take_and_map!(xs, |x| Value::U128(Box::new(x))),
            // In-place collection reuses the U256 buffer to limit peak memory.
            V::PrimVec(PV::VecU256(xs)) => {
                take_and_map!(xs.into_vec(), |x| Value::U256(Box::new(x)))
            }
            V::PrimVec(PV::VecBool(xs)) => take_and_map!(xs, Value::Bool),
            V::PrimVec(PV::VecAddress(xs)) => {
                take_and_map!(xs, |x| Value::Address(Box::new(x)))
            }
            V::Vec(items) => items.into_iter().map(|v| v.take()).collect(),
            value => {
                return Err(partial_vm_error!(
                    UNKNOWN_INVARIANT_VIOLATION_ERROR,
                    "{:?} is not a vector",
                    value
                ));
            }
        };
        if checked_as!(expected_num, usize)? == elements.len() {
            Ok(elements)
        } else {
            Err(partial_vm_error!(VECTOR_OPERATION_ERROR)
                .with_sub_status(VEC_UNPACK_PARITY_MISMATCH))
        }
    }

    pub fn destroy_empty(self, type_param: &Type) -> PartialVMResult<()> {
        self.unpack(type_param, 0)?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn to_vec_u8(self) -> PartialVMResult<Vec<u8>> {
        check_elem_layout(VectorSpecialization::U8, self.0.view())?;
        if let Value::PrimVec(PrimVec::VecU8(xs)) = self.0 {
            Ok(xs.into_vec())
        } else {
            Err(partial_vm_error!(
                UNKNOWN_INVARIANT_VIOLATION_ERROR,
                "expected vector<u8>"
            ))
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Global Value Operations
// -------------------------------------------------------------------------------------------------
// Public APIs for GlobalValue. They allow global values to be created from external source (a.k.a.
// storage), and references to be taken from them. At the end of the transaction execution the
// dirty ones can be identified and wrote back to storage.

#[allow(clippy::unnecessary_wraps)]
impl GlobalValueImpl {
    fn fill(val: Value) -> Result<Self, (PartialVMError, Value)> {
        match val {
            container @ Value::Struct(_) => Ok(Self::Filled(MemBox::new(container))),
            val => Err((
                partial_vm_error!(
                    INTERNAL_TYPE_ERROR,
                    "Tried to fill a global value with a non-struct value: {val:#?}",
                ),
                val,
            )),
        }
    }

    fn move_from(&mut self) -> PartialVMResult<Value> {
        let value = std::mem::replace(self, Self::Empty);
        let value_box = match value {
            Self::Empty => {
                return Err(partial_vm_error!(MISSING_DATA));
            }
            Self::Filled(container) => {
                if !matches!(self, Self::Empty) {
                    return Err(partial_vm_error!(
                        UNKNOWN_INVARIANT_VIOLATION_ERROR,
                        "global value is not empty"
                    ));
                }
                if !matches!(container.try_borrow()?.view(), ValueRef::Struct(_)) {
                    return Err(partial_vm_error!(
                        INTERNAL_TYPE_ERROR,
                        "global value is not a struct: {:#?}",
                        container.try_borrow()?
                    ));
                }
                container
            }
        };
        Ok(value_box.take())
    }

    fn move_to(&mut self, val: Value) -> Result<(), (PartialVMError, Value)> {
        match self {
            Self::Filled(_) => {
                return Err((partial_vm_error!(RESOURCE_ALREADY_EXISTS), val));
            }
            Self::Empty => *self = Self::fill(val)?,
        }
        Ok(())
    }

    fn exists(&self) -> PartialVMResult<bool> {
        match self {
            Self::Filled(_) => Ok(true),
            Self::Empty => Ok(false),
        }
    }

    fn borrow_global(&self) -> PartialVMResult<Value> {
        match self {
            Self::Empty => Err(partial_vm_error!(MISSING_DATA)),
            GlobalValueImpl::Filled(container) => {
                if !matches!(container.try_borrow()?.view(), ValueRef::Struct(_)) {
                    return Err(partial_vm_error!(
                        INTERNAL_TYPE_ERROR,
                        "borrow_global: global value is not a struct: {:#?}",
                        container.try_borrow()?
                    ));
                }
                Ok(Value::direct_reference(container.ptr_clone()))
            }
        }
    }

    fn into_value(self) -> PartialVMResult<Option<Value>> {
        Ok(match self {
            Self::Empty => None,
            Self::Filled(container) => match container.take() {
                struct_ @ Value::Struct(_) => Some(struct_),
                other @ (Value::Invalid
                | Value::U8(_)
                | Value::U16(_)
                | Value::U32(_)
                | Value::U64(_)
                | Value::U128(_)
                | Value::U256(_)
                | Value::Bool(_)
                | Value::Address(_)
                | Value::Vec(_)
                | Value::PrimVec(_)
                | Value::Variant(_)
                | Value::DirectReference(_)
                | Value::IndexedReference(_)) => {
                    return Err(partial_vm_error!(
                        INTERNAL_TYPE_ERROR,
                        "global value is not a struct: {:#?}",
                        other
                    ));
                }
            },
        })
    }
}

impl GlobalValue {
    pub fn empty() -> Self {
        Self(GlobalValueImpl::Empty)
    }

    pub fn create(val: Value) -> PartialVMResult<Self> {
        Ok(Self(GlobalValueImpl::fill(val).map_err(|(err, _val)| err)?))
    }

    pub fn move_from(&mut self) -> PartialVMResult<Value> {
        self.0.move_from()
    }

    pub fn move_to(&mut self, val: Value) -> Result<(), (PartialVMError, Value)> {
        self.0.move_to(val)
    }

    pub fn borrow_global(&self) -> PartialVMResult<Value> {
        self.0.borrow_global()
    }

    pub fn exists(&self) -> PartialVMResult<bool> {
        self.0.exists()
    }

    pub fn into_value(self) -> PartialVMResult<Option<Value>> {
        self.0.into_value()
    }
}

// -------------------------------------------------------------------------------------------------
// Display
// -------------------------------------------------------------------------------------------------
// VM Value Displays for easier reading

fn display_list_of_items<T, I>(items: I, f: &mut fmt::Formatter) -> fmt::Result
where
    T: Display,
    I: IntoIterator<Item = T>,
{
    write!(f, "[")?;
    let mut items = items.into_iter();
    if let Some(x) = items.next() {
        write!(f, "{}", x)?;
        for x in items {
            write!(f, ", {}", x)?;
        }
    }
    write!(f, "]")
}

fn display_fixed_size_items(items: &[MemBox<Value>], f: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(f, "Struct(")?;
    display_list_of_items(items.iter().map(|mb| mb.borrow()), f)?;
    write!(f, ")")
}

impl Display for ValueRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            ValueRef::Invalid => write!(f, "Invalid"),
            // Primitives
            ValueRef::U8(x) => write!(f, "U8({})", x),
            ValueRef::U16(x) => write!(f, "U16({})", x),
            ValueRef::U32(x) => write!(f, "U32({})", x),
            ValueRef::U64(x) => write!(f, "U64({})", x),
            ValueRef::U128(x) => write!(f, "U128({})", x),
            ValueRef::U256(x) => write!(f, "U256({})", x),
            ValueRef::Bool(x) => write!(f, "Bool({})", x),
            ValueRef::Address(addr) => write!(f, "Address({})", addr.short_str_lossless()),

            // Containers
            ValueRef::Vec(vec) => {
                write!(f, "Vec(")?;
                display_list_of_items(vec.iter().map(|v| v.borrow()), f)?;
                write!(f, "])")
            }
            ValueRef::PrimVec(prim_vec) => write!(f, "PrimVec({})", prim_vec),
            ValueRef::Struct(s) => write!(f, "Struct({})", s.0),
            ValueRef::Variant(var) => {
                let (tag, fields) = var.as_ref();
                write!(f, "Variant(tag: {}, fields: ", tag)?;
                display_fixed_size_items(fields, f)?;
                write!(f, ")")
            }

            // References
            ValueRef::DirectReference(r) => {
                write!(f, "Reference({})", ReferenceRef::Value(r))
            }
            ValueRef::IndexedReference(r) => {
                write!(f, "Reference({})", ReferenceRef::Indexed(r))
            }
        }
    }
}

impl Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.view(), f)
    }
}

impl Display for MemBoxRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.view(), f)
    }
}

impl Display for PrimVecRef<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        macro_rules! display_items {
            ($name:expr, $items:expr) => {{
                write!(f, "{}(", $name)?;
                display_list_of_items($items.iter(), f)?;
                write!(f, ")")
            }};
        }
        match self {
            PrimVecRef::VecU8(items) => display_items!("VecU8", items),
            PrimVecRef::VecU16(items) => display_items!("VecU16", items),
            PrimVecRef::VecU32(items) => display_items!("VecU32", items),
            PrimVecRef::VecU64(items) => display_items!("VecU64", items),
            PrimVecRef::VecU128(items) => display_items!("VecU128", items),
            PrimVecRef::VecU256(items) => display_items!("VecU256", items),
            PrimVecRef::VecBool(items) => display_items!("VecBool", items),
            PrimVecRef::VecAddress(items) => display_items!("VecAddress", items),
        }
    }
}

impl Display for PrimVec {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.as_ref(), f)
    }
}

impl Display for FixedSizeVec {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        // Display the struct as a list of its fields.
        // Each field is a MemBox<Value>; we borrow the inner value to display it.
        display_fixed_size_items(self.as_slice(), f)
    }
}

impl Display for ReferenceRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReferenceRef::Value(mem_box) => write!(f, "{}", mem_box.borrow()),
            ReferenceRef::Indexed(index_ref) => {
                let guard = index_ref.0.borrow();
                let ValueRef::PrimVec(vec) = guard.view() else {
                    return Err(fmt::Error);
                };
                match_prim_vec!(
                    PrimVecRef,
                    vec,
                    vec,
                    write!(f, "{}", vec.safe_get(index_ref.1).map_err(|_| fmt::Error)?)
                )
            }
        }
    }
}

impl Display for Reference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.as_ref(), f)
    }
}

impl fmt::Display for ConstantValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConstantValue::U8(x) => write!(f, "{}", x),
            ConstantValue::U16(x) => write!(f, "{}", x),
            ConstantValue::U32(x) => write!(f, "{}", x),
            ConstantValue::U64(x) => write!(f, "{}", x),
            ConstantValue::U128(x) => write!(f, "{}", x),
            ConstantValue::U256(x) => write!(f, "{}", x),
            ConstantValue::Bool(b) => write!(f, "{}", b),
            ConstantValue::Address(addr) => write!(f, "{}", addr),
            ConstantValue::Container(c) => write!(f, "{}", c),
        }
    }
}

impl fmt::Display for ConstantContainer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConstantContainer::Vec(vec) => display_list_of_items(vec.iter(), f),
            ConstantContainer::Struct(vec) => display_list_of_items(vec.iter(), f),
            ConstantContainer::VecU8(vec) => display_list_of_items(vec.iter(), f),
            ConstantContainer::VecU64(vec) => display_list_of_items(vec.iter(), f),
            ConstantContainer::VecU128(vec) => display_list_of_items(vec.iter(), f),
            ConstantContainer::VecBool(vec) => display_list_of_items(vec.iter(), f),
            ConstantContainer::VecAddress(vec) => display_list_of_items(vec.iter(), f),
            ConstantContainer::VecU16(vec) => display_list_of_items(vec.iter(), f),
            ConstantContainer::VecU32(vec) => display_list_of_items(vec.iter(), f),
            ConstantContainer::VecU256(vec) => display_list_of_items(vec.iter(), f),
            ConstantContainer::Variant(tag, vec) => {
                write!(f, "|tag: {}|", tag)?;
                display_list_of_items(vec.iter(), f)
            }
        }
    }
}

#[cfg(any(debug_assertions, feature = "testing"))]
pub mod debug {
    use crate::execution::interpreter::locals::StackFrame;

    use super::*;
    use std::fmt::Write;

    macro_rules! debug_write {
        ($($toks: tt)*) => {
            write!($($toks)*).expect("failed to write to buffer")
        };
    }

    macro_rules! debug_writeln {
        ($($toks: tt)*) => {
            writeln!($($toks)*).expect("failed to write to buffer")
        };
    }

    fn print_invalid<B: Write>(buf: &mut B) -> PartialVMResult<()> {
        debug_write!(buf, "-");
        Ok(())
    }

    fn print_u8<B: Write>(buf: &mut B, x: &u8) -> PartialVMResult<()> {
        debug_write!(buf, "{}", x);
        Ok(())
    }

    fn print_u16<B: Write>(buf: &mut B, x: &u16) -> PartialVMResult<()> {
        debug_write!(buf, "{}", x);
        Ok(())
    }

    fn print_u32<B: Write>(buf: &mut B, x: &u32) -> PartialVMResult<()> {
        debug_write!(buf, "{}", x);
        Ok(())
    }

    fn print_u64<B: Write>(buf: &mut B, x: &u64) -> PartialVMResult<()> {
        debug_write!(buf, "{}", x);
        Ok(())
    }

    fn print_u128<B: Write>(buf: &mut B, x: &u128) -> PartialVMResult<()> {
        debug_write!(buf, "{}", x);
        Ok(())
    }

    fn print_u256<B: Write>(buf: &mut B, x: &u256::U256) -> PartialVMResult<()> {
        debug_write!(buf, "{}", x);
        Ok(())
    }

    fn print_bool<B: Write>(buf: &mut B, x: &bool) -> PartialVMResult<()> {
        debug_write!(buf, "{}", x);
        Ok(())
    }

    fn print_address<B: Write>(buf: &mut B, x: &AccountAddress) -> PartialVMResult<()> {
        debug_write!(buf, "{}", x);
        Ok(())
    }

    fn print_reference<B: Write>(buf: &mut B, reference: ReferenceRef<'_>) -> PartialVMResult<()> {
        debug_write!(buf, "(&) ");
        let value = reference.copy_value().read_ref()?;
        print_value_impl(buf, value.view())
    }

    fn print_value_impl<B: Write>(buf: &mut B, val: ValueRef<'_>) -> PartialVMResult<()> {
        match val {
            ValueRef::Invalid => print_invalid(buf),
            ValueRef::U8(x) => print_u8(buf, &x),
            ValueRef::U16(x) => print_u16(buf, &x),
            ValueRef::U32(x) => print_u32(buf, &x),
            ValueRef::U64(x) => print_u64(buf, &x),
            ValueRef::U128(x) => print_u128(buf, x),
            ValueRef::U256(x) => print_u256(buf, x),
            ValueRef::Bool(x) => print_bool(buf, &x),
            ValueRef::Address(x) => print_address(buf, x),
            ValueRef::DirectReference(r) => print_reference(buf, ReferenceRef::Value(r)),
            ValueRef::IndexedReference(r) => print_reference(buf, ReferenceRef::Indexed(r)),
            ValueRef::Vec(items) => print_list(buf, "[", items.iter(), print_box_value_impl, "]"),
            ValueRef::PrimVec(prim_vec) => match prim_vec {
                PrimVecRef::VecU8(items) => print_list(buf, "[", items.iter(), print_u8, "]"),
                PrimVecRef::VecU16(items) => print_list(buf, "[", items.iter(), print_u16, "]"),
                PrimVecRef::VecU32(items) => print_list(buf, "[", items.iter(), print_u32, "]"),
                PrimVecRef::VecU64(items) => print_list(buf, "[", items.iter(), print_u64, "]"),
                PrimVecRef::VecU128(items) => print_list(buf, "[", items.iter(), print_u128, "]"),
                PrimVecRef::VecU256(u256s) => print_list(buf, "[", u256s.iter(), print_u256, "]"),
                PrimVecRef::VecBool(items) => print_list(buf, "[", items.iter(), print_bool, "]"),
                PrimVecRef::VecAddress(items) => {
                    print_list(buf, "[", items.iter(), print_address, "]")
                }
            },
            ValueRef::Struct(fields) => {
                print_list(buf, "{ ", fields.iter(), print_box_value_impl, " }")
            }
            ValueRef::Variant(variant_) => {
                let (tag, fields) = variant_.as_ref();
                print_list(
                    buf,
                    &format!("|{}|{{ ", tag),
                    fields.iter(),
                    print_box_value_impl,
                    " }",
                )
            }
        }
    }

    #[allow(clippy::borrowed_box)]
    fn print_box_value_impl<B: Write>(buf: &mut B, val: &MemBox<Value>) -> PartialVMResult<()> {
        let val_ref = val.try_borrow()?;
        print_value_impl(buf, val_ref.view())
    }

    fn print_list<'a, B, I, X, F>(
        buf: &mut B,
        begin: &str,
        items: I,
        print: F,
        end: &str,
    ) -> PartialVMResult<()>
    where
        B: Write,
        X: 'a,
        I: IntoIterator<Item = &'a X>,
        F: Fn(&mut B, &X) -> PartialVMResult<()>,
    {
        debug_write!(buf, "{}", begin);
        let mut it = items.into_iter();
        if let Some(x) = it.next() {
            print(buf, x)?;
            for x in it {
                debug_write!(buf, ", ");
                print(buf, x)?;
            }
        }
        debug_write!(buf, "{}", end);
        Ok(())
    }

    #[cfg(any(debug_assertions, feature = "testing"))]
    pub fn print_stack_frame<B: Write>(
        buf: &mut B,
        stack_frame: &StackFrame,
    ) -> PartialVMResult<()> {
        // REVIEW: The number of spaces in the indent is currently hard coded.
        for (idx, val) in stack_frame.iter().enumerate() {
            debug_write!(buf, "            [{}] ", idx);
            let val_ref = val.borrow();
            print_value_impl(buf, val_ref.view())?;
            debug_writeln!(buf);
        }
        Ok(())
    }

    pub fn print_value<B: Write>(buf: &mut B, val: &Value) -> PartialVMResult<()> {
        print_value_impl(buf, val.view())
    }
}

// -------------------------------------------------------------------------------------------------
// Serialization & Deserialization
// -------------------------------------------------------------------------------------------------

// BCS implementation for VM values. Although values are represented by Rust enums that carry
// type information in their tags, serialization must not rely on those tags.
//
// 1. Depending on the internal representation, it may be impossible to reconstruct the layout
//    from a value. For example, a general container does not identify its Move type.
// 2. The internal representation can change and break any one-to-one mapping. An untagged runtime
//    representation would carry no type information in the value itself.
//
// Serialization and deserialization therefore use an explicit representation of the type layout.

use serde::{
    Deserialize,
    de::Error as DeError,
    ser::{Error as SerError, SerializeSeq, SerializeTuple},
};

struct SerializableCells<'a>(&'a [MemBox<Value>]);

impl Value {
    pub fn simple_deserialize(blob: &[u8], layout: &MoveTypeLayout) -> Option<Value> {
        bcs::from_bytes_seed(SeedWrapper { layout }, blob).ok()
    }

    pub fn typed_serialize(&self, layout: &MoveTypeLayout) -> Option<Vec<u8>> {
        match bcs::to_bytes(&AnnotatedValue { layout, val: self }) {
            Ok(bytes) => Some(bytes),
            Err(e) => {
                debug_assert!(
                    false,
                    "BCS failed to serialize value {:?} with layout {:?}. Error: {:?}",
                    self, layout, e
                );
                None
            }
        }
    }

    pub fn serialize(&self) -> Option<Vec<u8>> {
        bcs::to_bytes(self).ok()
    }
}

impl serde::Serialize for Value {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.view().serialize(serializer)
    }
}

impl serde::Serialize for ValueRef<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match *self {
            ValueRef::U8(x) => serializer.serialize_u8(x),
            ValueRef::U16(x) => serializer.serialize_u16(x),
            ValueRef::U32(x) => serializer.serialize_u32(x),
            ValueRef::U64(x) => serializer.serialize_u64(x),
            ValueRef::U128(x) => serializer.serialize_u128(*x),
            ValueRef::U256(x) => x.serialize(serializer),
            ValueRef::Bool(x) => serializer.serialize_bool(x),
            ValueRef::Address(x) => x.serialize(serializer),

            ValueRef::Struct(struct_) => struct_.0.serialize(serializer),
            ValueRef::Variant(variant) => {
                let tag = if variant.tag() as u64 > VARIANT_TAG_MAX_VALUE {
                    return Err(serde::ser::Error::custom(format!(
                        "Variant tag {} is greater than the maximum allowed value of {}",
                        variant.tag(),
                        VARIANT_TAG_MAX_VALUE
                    )));
                } else {
                    checked_as!(variant.tag(), u8).map_err(|e| {
                        serde::ser::Error::custom(format!(
                            "Variant tag {} cannot be safely cast to u8: {:?}",
                            variant.tag(),
                            e
                        ))
                    })?
                };

                let mut t = serializer.serialize_tuple(2)?;
                t.serialize_element(&tag)?;
                t.serialize_element(&SerializableCells(variant.as_slice()))?;
                t.end()
            }

            ValueRef::PrimVec(prim_vec) => prim_vec.serialize(serializer),

            ValueRef::Vec(v) => {
                let mut t = serializer.serialize_seq(Some(v.len()))?;
                for val in v.iter() {
                    let val = val.borrow();
                    t.serialize_element(&val.view())?;
                }
                t.end()
            }
            val @ (ValueRef::Invalid
            | ValueRef::DirectReference(_)
            | ValueRef::IndexedReference(_)) => Err(invariant_violation::<S>(format!(
                "cannot serialize value {val:?}",
            ))),
        }
    }
}

impl serde::Serialize for PrimVec {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_ref().serialize(serializer)
    }
}

impl serde::Serialize for PrimVecRef<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            PrimVecRef::VecU8(r) => r.as_slice().serialize(serializer),
            PrimVecRef::VecU16(r) => r.as_slice().serialize(serializer),
            PrimVecRef::VecU32(r) => r.as_slice().serialize(serializer),
            PrimVecRef::VecU64(r) => r.as_slice().serialize(serializer),
            PrimVecRef::VecU128(r) => r.as_slice().serialize(serializer),
            PrimVecRef::VecU256(r) => r.as_slice().serialize(serializer),
            PrimVecRef::VecBool(r) => r.as_slice().serialize(serializer),
            PrimVecRef::VecAddress(r) => r.as_slice().serialize(serializer),
        }
    }
}

impl serde::Serialize for FixedSizeVec {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut t = serializer.serialize_tuple(self.len())?;
        for val in self.iter() {
            let val = val.borrow();
            t.serialize_element(&val.view())?;
        }
        t.end()
    }
}

impl serde::Serialize for SerializableCells<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut t = serializer.serialize_tuple(self.0.len())?;
        for val in self.0.iter() {
            let val = val.borrow();
            t.serialize_element(&val.view())?;
        }
        t.end()
    }
}

struct AnnotatedValue<'a, 'b, T1, T2: ?Sized> {
    layout: &'a T1,
    val: &'b T2,
}

fn invariant_violation<S: serde::Serializer>(message: String) -> S::Error {
    S::Error::custom(partial_vm_error!(UNKNOWN_INVARIANT_VIOLATION_ERROR).with_message(message))
}

impl serde::Serialize for AnnotatedValue<'_, '_, MoveTypeLayout, Value> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let val = self.val.view();
        (AnnotatedValue {
            layout: self.layout,
            val: &val,
        })
        .serialize(serializer)
    }
}

impl serde::Serialize for AnnotatedValue<'_, '_, MoveTypeLayout, ValueRef<'_>> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match (self.layout, *self.val) {
            (MoveTypeLayout::U8, ValueRef::U8(x)) => serializer.serialize_u8(x),
            (MoveTypeLayout::U16, ValueRef::U16(x)) => serializer.serialize_u16(x),
            (MoveTypeLayout::U32, ValueRef::U32(x)) => serializer.serialize_u32(x),
            (MoveTypeLayout::U64, ValueRef::U64(x)) => serializer.serialize_u64(x),
            (MoveTypeLayout::U128, ValueRef::U128(x)) => serializer.serialize_u128(*x),
            (MoveTypeLayout::U256, ValueRef::U256(x)) => x.serialize(serializer),
            (MoveTypeLayout::Bool, ValueRef::Bool(x)) => serializer.serialize_bool(x),
            (MoveTypeLayout::Address, ValueRef::Address(x)) => x.serialize(serializer),

            (MoveTypeLayout::Struct(struct_layout), ValueRef::Struct(struct_)) => {
                (AnnotatedValue {
                    layout: struct_layout.as_ref(),
                    val: &struct_.0,
                })
                .serialize(serializer)
            }

            (MoveTypeLayout::Enum(enum_layout), ValueRef::Variant(entry)) => (AnnotatedValue {
                layout: enum_layout.as_ref(),
                val: entry,
            })
            .serialize(serializer),

            (MoveTypeLayout::Vector(layout), ValueRef::PrimVec(prim_vec)) => {
                let layout = layout.as_ref();
                match (layout, prim_vec) {
                    (MoveTypeLayout::U8, PrimVecRef::VecU8(r)) => {
                        r.as_slice().serialize(serializer)
                    }
                    (MoveTypeLayout::U16, PrimVecRef::VecU16(r)) => {
                        r.as_slice().serialize(serializer)
                    }
                    (MoveTypeLayout::U32, PrimVecRef::VecU32(r)) => {
                        r.as_slice().serialize(serializer)
                    }
                    (MoveTypeLayout::U64, PrimVecRef::VecU64(r)) => {
                        r.as_slice().serialize(serializer)
                    }
                    (MoveTypeLayout::U128, PrimVecRef::VecU128(r)) => {
                        r.as_slice().serialize(serializer)
                    }
                    (MoveTypeLayout::U256, PrimVecRef::VecU256(r)) => {
                        r.as_slice().serialize(serializer)
                    }
                    (MoveTypeLayout::Bool, PrimVecRef::VecBool(r)) => {
                        r.as_slice().serialize(serializer)
                    }
                    (MoveTypeLayout::Address, PrimVecRef::VecAddress(r)) => {
                        r.as_slice().serialize(serializer)
                    }
                    (layout, container) => Err(invariant_violation::<S>(format!(
                        "cannot serialize container {:?} as {:?}",
                        container, layout
                    ))),
                }
            }
            (MoveTypeLayout::Vector(layout), ValueRef::Vec(v)) => {
                let layout = layout.as_ref();
                let mut t = serializer.serialize_seq(Some(v.len()))?;
                for val in v.iter() {
                    let val = val.borrow();
                    let val = val.view();
                    t.serialize_element(&AnnotatedValue { layout, val: &val })?;
                }
                t.end()
            }

            (MoveTypeLayout::Signer, ValueRef::Struct(struct_)) => {
                if struct_.len() != 1 {
                    return Err(invariant_violation::<S>(format!(
                        "cannot serialize container as a signer -- expected 1 field got {}",
                        struct_.len()
                    )));
                }
                let val = struct_
                    .safe_get(0)
                    .map_err(|e| invariant_violation::<S>(e.to_string()))?
                    .borrow();
                let val = val.view();
                (AnnotatedValue {
                    layout: &MoveTypeLayout::Address,
                    val: &val,
                })
                .serialize(serializer)
            }

            (ty, val) => Err(invariant_violation::<S>(format!(
                "cannot serialize value {:?} as {:?}",
                val, ty
            ))),
        }
    }
}

impl serde::Serialize for AnnotatedValue<'_, '_, MoveStructLayout, FixedSizeVec> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let values = &self.val;
        let fields = self.layout.fields();
        if fields.len() != values.len() {
            return Err(invariant_violation::<S>(format!(
                "cannot serialize struct value {:?} as {:?} -- number of fields mismatch",
                self.val, self.layout
            )));
        }
        let mut t = serializer.serialize_tuple(values.len())?;
        for (field_layout, val) in fields.iter().zip(values.iter()) {
            let val = val.borrow();
            let val = val.view();
            t.serialize_element(&AnnotatedValue {
                layout: field_layout,
                val: &val,
            })?;
        }
        t.end()
    }
}

impl serde::Serialize for AnnotatedValue<'_, '_, MoveEnumLayout, Variant> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (tag, values) = self.val.as_ref();
        let tag = if tag as u64 > VARIANT_TAG_MAX_VALUE {
            return Err(serde::ser::Error::custom(format!(
                "Variant tag {} is greater than the maximum allowed value of {}",
                tag, VARIANT_TAG_MAX_VALUE
            )));
        } else {
            checked_as!(tag, u8).map_err(|e| {
                serde::ser::Error::custom(format!(
                    "Variant tag {} cannot be safely cast to u8: {:?}",
                    tag, e
                ))
            })?
        };

        let fields = &self
            .layout
            .0
            .safe_get(tag as usize)
            .map_err(|e| invariant_violation::<S>(e.to_string()))?;
        if fields.len() != values.len() {
            return Err(invariant_violation::<S>(format!(
                "cannot serialize variant value {:?} as {:?} -- number of fields mismatch",
                self.val, self.layout
            )));
        }

        let mut t = serializer.serialize_tuple(2)?;
        t.serialize_element(&tag)?;

        t.serialize_element(&AnnotatedValue {
            layout: &VariantFields(fields),
            val: values,
        })?;

        t.end()
    }
}

struct VariantFields<'a>(&'a [MoveTypeLayout]);

impl<'a> serde::Serialize for AnnotatedValue<'a, '_, VariantFields<'a>, [MemBox<Value>]> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let values = self.val;
        let types = self.layout.0;
        if types.len() != values.len() {
            return Err(invariant_violation::<S>(format!(
                "cannot serialize variant value {:?} as {:?} -- number of fields mismatch",
                self.val, self.layout.0
            )));
        }
        let mut t = serializer.serialize_tuple(values.len())?;
        for (field_layout, val) in types.iter().zip(values.iter()) {
            let val = val.borrow();
            let val = val.view();
            t.serialize_element(&AnnotatedValue {
                layout: field_layout,
                val: &val,
            })?;
        }
        t.end()
    }
}

#[derive(Clone)]
struct SeedWrapper<L> {
    layout: L,
}

impl<'d> serde::de::DeserializeSeed<'d> for SeedWrapper<&MoveTypeLayout> {
    type Value = Value;

    fn deserialize<D: serde::de::Deserializer<'d>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        use MoveTypeLayout as L;
        use PrimVec as PV;
        use Value as V;

        match self.layout {
            L::Bool => bool::deserialize(deserializer).map(Value::bool),
            L::U8 => u8::deserialize(deserializer).map(Value::u8),
            L::U16 => u16::deserialize(deserializer).map(Value::u16),
            L::U32 => u32::deserialize(deserializer).map(Value::u32),
            L::U64 => u64::deserialize(deserializer).map(Value::u64),
            L::U128 => u128::deserialize(deserializer).map(Value::u128),
            L::U256 => u256::U256::deserialize(deserializer).map(Value::u256),
            L::Address => AccountAddress::deserialize(deserializer).map(Value::address),
            L::Signer => AccountAddress::deserialize(deserializer).map(Value::signer),

            L::Struct(struct_layout) => Ok(SeedWrapper {
                layout: struct_layout.as_ref(),
            }
            .deserialize(deserializer)?),

            L::Enum(enum_layout) => Ok(SeedWrapper {
                layout: enum_layout.as_ref(),
            }
            .deserialize(deserializer)?),

            L::Vector(layout) => {
                let value = match layout.as_ref() {
                    L::U8 => V::PrimVec(PV::VecU8(ThinVec::from_vec(Vec::deserialize(
                        deserializer,
                    )?))),
                    L::U16 => V::PrimVec(PV::VecU16(ThinVec::from_vec(Vec::deserialize(
                        deserializer,
                    )?))),
                    L::U32 => V::PrimVec(PV::VecU32(ThinVec::from_vec(Vec::deserialize(
                        deserializer,
                    )?))),
                    L::U64 => V::PrimVec(PV::VecU64(ThinVec::from_vec(Vec::deserialize(
                        deserializer,
                    )?))),
                    L::U128 => V::PrimVec(PV::VecU128(ThinVec::from_vec(Vec::deserialize(
                        deserializer,
                    )?))),
                    L::U256 => V::PrimVec(PV::VecU256(ThinVec::from_vec(Vec::deserialize(
                        deserializer,
                    )?))),
                    L::Bool => V::PrimVec(PV::VecBool(ThinVec::from_vec(Vec::deserialize(
                        deserializer,
                    )?))),
                    L::Address => V::PrimVec(PV::VecAddress(ThinVec::from_vec(Vec::deserialize(
                        deserializer,
                    )?))),
                    layout => {
                        // TODO: Box this as part of deserialization to avoid the second iteration?
                        let v = deserializer
                            .deserialize_seq(VectorElementVisitor(SeedWrapper { layout }))?
                            .into_iter()
                            .map(MemBox::new)
                            .collect();
                        Value::Vec(v)
                    }
                };
                Ok(value)
            }
        }
    }
}

impl<'d> serde::de::DeserializeSeed<'d> for SeedWrapper<&MoveStructLayout> {
    type Value = Value;

    fn deserialize<D: serde::de::Deserializer<'d>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        let fields = deserializer
            .deserialize_tuple(self.layout.0.len(), StructFieldVisitor(&self.layout.0))?;
        Ok(Value::make_struct(fields))
    }
}

impl<'d> serde::de::DeserializeSeed<'d> for SeedWrapper<&MoveEnumLayout> {
    type Value = Value;

    fn deserialize<D: serde::de::Deserializer<'d>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        let variant = deserializer.deserialize_tuple(2, EnumFieldVisitor(&self.layout.0))?;
        Ok(Value::Variant(variant))
    }
}

struct VectorElementVisitor<'a>(SeedWrapper<&'a MoveTypeLayout>);

impl<'d> serde::de::Visitor<'d> for VectorElementVisitor<'_> {
    type Value = Vec<Value>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Vector")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'d>,
    {
        let mut vals = Vec::new();
        while let Some(elem) = seq.next_element_seed(self.0.clone())? {
            vals.push(elem)
        }
        Ok(vals)
    }
}

struct StructFieldVisitor<'a>(&'a [MoveTypeLayout]);

impl<'d> serde::de::Visitor<'d> for StructFieldVisitor<'_> {
    type Value = Vec<Value>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Struct")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'d>,
    {
        let mut val = Vec::new();
        for (i, field_layout) in self.0.iter().enumerate() {
            if let Some(elem) = seq.next_element_seed(SeedWrapper {
                layout: field_layout,
            })? {
                val.push(elem)
            } else {
                return Err(A::Error::invalid_length(i, &self));
            }
        }
        Ok(val)
    }
}

struct EnumFieldVisitor<'a>(&'a Vec<Vec<MoveTypeLayout>>);

impl<'d> serde::de::Visitor<'d> for EnumFieldVisitor<'_> {
    type Value = Variant;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Enum")
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: serde::de::SeqAccess<'d>,
    {
        let tag = match seq.next_element_seed(&MoveTypeLayout::U8)? {
            Some(RuntimeValue::U8(tag)) if tag as u64 <= VARIANT_TAG_MAX_VALUE => tag as u16,
            Some(RuntimeValue::U8(tag)) => {
                return Err(A::Error::invalid_length(tag as usize, &self));
            }
            Some(val) => {
                return Err(A::Error::invalid_type(
                    serde::de::Unexpected::Other(&format!("{val:?}")),
                    &self,
                ));
            }
            None => return Err(A::Error::invalid_length(0, &self)),
        };

        let Some(variant_layout) = self.0.get(tag as usize) else {
            return Err(A::Error::invalid_length(tag as usize, &self));
        };

        let Some(fields) = seq.next_element_seed(&MoveRuntimeVariantFieldLayout(variant_layout))?
        else {
            return Err(A::Error::invalid_length(1, &self));
        };

        Ok(Variant::pack(tag, fields))
    }
}

struct MoveRuntimeVariantFieldLayout<'a>(&'a Vec<MoveTypeLayout>);

impl<'d> serde::de::DeserializeSeed<'d> for &MoveRuntimeVariantFieldLayout<'_> {
    type Value = Vec<Value>;

    fn deserialize<D: serde::de::Deserializer<'d>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_tuple(self.0.len(), StructFieldVisitor(self.0))
    }
}

// -------------------------------------------------------------------------------------------------
// Constants
// -------------------------------------------------------------------------------------------------

// Constant data is deserialized into a runtime value. Only the subset of layouts allowed by the
// bytecode constant format can be reconstructed here.

impl Value {
    fn constant_sig_token_to_layout(constant_signature: &SignatureToken) -> Option<MoveTypeLayout> {
        use MoveTypeLayout as L;
        use SignatureToken as S;

        Some(match constant_signature {
            S::Bool => L::Bool,
            S::U8 => L::U8,
            S::U16 => L::U16,
            S::U32 => L::U32,
            S::U64 => L::U64,
            S::U128 => L::U128,
            S::U256 => L::U256,
            S::Address => L::Address,
            S::Signer => return None,
            S::Vector(inner) => L::Vector(Box::new(Self::constant_sig_token_to_layout(inner)?)),
            // Not yet supported
            S::Datatype(_) | S::DatatypeInstantiation(_) => return None,
            // Not allowed/Not meaningful
            S::TypeParameter(_) | S::Reference(_) | S::MutableReference(_) => return None,
        })
    }

    pub fn deserialize_constant(constant: &Constant) -> Option<Value> {
        let layout = Self::constant_sig_token_to_layout(&constant.type_)?;
        Value::simple_deserialize(&constant.data, &layout)
    }
}

// -------------------------------------------------------------------------------------------------
// Views and Visitors
// -------------------------------------------------------------------------------------------------
// Visitors and Views allow for walking and inspecting values, including a depth bound.

impl PrimVecRef<'_> {
    /// Visit the indexed element, using the provided visitor and depth (or 0 is no depth is
    /// provided).
    fn visit_indexed(
        self,
        ndx: usize,
        visitor: &mut impl ValueVisitor,
        depth: usize,
    ) -> PartialVMResult<()> {
        match self {
            PrimVecRef::VecU8(xs) => visitor.visit_u8(depth, *xs.safe_get(ndx)?),
            PrimVecRef::VecU16(xs) => visitor.visit_u16(depth, *xs.safe_get(ndx)?),
            PrimVecRef::VecU32(xs) => visitor.visit_u32(depth, *xs.safe_get(ndx)?),
            PrimVecRef::VecU64(xs) => visitor.visit_u64(depth, *xs.safe_get(ndx)?),
            PrimVecRef::VecU128(xs) => visitor.visit_u128(depth, *xs.safe_get(ndx)?),
            PrimVecRef::VecU256(xs) => visitor.visit_u256(depth, *xs.safe_get(ndx)?),
            PrimVecRef::VecBool(xs) => visitor.visit_bool(depth, *xs.safe_get(ndx)?),
            PrimVecRef::VecAddress(xs) => visitor.visit_address(depth, *xs.safe_get(ndx)?),
        }
    }
}

impl ReferenceRef<'_> {
    fn visit_impl(self, visitor: &mut impl ValueVisitor, depth: usize) -> PartialVMResult<()> {
        if visitor.visit_ref(depth)? {
            match self {
                ReferenceRef::Value(mem_box) => {
                    mem_box.try_borrow()?.view().visit_impl(visitor, depth)?
                }
                ReferenceRef::Indexed(entry) => {
                    let (vec, ndx) = entry;
                    let vec = vec.try_borrow()?;
                    vec.prim_vec_ref()?
                        .visit_indexed(*ndx, visitor, depth.safe_add(1)?)?
                }
            }
        }
        Ok(())
    }
}

impl Reference {
    fn visit_impl(&self, visitor: &mut impl ValueVisitor, depth: usize) -> PartialVMResult<()> {
        self.as_ref().visit_impl(visitor, depth)
    }
}

impl ValueRef<'_> {
    fn visit_impl(self, visitor: &mut impl ValueVisitor, depth: usize) -> PartialVMResult<()> {
        match self {
            ValueRef::Invalid => Err(partial_vm_error!(
                UNKNOWN_INVARIANT_VIOLATION_ERROR,
                "cannot visit invalid value"
            )),
            ValueRef::U8(val) => visitor.visit_u8(depth, val),
            ValueRef::U16(val) => visitor.visit_u16(depth, val),
            ValueRef::U32(val) => visitor.visit_u32(depth, val),
            ValueRef::U64(val) => visitor.visit_u64(depth, val),
            ValueRef::U128(val) => visitor.visit_u128(depth, *val),
            ValueRef::U256(val) => visitor.visit_u256(depth, *val),
            ValueRef::Bool(val) => visitor.visit_bool(depth, val),
            ValueRef::Address(val) => visitor.visit_address(depth, *val),
            ValueRef::DirectReference(r) => ReferenceRef::Value(r).visit_impl(visitor, depth),
            ValueRef::IndexedReference(r) => ReferenceRef::Indexed(r).visit_impl(visitor, depth),
            ValueRef::Vec(items) => {
                if visitor.visit_vec(depth, items.len())? {
                    for item in items.iter() {
                        item.try_borrow()?
                            .view()
                            .visit_impl(visitor, depth.safe_add(1)?)?;
                    }
                }
                Ok(())
            }
            ValueRef::PrimVec(prim_vec) => match prim_vec {
                PrimVecRef::VecU8(r) => visitor.visit_vec_u8(depth, r.as_slice()),
                PrimVecRef::VecU16(r) => visitor.visit_vec_u16(depth, r.as_slice()),
                PrimVecRef::VecU32(r) => visitor.visit_vec_u32(depth, r.as_slice()),
                PrimVecRef::VecU64(r) => visitor.visit_vec_u64(depth, r.as_slice()),
                PrimVecRef::VecU128(r) => visitor.visit_vec_u128(depth, r.as_slice()),
                PrimVecRef::VecU256(r) => visitor.visit_vec_u256(depth, r.as_slice()),
                PrimVecRef::VecBool(r) => visitor.visit_vec_bool(depth, r.as_slice()),
                PrimVecRef::VecAddress(r) => visitor.visit_vec_address(depth, r.as_slice()),
            },
            ValueRef::Struct(struct_) => {
                if visitor.visit_struct(depth, struct_.len())? {
                    for item in struct_.iter() {
                        item.try_borrow()?
                            .view()
                            .visit_impl(visitor, depth.safe_add(1)?)?;
                    }
                }
                Ok(())
            }
            ValueRef::Variant(entry) => {
                let (_tag, fields) = entry.as_ref();
                if visitor.visit_struct(depth, fields.len())? {
                    for item in fields.iter() {
                        item.try_borrow()?
                            .view()
                            .visit_impl(visitor, depth.safe_add(1)?)?;
                    }
                }
                Ok(())
            }
        }
    }
}

impl Value {
    fn visit_impl(&self, visitor: &mut impl ValueVisitor, depth: usize) -> PartialVMResult<()> {
        self.view().visit_impl(visitor, depth)
    }
}

impl ValueView for Value {
    fn visit(&self, visitor: &mut impl ValueVisitor) -> PartialVMResult<()> {
        self.visit_impl(visitor, 0)
    }
}

impl ValueView for MemBox<Value> {
    fn visit(&self, visitor: &mut impl ValueVisitor) -> PartialVMResult<()> {
        self.try_borrow()?.view().visit_impl(visitor, 0)
    }
}

impl ValueView for Struct {
    fn visit(&self, visitor: &mut impl ValueVisitor) -> PartialVMResult<()> {
        if visitor.visit_struct(0, self.0.len())? {
            for val in self.0.iter() {
                val.try_borrow()?.view().visit_impl(visitor, 1)?;
            }
        }
        Ok(())
    }
}

impl ValueView for Vector {
    fn visit(&self, visitor: &mut impl ValueVisitor) -> PartialVMResult<()> {
        self.0.visit_impl(visitor, 0)
    }
}

impl ValueView for IntegerValue {
    fn visit(&self, visitor: &mut impl ValueVisitor) -> PartialVMResult<()> {
        use IntegerValue::*;

        match self {
            U8(val) => visitor.visit_u8(0, *val),
            U16(val) => visitor.visit_u16(0, *val),
            U32(val) => visitor.visit_u32(0, *val),
            U64(val) => visitor.visit_u64(0, *val),
            U128(val) => visitor.visit_u128(0, *val),
            U256(val) => visitor.visit_u256(0, *val),
        }
    }
}

impl ValueView for Reference {
    fn visit(&self, visitor: &mut impl ValueVisitor) -> PartialVMResult<()> {
        self.visit_impl(visitor, 0)
    }
}

macro_rules! impl_container_ref_views {
    ($($type_name:ty),+) => {
        $(
            impl ValueView for $type_name {
                fn visit(&self, visitor: &mut impl ValueVisitor) -> PartialVMResult<()> {
                    self.0.try_borrow()?.view().visit_impl(visitor, 0)
                }
            }
        )+
    };
}

impl_container_ref_views!(VectorRef, StructRef, SignerRef, VariantRef);

impl Struct {
    #[allow(clippy::needless_lifetimes)]
    pub fn field_views<'a>(&'a self) -> impl ExactSizeIterator<Item = impl ValueView + 'a> {
        self.0.iter()
    }
}

impl Variant {
    #[allow(clippy::needless_lifetimes)]
    pub fn field_views<'a>(&'a self) -> impl ExactSizeIterator<Item = impl ValueView + 'a> {
        self.iter()
    }
}

impl Vector {
    pub fn elem_len(&self) -> PartialVMResult<usize> {
        Ok(self.0.vector_ref()?.len())
    }

    #[allow(clippy::needless_lifetimes)]
    pub fn elem_views<'a>(
        &'a self,
    ) -> PartialVMResult<impl ExactSizeIterator<Item = impl ValueView + 'a>> {
        struct ElemView<'b> {
            container: &'b Value,
            ndx: usize,
        }

        impl ValueView for ElemView<'_> {
            fn visit(&self, visitor: &mut impl ValueVisitor) -> PartialVMResult<()> {
                match self.container.view() {
                    ValueRef::Vec(v) => v.safe_get(self.ndx)?.visit(visitor),
                    ValueRef::PrimVec(v) => v.visit_indexed(self.ndx, visitor, 0),
                    _ => Err(partial_vm_error!(
                        UNREACHABLE,
                        "Expected a vector value for elem view, got {:?}",
                        self.container
                    )),
                }
            }
        }

        let container = self.0.vector_ref()?;
        let len = container.len();
        Ok((0..len).map(move |ndx| ElemView {
            container: &self.0,
            ndx,
        }))
    }
}

impl Reference {
    #[allow(clippy::needless_lifetimes)]
    pub fn value_view<'a>(&'a self) -> impl ValueView + 'a {
        struct ValueBehindRef<'b>(ReferenceRef<'b>);

        /// Returns a value behind a reference. Visiting it visits the underlying value.
        impl ValueView for ValueBehindRef<'_> {
            fn visit(&self, visitor: &mut impl ValueVisitor) -> PartialVMResult<()> {
                match self.0 {
                    ReferenceRef::Value(mem_box) => {
                        mem_box.try_borrow()?.view().visit_impl(visitor, 0)
                    }
                    ReferenceRef::Indexed(entry) => {
                        let (vec, ndx) = entry;
                        let vec = vec.try_borrow()?;
                        let ValueRef::PrimVec(prim_vec) = vec.view() else {
                            return Err(partial_vm_error!(
                                UNREACHABLE,
                                "Expected prim vec for indexed reference, got {:?}",
                                vec
                            ));
                        };
                        prim_vec.visit_indexed(*ndx, visitor, 0)
                    }
                }
            }
        }

        ValueBehindRef(self.as_ref())
    }
}

impl GlobalValue {
    #[allow(clippy::needless_lifetimes)]
    pub fn view<'a>(&'a self) -> Option<impl ValueView + 'a> {
        use GlobalValueImpl as G;

        struct Wrapper<'b>(&'b MemBox<Value>);

        impl ValueView for Wrapper<'_> {
            fn visit(&self, visitor: &mut impl ValueVisitor) -> PartialVMResult<()> {
                let borrowed = self.0.try_borrow()?;
                let ValueRef::Struct(struct_) = borrowed.view() else {
                    return Err(partial_vm_error!(
                        UNREACHABLE,
                        "Expected a struct value for global value, got {:?}",
                        borrowed
                    ));
                };
                if visitor.visit_struct(0, struct_.len())? {
                    for val in struct_.iter() {
                        val.try_borrow()?.view().visit_impl(visitor, 1)?;
                    }
                }
                Ok(())
            }
        }

        match &self.0 {
            G::Empty => None,
            G::Filled(container) => Some(Wrapper(container)),
        }
    }
}

use move_core_types::runtime_value::{
    MoveStruct as RuntimeStruct, MoveValue as RuntimeValue, MoveVariant as RuntimeVariant,
};

impl Value {
    pub fn as_move_value(&self, layout: &MoveTypeLayout) -> PartialVMResult<RuntimeValue> {
        self.view().as_move_value(layout)
    }
}

impl ValueRef<'_> {
    fn as_move_value(self, layout: &MoveTypeLayout) -> PartialVMResult<RuntimeValue> {
        use MoveTypeLayout as L;
        use PrimVecRef as PV;

        Ok(match (layout, self) {
            (L::U8, ValueRef::U8(x)) => RuntimeValue::U8(x),
            (L::U16, ValueRef::U16(x)) => RuntimeValue::U16(x),
            (L::U32, ValueRef::U32(x)) => RuntimeValue::U32(x),
            (L::U64, ValueRef::U64(x)) => RuntimeValue::U64(x),
            (L::U128, ValueRef::U128(x)) => RuntimeValue::U128(*x),
            (L::U256, ValueRef::U256(x)) => RuntimeValue::U256(*x),
            (L::Bool, ValueRef::Bool(x)) => RuntimeValue::Bool(x),
            (L::Address, ValueRef::Address(x)) => RuntimeValue::Address(*x),

            // Enum variant case with the tag stored separately from the fields.
            (L::Enum(enum_layout), ValueRef::Variant(entry)) => {
                let MoveEnumLayout(variants) = &**enum_layout;
                let (tag, values) = entry.as_ref();
                let field_layouts = variants.safe_get(tag as usize)?;
                let mut fields = vec![];
                for (v, field_layout) in values.iter().zip(field_layouts) {
                    fields.push(v.try_borrow()?.view().as_move_value(field_layout)?);
                }
                RuntimeValue::Variant(RuntimeVariant { tag, fields })
            }

            // Struct case with direct access to fixed-size fields.
            (L::Struct(struct_layout), ValueRef::Struct(values)) => {
                let mut fields = vec![];
                for (v, field_layout) in values.iter().zip(struct_layout.fields().iter()) {
                    fields.push(v.try_borrow()?.view().as_move_value(field_layout)?);
                }
                RuntimeValue::Struct(RuntimeStruct::new(fields))
            }

            // Vector case with handling different container types.
            (L::Vector(inner_layout), ValueRef::Vec(values)) => RuntimeValue::Vector(
                values
                    .iter()
                    .map(|v| v.try_borrow()?.view().as_move_value(inner_layout.as_ref()))
                    .collect::<PartialVMResult<_>>()?,
            ),
            (L::Vector(inner_layout), ValueRef::PrimVec(values)) => {
                use RuntimeValue as MV;
                macro_rules! make_vec {
                    ($xs:expr, $ctor:ident) => {
                        MV::Vector($xs.iter().map(|x| MV::$ctor(*x)).collect())
                    };
                }
                match (inner_layout.as_ref(), values) {
                    (L::U8, PV::VecU8(xs)) => make_vec!(xs, U8),
                    (L::U16, PV::VecU16(xs)) => make_vec!(xs, U16),
                    (L::U32, PV::VecU32(xs)) => make_vec!(xs, U32),
                    (L::U64, PV::VecU64(xs)) => make_vec!(xs, U64),
                    (L::U128, PV::VecU128(xs)) => make_vec!(xs, U128),
                    (L::U256, PV::VecU256(xs)) => make_vec!(xs, U256),
                    (L::Bool, PV::VecBool(xs)) => make_vec!(xs, Bool),
                    (L::Address, PV::VecAddress(xs)) => make_vec!(xs, Address),
                    (
                        ty @ (L::Bool
                        | L::U8
                        | L::U64
                        | L::U128
                        | L::Address
                        | L::U16
                        | L::U32
                        | L::U256),
                        vec,
                    ) => {
                        return Err(partial_vm_error!(
                            UNREACHABLE,
                            "Mismatched type {:?} for primitive vector {:?}",
                            ty,
                            vec
                        ));
                    }
                    (L::Signer | L::Vector(_) | L::Struct(_) | L::Enum(_), _) => {
                        return Err(partial_vm_error!(
                            UNREACHABLE,
                            "Expected a primitive type for the primitive vector, got {:?}",
                            inner_layout.as_ref()
                        ));
                    }
                }
            }

            // Signer case checks both the one-field representation and its address payload.
            (L::Signer, ValueRef::Struct(values)) => {
                if values.len() != 1 {
                    return Err(partial_vm_error!(
                        UNREACHABLE,
                        "Unexpected signer layout: {:?}",
                        values
                    ));
                }
                let value = values.safe_get(0)?.try_borrow()?;
                match value.view() {
                    ValueRef::Address(a) => RuntimeValue::Signer(*a),
                    v => {
                        return Err(partial_vm_error!(
                            UNREACHABLE,
                            "Unexpected non-address while converting signer: {:?}",
                            v
                        ));
                    }
                }
            }

            (layout, ValueRef::DirectReference(reference)) => {
                ReferenceRef::Value(reference).as_move_value(layout)?
            }
            (layout, ValueRef::IndexedReference(reference)) => {
                ReferenceRef::Indexed(reference).as_move_value(layout)?
            }
            (layout, val) => {
                return Err(partial_vm_error!(
                    UNREACHABLE,
                    "Cannot convert value {:?} as {:?}",
                    val,
                    layout
                ));
            }
        })
    }
}

use move_core_types::annotated_value::{
    MoveEnumLayout as AnnEnumLayout, MoveStruct as AnnStruct, MoveTypeLayout as AnnTypeLayout,
    MoveValue as AnnValue, MoveVariant as AnnVariant,
};

impl Value {
    /// Converts the value to an annotated move value. This is only needed for tracing and care
    /// should be taken when using this function as it can possibly inflate the size of the value.
    pub fn as_annotated_move_value(&self, layout: &AnnTypeLayout) -> Option<AnnValue> {
        self.view().as_annotated_move_value(layout)
    }
}

impl ValueRef<'_> {
    fn as_annotated_move_value(self, layout: &AnnTypeLayout) -> Option<AnnValue> {
        use AnnTypeLayout as L;
        use AnnValue as AV;
        match (layout, self) {
            (L::U8, ValueRef::U8(x)) => Some(AnnValue::U8(x)),
            (L::U16, ValueRef::U16(x)) => Some(AnnValue::U16(x)),
            (L::U32, ValueRef::U32(x)) => Some(AnnValue::U32(x)),
            (L::U64, ValueRef::U64(x)) => Some(AnnValue::U64(x)),
            (L::U128, ValueRef::U128(x)) => Some(AnnValue::U128(*x)),
            (L::U256, ValueRef::U256(x)) => Some(AnnValue::U256(*x)),
            (L::Bool, ValueRef::Bool(x)) => Some(AnnValue::Bool(x)),
            (L::Address, ValueRef::Address(x)) => Some(AnnValue::Address(*x)),
            (L::Enum(e_layout), ValueRef::Variant(var_box)) => {
                let AnnEnumLayout { type_, variants } = e_layout.as_ref();
                let (tag, values) = var_box.as_ref();
                let ((name, _), field_layouts) = variants.iter().find(|((_, t), _)| *t == tag)?;
                let mut fields = vec![];
                for (v, field_layout) in values.iter().zip(field_layouts) {
                    fields.push((
                        field_layout.name.clone(),
                        v.borrow()
                            .view()
                            .as_annotated_move_value(&field_layout.layout)?,
                    ));
                }
                Some(AV::Variant(AnnVariant {
                    tag,
                    fields,
                    type_: type_.clone(),
                    variant_name: name.clone(),
                }))
            }
            (L::Struct(struct_layout), ValueRef::Struct(values)) => {
                let mut fields = vec![];
                for (v, field_layout) in values.iter().zip(struct_layout.fields.iter()) {
                    fields.push((
                        field_layout.name.clone(),
                        v.borrow()
                            .view()
                            .as_annotated_move_value(&field_layout.layout)?,
                    ));
                }
                Some(AV::Struct(AnnStruct::new(
                    struct_layout.type_.clone(),
                    fields,
                )))
            }
            (L::Vector(inner_layout), ValueRef::Vec(vec)) => {
                let result: Option<Vec<_>> = vec
                    .iter()
                    .map(|mb| mb.borrow().view().as_annotated_move_value(inner_layout))
                    .collect();
                Some(AV::Vector(result?))
            }
            (L::Vector(inner_layout), ValueRef::PrimVec(values)) => {
                macro_rules! make_vec {
                    ($xs:expr, $ctor:ident) => {
                        Some(AV::Vector($xs.iter().map(|x| AV::$ctor(*x)).collect()))
                    };
                }
                match (inner_layout.as_ref(), values) {
                    (L::U8, PrimVecRef::VecU8(xs)) => make_vec!(xs, U8),
                    (L::U16, PrimVecRef::VecU16(xs)) => make_vec!(xs, U16),
                    (L::U32, PrimVecRef::VecU32(xs)) => make_vec!(xs, U32),
                    (L::U64, PrimVecRef::VecU64(xs)) => make_vec!(xs, U64),
                    (L::U128, PrimVecRef::VecU128(xs)) => make_vec!(xs, U128),
                    (L::U256, PrimVecRef::VecU256(xs)) => make_vec!(xs, U256),
                    (L::Bool, PrimVecRef::VecBool(xs)) => make_vec!(xs, Bool),
                    (L::Address, PrimVecRef::VecAddress(xs)) => make_vec!(xs, Address),
                    (_, _) => None,
                }
            }
            (L::Signer, ValueRef::Struct(values)) => {
                if values.len() != 1 {
                    return None;
                }
                match values.as_slice().safe_get(0).ok()?.borrow().view() {
                    ValueRef::Address(a) => Some(AV::Signer(*a)),
                    _ => None,
                }
            }
            (layout, ValueRef::DirectReference(reference)) => {
                ReferenceRef::Value(reference).as_annotated_move_value(layout)
            }
            (layout, ValueRef::IndexedReference(reference)) => {
                ReferenceRef::Indexed(reference).as_annotated_move_value(layout)
            }
            (_, _) => None,
        }
    }
}

impl Reference {
    /// Materializes the referent using its layout, not the parent vector's layout.
    pub fn as_annotated_move_value(&self, layout: &AnnTypeLayout) -> Option<AnnValue> {
        self.as_ref().as_annotated_move_value(layout)
    }
}

impl ReferenceRef<'_> {
    fn as_move_value(self, layout: &MoveTypeLayout) -> PartialVMResult<RuntimeValue> {
        match self {
            Self::Value(cell) => cell.try_borrow()?.view().as_move_value(layout),
            Self::Indexed((parent, index)) => {
                let parent = parent.try_borrow()?;
                parent
                    .prim_vec_ref()?
                    .value_at(*index)
                    .ok_or_else(|| partial_vm_error!(INDEX_OUT_OF_BOUNDS))?
                    .as_move_value(layout)
            }
        }
    }

    fn as_annotated_move_value(self, layout: &AnnTypeLayout) -> Option<AnnValue> {
        match self {
            Self::Value(cell) => cell.borrow().view().as_annotated_move_value(layout),
            Self::Indexed((parent, index)) => {
                let parent = parent.borrow();
                match parent.view() {
                    ValueRef::Vec(vec) => vec
                        .get(*index)?
                        .borrow()
                        .view()
                        .as_annotated_move_value(layout),
                    ValueRef::PrimVec(vec) => vec.value_at(*index)?.as_annotated_move_value(layout),
                    _ => None,
                }
            }
        }
    }
}

// -----------------------------------------------
// UNSAFE reference views

impl StoredValue {
    /// [SAFETY] The tag must describe the payload, whose allocations must remain shared-borrowed for the returned view's lifetime.
    #[allow(unsafe_code)]
    unsafe fn view_parts(kind: ValueKind, payload: &Payload) -> ValueRef<'_> {
        // [SAFETY] The caller guarantees the active payload type and shared borrow, and wrappers are pointer-sized repr(transparent) types.
        unsafe {
            let bits = || payload.bits;
            let pointer = || payload.pointer;
            match kind {
                ValueKind::Invalid => ValueRef::Invalid,
                ValueKind::U8 => {
                    ValueRef::U8(u8::try_from(bits()).unwrap_or_else(|_| std::process::abort()))
                }
                ValueKind::U16 => {
                    ValueRef::U16(u16::try_from(bits()).unwrap_or_else(|_| std::process::abort()))
                }
                ValueKind::U32 => {
                    ValueRef::U32(u32::try_from(bits()).unwrap_or_else(|_| std::process::abort()))
                }
                ValueKind::U64 => ValueRef::U64(bits()),
                ValueKind::U128 => ValueRef::U128(pointer().cast().as_ref()),
                ValueKind::U256 => ValueRef::U256(pointer().cast().as_ref()),
                ValueKind::Bool => ValueRef::Bool(bits() != 0),
                ValueKind::Address => ValueRef::Address(pointer().cast().as_ref()),
                ValueKind::Vec => {
                    ValueRef::Vec(&*(payload as *const Payload).cast::<ThinVec<MemBox<Value>>>())
                }
                ValueKind::VecU8 => ValueRef::PrimVec(PrimVecRef::VecU8(
                    &*(payload as *const Payload).cast::<ThinVec<u8>>(),
                )),
                ValueKind::VecU16 => ValueRef::PrimVec(PrimVecRef::VecU16(
                    &*(payload as *const Payload).cast::<ThinVec<u16>>(),
                )),
                ValueKind::VecU32 => ValueRef::PrimVec(PrimVecRef::VecU32(
                    &*(payload as *const Payload).cast::<ThinVec<u32>>(),
                )),
                ValueKind::VecU64 => ValueRef::PrimVec(PrimVecRef::VecU64(
                    &*(payload as *const Payload).cast::<ThinVec<u64>>(),
                )),
                ValueKind::VecU128 => ValueRef::PrimVec(PrimVecRef::VecU128(
                    &*(payload as *const Payload).cast::<ThinVec<u128>>(),
                )),
                ValueKind::VecU256 => ValueRef::PrimVec(PrimVecRef::VecU256(
                    &*(payload as *const Payload).cast::<ThinVec<u256::U256>>(),
                )),
                ValueKind::VecBool => ValueRef::PrimVec(PrimVecRef::VecBool(
                    &*(payload as *const Payload).cast::<ThinVec<bool>>(),
                )),
                ValueKind::VecAddress => ValueRef::PrimVec(PrimVecRef::VecAddress(
                    &*(payload as *const Payload).cast::<ThinVec<AccountAddress>>(),
                )),
                ValueKind::Struct => {
                    ValueRef::Struct(&*(payload as *const Payload).cast::<Struct>())
                }
                ValueKind::Variant => {
                    ValueRef::Variant(&*(payload as *const Payload).cast::<Variant>())
                }
                ValueKind::DirectReference => {
                    ValueRef::DirectReference(&*(payload as *const Payload).cast::<MemBox<Value>>())
                }
                ValueKind::IndexedReference => {
                    ValueRef::IndexedReference(pointer().cast::<IndexedRef>().as_ref())
                }
            }
        }
    }

    /// [SAFETY] The tag must describe the payload, whose allocations must remain exclusively borrowed for the returned view's lifetime.
    #[allow(unsafe_code)]
    unsafe fn view_parts_mut(kind: ValueKind, payload: &mut Payload) -> ValueMut<'_> {
        // [SAFETY] The caller guarantees the active payload type and exclusive borrow, and wrappers are pointer-sized repr(transparent) types.
        unsafe {
            match kind {
                ValueKind::Invalid
                | ValueKind::U8
                | ValueKind::U16
                | ValueKind::U32
                | ValueKind::U64
                | ValueKind::U128
                | ValueKind::U256
                | ValueKind::Bool
                | ValueKind::Address
                | ValueKind::Struct
                | ValueKind::Variant
                | ValueKind::DirectReference
                | ValueKind::IndexedReference => ValueMut::Other,
                ValueKind::Vec => {
                    ValueMut::Vec(&mut *(payload as *mut Payload).cast::<ThinVec<MemBox<Value>>>())
                }
                ValueKind::VecU8 => ValueMut::PrimVec(PrimVecMut::VecU8(
                    &mut *(payload as *mut Payload).cast::<ThinVec<u8>>(),
                )),
                ValueKind::VecU16 => ValueMut::PrimVec(PrimVecMut::VecU16(
                    &mut *(payload as *mut Payload).cast::<ThinVec<u16>>(),
                )),
                ValueKind::VecU32 => ValueMut::PrimVec(PrimVecMut::VecU32(
                    &mut *(payload as *mut Payload).cast::<ThinVec<u32>>(),
                )),
                ValueKind::VecU64 => ValueMut::PrimVec(PrimVecMut::VecU64(
                    &mut *(payload as *mut Payload).cast::<ThinVec<u64>>(),
                )),
                ValueKind::VecU128 => ValueMut::PrimVec(PrimVecMut::VecU128(
                    &mut *(payload as *mut Payload).cast::<ThinVec<u128>>(),
                )),
                ValueKind::VecU256 => ValueMut::PrimVec(PrimVecMut::VecU256(
                    &mut *(payload as *mut Payload).cast::<ThinVec<u256::U256>>(),
                )),
                ValueKind::VecBool => ValueMut::PrimVec(PrimVecMut::VecBool(
                    &mut *(payload as *mut Payload).cast::<ThinVec<bool>>(),
                )),
                ValueKind::VecAddress => ValueMut::PrimVec(PrimVecMut::VecAddress(
                    &mut *(payload as *mut Payload).cast::<ThinVec<AccountAddress>>(),
                )),
            }
        }
    }
}

impl MemBoxRef<'_> {
    #[allow(unsafe_code)]
    pub(super) fn view(&self) -> ValueRef<'_> {
        let storage = self.storage();
        // [SAFETY] The guard retains the matching kind and shared payload borrow for the view's lifetime.
        unsafe { StoredValue::view_parts(storage.header.value_kind(), &*storage.payload.get()) }
    }
}

impl MemBoxRefMut<'_> {
    #[allow(unsafe_code)]
    pub(super) fn view(&self) -> ValueRef<'_> {
        let storage = self.storage();
        // [SAFETY] The guard excludes other borrowers, and the shared view cannot outlive its guard borrow.
        unsafe { StoredValue::view_parts(storage.header.value_kind(), &*storage.payload.get()) }
    }

    #[allow(unsafe_code)]
    pub(super) fn view_mut(&mut self) -> ValueMut<'_> {
        let storage = self.storage();
        // [SAFETY] The mutable guard borrow excludes overlapping views and only exposes the payload, never the header.
        unsafe {
            StoredValue::view_parts_mut(storage.header.value_kind(), &mut *storage.payload.get())
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Value Storage
// -------------------------------------------------------------------------------------------------

impl StoredValue {
    #[inline]
    fn new(value: Value) -> Self {
        fn immediate(kind: ValueKind, bits: u64) -> (ValueKind, Payload) {
            (kind, Payload { bits })
        }
        fn pointer(kind: ValueKind, pointer: NonNull<()>) -> (ValueKind, Payload) {
            (kind, Payload { pointer })
        }
        let (value_kind, payload) = match value {
            Value::Invalid => immediate(ValueKind::Invalid, 0),
            Value::U8(v) => immediate(ValueKind::U8, v.into()),
            Value::U16(v) => immediate(ValueKind::U16, v.into()),
            Value::U32(v) => immediate(ValueKind::U32, v.into()),
            Value::U64(v) => immediate(ValueKind::U64, v),
            Value::U128(v) => pointer(ValueKind::U128, NonNull::from(Box::leak(v)).cast()),
            Value::U256(v) => pointer(ValueKind::U256, NonNull::from(Box::leak(v)).cast()),
            Value::Bool(v) => immediate(ValueKind::Bool, v.into()),
            Value::Address(v) => pointer(ValueKind::Address, NonNull::from(Box::leak(v)).cast()),
            Value::Vec(v) => pointer(ValueKind::Vec, v.into_raw()),
            Value::PrimVec(PrimVec::VecU8(v)) => pointer(ValueKind::VecU8, v.into_raw()),
            Value::PrimVec(PrimVec::VecU16(v)) => pointer(ValueKind::VecU16, v.into_raw()),
            Value::PrimVec(PrimVec::VecU32(v)) => pointer(ValueKind::VecU32, v.into_raw()),
            Value::PrimVec(PrimVec::VecU64(v)) => pointer(ValueKind::VecU64, v.into_raw()),
            Value::PrimVec(PrimVec::VecU128(v)) => pointer(ValueKind::VecU128, v.into_raw()),
            Value::PrimVec(PrimVec::VecU256(v)) => pointer(ValueKind::VecU256, v.into_raw()),
            Value::PrimVec(PrimVec::VecBool(v)) => pointer(ValueKind::VecBool, v.into_raw()),
            Value::PrimVec(PrimVec::VecAddress(v)) => pointer(ValueKind::VecAddress, v.into_raw()),
            Value::Struct(v) => pointer(ValueKind::Struct, v.0.0.into_raw()),
            Value::Variant(v) => pointer(ValueKind::Variant, v.0.into_raw()),
            Value::DirectReference(v) => pointer(ValueKind::DirectReference, v.into_raw()),
            Value::IndexedReference(v) => pointer(
                ValueKind::IndexedReference,
                NonNull::from(Box::leak(v)).cast(),
            ),
        };
        Self {
            header: CellHeader::new(value_kind),
            payload: UnsafeCell::new(payload),
        }
    }
}

// -----------------------------------------------
// UNSAFE storage operations

impl StoredValue {
    /// [SAFETY] The caller must transfer one matching payload's ownership exactly once.
    #[allow(unsafe_code)]
    unsafe fn decode(kind: ValueKind, payload: Payload) -> Value {
        // [SAFETY] The typed kind identifies the initialized payload whose ownership transfers to the matching Rust variant.
        unsafe {
            let bits = || payload.bits;
            let pointer = || payload.pointer;
            match kind {
                ValueKind::Invalid => Value::Invalid,
                ValueKind::U8 => {
                    Value::U8(u8::try_from(bits()).unwrap_or_else(|_| std::process::abort()))
                }
                ValueKind::U16 => {
                    Value::U16(u16::try_from(bits()).unwrap_or_else(|_| std::process::abort()))
                }
                ValueKind::U32 => {
                    Value::U32(u32::try_from(bits()).unwrap_or_else(|_| std::process::abort()))
                }
                ValueKind::U64 => Value::U64(bits()),
                ValueKind::U128 => Value::U128(Box::from_raw(pointer().cast().as_ptr())),
                ValueKind::U256 => Value::U256(Box::from_raw(pointer().cast().as_ptr())),
                ValueKind::Bool => Value::Bool(bits() != 0),
                ValueKind::Address => Value::Address(Box::from_raw(pointer().cast().as_ptr())),
                ValueKind::Vec => Value::Vec(ThinVec::from_raw(pointer())),
                ValueKind::VecU8 => Value::PrimVec(PrimVec::VecU8(ThinVec::from_raw(pointer()))),
                ValueKind::VecU16 => Value::PrimVec(PrimVec::VecU16(ThinVec::from_raw(pointer()))),
                ValueKind::VecU32 => Value::PrimVec(PrimVec::VecU32(ThinVec::from_raw(pointer()))),
                ValueKind::VecU64 => Value::PrimVec(PrimVec::VecU64(ThinVec::from_raw(pointer()))),
                ValueKind::VecU128 => {
                    Value::PrimVec(PrimVec::VecU128(ThinVec::from_raw(pointer())))
                }
                ValueKind::VecU256 => {
                    Value::PrimVec(PrimVec::VecU256(ThinVec::from_raw(pointer())))
                }
                ValueKind::VecBool => {
                    Value::PrimVec(PrimVec::VecBool(ThinVec::from_raw(pointer())))
                }
                ValueKind::VecAddress => {
                    Value::PrimVec(PrimVec::VecAddress(ThinVec::from_raw(pointer())))
                }
                ValueKind::Struct => {
                    Value::Struct(Struct(FixedSizeVec(ThinSlice::from_raw(pointer()))))
                }
                ValueKind::Variant => Value::Variant(Variant(TaggedThinSlice::from_raw(pointer()))),
                ValueKind::DirectReference => Value::DirectReference(MemBox::from_raw(pointer())),
                ValueKind::IndexedReference => {
                    Value::IndexedReference(Box::from_raw(pointer().cast().as_ptr()))
                }
            }
        }
    }

    /// [SAFETY] The caller must hold the storage's exclusive borrow without outstanding payload views.
    #[allow(unsafe_code)]
    unsafe fn replace_value(&self, value: Value) -> Value {
        let replacement = ManuallyDrop::new(Self::new(value));
        let value_kind = replacement.header.value_kind();
        // [SAFETY] The replacement transfers its payload once and retains no destructor.
        let payload = unsafe { replacement.payload.get().read() };
        // [SAFETY] The exclusive borrow excludes views throughout the non-panicking kind and payload exchange.
        unsafe {
            let old_kind = self.header.replace_kind(value_kind);
            let old_payload = self.payload.get().replace(payload);
            Self::decode(old_kind, old_payload)
        }
    }
}

// -----------------------------------------------
// Cell value implementation

#[allow(unsafe_code)]
// [SAFETY] StoredValue owns its payload, initializes its embedded header, and replacement leaves both counters unchanged.
unsafe impl CellValue for Value {
    type Kind = ValueKind;
    type Storage = StoredValue;

    #[inline]
    fn into_storage(self) -> StoredValue {
        StoredValue::new(self)
    }

    #[inline]
    fn header(storage: &StoredValue) -> &CellHeader<ValueKind> {
        &storage.header
    }

    fn replace(guard: &mut MemBoxRefMut<'_>, value: Self) -> Self {
        // [SAFETY] The mutable guard borrow excludes outstanding payload views throughout replacement.
        unsafe { guard.storage().replace_value(value) }
    }

    #[inline]
    fn is_leaf(storage: &StoredValue) -> bool {
        match storage.header.value_kind() {
            ValueKind::Invalid
            | ValueKind::U8
            | ValueKind::U16
            | ValueKind::U32
            | ValueKind::U64
            | ValueKind::U128
            | ValueKind::U256
            | ValueKind::Bool
            | ValueKind::Address
            | ValueKind::VecU8
            | ValueKind::VecU16
            | ValueKind::VecU32
            | ValueKind::VecU64
            | ValueKind::VecU128
            | ValueKind::VecU256
            | ValueKind::VecBool
            | ValueKind::VecAddress => true,
            ValueKind::Vec
            | ValueKind::Struct
            | ValueKind::Variant
            | ValueKind::DirectReference
            | ValueKind::IndexedReference => false,
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Drop
// -------------------------------------------------------------------------------------------------

impl Drop for StoredValue {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        let value_kind = self.header.value_kind();
        let payload = *self.payload.get_mut();
        // [SAFETY] Exclusive ownership transfers the initialized payload once into its normal Rust destructor.
        drop(unsafe { Self::decode(value_kind, payload) });
    }
}

// -------------------------------------------------------------------------------------------------
// Static size assertions
// -------------------------------------------------------------------------------------------------

const _: () = {
    assert!(size_of::<ValueKind>() == 2);
    assert!(size_of::<CellHeader<ValueKind>>() == 8);
    assert!(mem_box::cell_layout::<Value>().0 == 16);
    assert!(mem_box::cell_layout::<Value>().1 == 8);
    assert!(std::mem::offset_of!(StoredValue, payload) == 8);
    assert!(size_of::<MemBox<Value>>() == 8);
    assert!(size_of::<PrimVec>() == 16);
    assert!(size_of::<ValueRef<'_>>() == 16);
    assert!(size_of::<ValueMut<'_>>() == 16);
    assert!(size_of::<Value>() == 16);
    assert!(align_of::<Value>() == 8);
    assert!(size_of::<Struct>() == 8);
    assert!(size_of::<Variant>() == 8);
};

// -------------------------------------------------------------------------------------------------
// Test-only accessors
// -------------------------------------------------------------------------------------------------

#[cfg(test)]
impl Value {
    #[cfg(feature = "fuzzing")]
    fn generic_vector(values: impl IntoIterator<Item = MemBox<Value>>) -> Self {
        Self::Vec(values.into_iter().collect())
    }

    fn kind(&self) -> ValueKind {
        match self {
            Self::Invalid => ValueKind::Invalid,
            Self::U8(_) => ValueKind::U8,
            Self::U16(_) => ValueKind::U16,
            Self::U32(_) => ValueKind::U32,
            Self::U64(_) => ValueKind::U64,
            Self::U128(_) => ValueKind::U128,
            Self::U256(_) => ValueKind::U256,
            Self::Bool(_) => ValueKind::Bool,
            Self::Address(_) => ValueKind::Address,
            Self::Vec(_) => ValueKind::Vec,
            Self::PrimVec(PrimVec::VecU8(_)) => ValueKind::VecU8,
            Self::PrimVec(PrimVec::VecU16(_)) => ValueKind::VecU16,
            Self::PrimVec(PrimVec::VecU32(_)) => ValueKind::VecU32,
            Self::PrimVec(PrimVec::VecU64(_)) => ValueKind::VecU64,
            Self::PrimVec(PrimVec::VecU128(_)) => ValueKind::VecU128,
            Self::PrimVec(PrimVec::VecU256(_)) => ValueKind::VecU256,
            Self::PrimVec(PrimVec::VecBool(_)) => ValueKind::VecBool,
            Self::PrimVec(PrimVec::VecAddress(_)) => ValueKind::VecAddress,
            Self::Struct(_) => ValueKind::Struct,
            Self::Variant(_) => ValueKind::Variant,
            Self::DirectReference(_) => ValueKind::DirectReference,
            Self::IndexedReference(_) => ValueKind::IndexedReference,
        }
    }

    pub(crate) fn as_u64(&self) -> Option<u64> {
        if let ValueRef::U64(value) = self.view() {
            Some(value)
        } else {
            None
        }
    }

    pub(crate) fn as_bool(&self) -> Option<bool> {
        if let ValueRef::Bool(value) = self.view() {
            Some(value)
        } else {
            None
        }
    }
}

#[cfg(test)]
impl FixedSizeVec {
    fn as_mut_slice(&mut self) -> &mut [MemBox<Value>] {
        self.0.as_mut_slice()
    }
}

#[cfg(test)]
impl StructRef {
    /// [SAFETY] This helper can create reference cycles and must remain test-only.
    /// If you ever mark this not #[cfg(test)] you will have your VM implementor card revoked.
    #[allow(non_snake_case)]
    pub fn UNSAFE_write_field_box(
        &mut self,
        index: usize,
        value: MemBox<Value>,
    ) -> PartialVMResult<()> {
        let mut container = self.0.try_borrow_mut()?;
        let Some(struct_) = container.struct_mut() else {
            return Err(partial_vm_error!(INTERNAL_TYPE_ERROR));
        };
        *struct_
            .0
            .as_mut_slice()
            .get_mut(index)
            .ok_or_else(|| partial_vm_error!(INDEX_OUT_OF_BOUNDS))? = value;
        Ok(())
    }
}

#[cfg(test)]
impl MemBoxRefMut<'_> {
    #[allow(unsafe_code)]
    pub(super) fn struct_mut(&mut self) -> Option<&mut Struct> {
        let storage = self.storage();
        if storage.header.value_kind() != ValueKind::Struct {
            return None;
        }
        // [SAFETY] The mutable guard excludes payload views and the checked kind identifies a transparent Struct wrapper.
        Some(unsafe { &mut *storage.payload.get().cast::<Struct>() })
    }
}

// -------------------------------------------------------------------------------------------------
// Test-only modules
// -------------------------------------------------------------------------------------------------

#[cfg(test)]
#[path = "tests/interface_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "tests/representation_tests.rs"]
mod representation_tests;

// -------------------------------------------------------------------------------------------------
// Prop Testing
// -------------------------------------------------------------------------------------------------

// Property strategies generate values that fit their paired Move layouts.

#[cfg(test)]
#[path = "tests/contract_tests.rs"]
mod contract_tests;

#[cfg(all(test, feature = "fuzzing"))]
#[path = "tests/prop.rs"]
pub mod prop;
