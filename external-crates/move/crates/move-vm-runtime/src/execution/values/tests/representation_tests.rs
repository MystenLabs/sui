// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::{
    execution::{
        Type,
        values::{Reference, VectorRef},
    },
    shared::views::{SizeConfig, ValueView},
};
use move_binary_format::errors::PartialVMResult;
use static_assertions::assert_not_impl_any;

assert_not_impl_any!(Value: Send, Sync);
assert_not_impl_any!(StoredValue: Send, Sync);
assert_not_impl_any!(Struct: Send, Sync);
assert_not_impl_any!(Variant: Send, Sync);

#[test]
fn every_kind_roundtrips_through_aliased_storage() -> PartialVMResult<()> {
    let vector = Value::vector_u128([7]).value_as::<VectorRef>()?;
    let values = vec![
        Value::invalid(),
        Value::u8(u8::MAX),
        Value::u16(u16::MAX),
        Value::u32(u32::MAX),
        Value::u64(u64::MAX),
        Value::u128(u128::MAX),
        Value::u256(u256::U256::from(u128::MAX)),
        Value::bool(true),
        Value::address(AccountAddress::ZERO),
        Value::Vec(ThinVec::from_vec(vec![MemBox::new(Value::u64(7))])),
        Value::vector_u8([1]),
        Value::vector_u16([2]),
        Value::vector_u32([3]),
        Value::vector_u64([4]),
        Value::vector_u128([5]),
        Value::vector_u256([u256::U256::one()]),
        Value::vector_bool([false]),
        Value::vector_address([AccountAddress::ZERO]),
        Value::make_struct([Value::u64(8)]),
        Value::make_variant(3, [Value::u8(9)]),
        MemBox::new(Value::u64(10)).as_ref_value(),
        vector.borrow_elem(0, &Type::U128)?,
    ];
    assert_eq!(values.len(), 22);
    for value in values {
        let kind = value.kind();
        let copy = value.copy_value();
        let mut cell = MemBox::new(value);
        let alias = cell.ptr_clone();
        {
            let guard = alias.try_borrow()?;
            assert_eq!(guard.storage().header.value_kind(), kind);
            if kind != ValueKind::Invalid {
                assert!(guard.view().copy_value().equals(&copy)?);
            }
            assert_eq!(guard.storage().header.counts(), (2, 1));
            assert!(cell.try_replace(Value::bool(false)).is_err());
            assert_eq!(guard.storage().header.counts(), (2, 1));
        }
        let previous = cell.try_replace(Value::bool(true))?;
        assert_eq!(previous.kind(), kind);
        if kind != ValueKind::Invalid {
            assert!(previous.equals(&copy)?);
        }
        drop(cell);
        let guard = alias.try_borrow()?;
        assert_eq!(guard.storage().header.counts(), (1, 1));
        assert!(matches!(guard.view(), ValueRef::Bool(true)));
    }
    Ok(())
}

#[test]
fn wide_payloads_keep_their_allocation_through_storage_and_arithmetic() -> PartialVMResult<()> {
    fn pointer(value: &Value) -> PartialVMResult<*const ()> {
        Ok(match value.view() {
            ValueRef::U128(number) => (number as *const u128).cast(),
            ValueRef::U256(number) => (number as *const u256::U256).cast(),
            _ => return Err(move_binary_format::partial_vm_error!(INTERNAL_TYPE_ERROR)),
        })
    }
    let value = Value::u128(7);
    let original = pointer(&value)?;
    let mut cell = MemBox::new(value);
    let value = cell
        .try_replace(Value::invalid())?
        .add_checked(Value::u128(9))?
        .cast_u128()?;
    assert_eq!(pointer(&value)?, original);
    assert_eq!(value.value_as::<u128>()?, 16);
    let value = Value::u256(u256::U256::one());
    let original = pointer(&value)?;
    let value = value.shl_checked(1)?.cast_u256()?;
    assert_eq!(pointer(&value)?, original);
    assert_eq!(value.value_as::<u256::U256>()?, u256::U256::from(2u8));
    Ok(())
}

#[test]
fn indexed_views_preserve_gas_sizes_and_read_copy_semantics() -> PartialVMResult<()> {
    let vector = Value::vector_u128([7, 7]).value_as::<VectorRef>()?;
    let first = vector.borrow_elem(0, &Type::U128)?;
    let second = vector.borrow_elem(1, &Type::U128)?;
    assert!(first.equals(&second)?);
    let size = first.abstract_memory_size(&SizeConfig {
        traverse_references: true,
        include_vector_size: true,
    })?;
    let copy = first.value_as::<Reference>()?.read_ref()?;
    assert_eq!(
        size,
        copy.abstract_memory_size(&SizeConfig {
            traverse_references: true,
            include_vector_size: true
        })? + 8.into()
    );
    assert_eq!(copy.value_as::<u128>()?, 7);
    Ok(())
}

#[test]
fn indexed_comparison_needs_only_one_parent_borrow() -> PartialVMResult<()> {
    let parent = MemBox::new(Value::vector_u128([7, 7]));
    let vector = parent.as_ref_value().value_as::<VectorRef>()?;
    let first = vector.borrow_elem(0, &Type::U128)?;
    let second = vector.borrow_elem(1, &Type::U128)?;
    let guards = (0..32_766)
        .map(|_| parent.try_borrow())
        .collect::<PartialVMResult<Vec<_>>>()?;
    assert!(first.equals(&second)?);
    drop(guards);
    assert!(parent.try_borrow_mut().is_ok());
    Ok(())
}

#[test]
fn owned_integer_operations_match_native_arithmetic_and_casts() -> PartialVMResult<()> {
    use super::IntegerValue;
    type OwnedOp = fn(Value, Value) -> PartialVMResult<Value>;
    type NativeOp = fn(IntegerValue, IntegerValue) -> PartialVMResult<IntegerValue>;
    let operations: [(OwnedOp, NativeOp); 8] = [
        (Value::add_checked, IntegerValue::add_checked),
        (Value::sub_checked, IntegerValue::sub_checked),
        (Value::mul_checked, IntegerValue::mul_checked),
        (Value::div_checked, IntegerValue::div_checked),
        (Value::rem_checked, IntegerValue::rem_checked),
        (Value::bit_and, IntegerValue::bit_and),
        (Value::bit_or, IntegerValue::bit_or),
        (Value::bit_xor, IntegerValue::bit_xor),
    ];
    fn value(width: usize, raw: u128) -> PartialVMResult<Value> {
        Ok(match width {
            0 => Value::u8(raw as u8),
            1 => Value::u16(raw as u16),
            2 => Value::u32(raw as u32),
            3 => Value::u64(raw as u64),
            4 => Value::u128(raw),
            5 => Value::u256(if raw == u128::MAX {
                u256::U256::max_value()
            } else {
                raw.into()
            }),
            _ => return Err(move_binary_format::partial_vm_error!(INTERNAL_TYPE_ERROR)),
        })
    }
    fn outcome(result: PartialVMResult<Value>) -> Result<Option<Vec<u8>>, String> {
        result
            .map(|value| value.serialize())
            .map_err(|error| format!("{error:?}"))
    }
    for width in 0..6 {
        for raw in [0, 1, u128::MAX - 1, u128::MAX] {
            for other in [0, 1, u128::MAX - 1, u128::MAX] {
                for (owned, native) in operations {
                    let lhs = value(width, raw)?;
                    let rhs = value(width, other)?;
                    let expected = native(lhs.integer_snapshot()?, rhs.integer_snapshot()?)
                        .map(IntegerValue::into_value);
                    assert_eq!(outcome(owned(lhs, rhs)), outcome(expected));
                }
            }
            macro_rules! cast {
                ($method:ident, $constructor:ident) => {{
                    let original = value(width, raw)?;
                    let expected = original
                        .integer_snapshot()?
                        .$method()
                        .map(Value::$constructor);
                    assert_eq!(outcome(original.$method()), outcome(expected));
                }};
            }
            cast!(cast_u8, u8);
            cast!(cast_u16, u16);
            cast!(cast_u32, u32);
            cast!(cast_u64, u64);
            cast!(cast_u128, u128);
            cast!(cast_u256, u256);
            for bits in [0, 1, 7, 8, 63, 64, 127, 128, 255] {
                let original = value(width, raw)?;
                let expected = original
                    .integer_snapshot()?
                    .shl_checked(bits)
                    .map(IntegerValue::into_value);
                assert_eq!(outcome(original.shl_checked(bits)), outcome(expected));
                let original = value(width, raw)?;
                let expected = original
                    .integer_snapshot()?
                    .shr_checked(bits)
                    .map(IntegerValue::into_value);
                assert_eq!(outcome(original.shr_checked(bits)), outcome(expected));
            }
        }
    }
    Ok(())
}

#[test]
fn aliased_type_changes_are_checked_again_on_access() -> PartialVMResult<()> {
    let mut cell = MemBox::new(Value::make_struct([Value::u64(7)]));
    let reference = cell.as_ref_value().value_as::<super::StructRef>()?;
    cell.try_replace(Value::u64(8))?;
    assert!(reference.borrow_field(0).is_err());
    Ok(())
}

#[test]
fn unpack_invalidates_all_aliased_fields_before_iteration() -> PartialVMResult<()> {
    let field = MemBox::new(Value::u64(7));
    let alias = field.ptr_clone();
    let value = Struct::pack_boxed(vec![field]);
    let mut fields = value.unpack();
    assert!(alias.is_invalid());
    assert_eq!(
        fields
            .next()
            .ok_or_else(|| move_binary_format::partial_vm_error!(INTERNAL_TYPE_ERROR))?
            .value_as::<u64>()?,
        7
    );
    Ok(())
}

#[test]
fn mutable_struct_views_check_the_cell_kind() -> PartialVMResult<()> {
    let mut cell = MemBox::new(Value::make_struct([Value::u64(7)]));
    let alias = cell.ptr_clone();
    {
        let mut guard = cell.try_borrow_mut()?;
        assert!(guard.struct_mut().is_some());
        assert!(alias.try_borrow().is_err());
    }
    cell.try_replace(Value::u64(8))?;
    assert!(cell.try_borrow_mut()?.struct_mut().is_none());
    Ok(())
}

#[test]
fn primitive_vectors_preserve_storage_and_vector_operations() -> PartialVMResult<()> {
    macro_rules! check {
        ($ty:ident, $vector:ident, $scalar:ident, $kind:ident, $first:expr, $second:expr) => {{
            let value = Value::$vector([$first, $second]);
            assert!(matches!(&value, Value::PrimVec(_)));
            assert!(matches!(value.view(), ValueRef::PrimVec(_)));
            assert_eq!(value.kind(), ValueKind::$kind);
            let layout = MoveTypeLayout::Vector(Box::new(MoveTypeLayout::$ty));
            let bytes = value
                .serialize()
                .ok_or_else(|| move_binary_format::partial_vm_error!(INTERNAL_TYPE_ERROR))?;
            assert_eq!(value.typed_serialize(&layout), Some(bytes.clone()));
            let decoded = Value::simple_deserialize(&bytes, &layout)
                .ok_or_else(|| move_binary_format::partial_vm_error!(INTERNAL_TYPE_ERROR))?;
            assert!(decoded.equals(&value)?);

            let vector = value.copy_value().value_as::<VectorRef>()?;
            assert_eq!(vector.elem_len(&Type::$ty)?, 2);
            vector
                .borrow_elem(0, &Type::$ty)?
                .value_as::<Reference>()?
                .write_ref(Value::$scalar($second))?;
            assert!(
                vector
                    .copy_range(0, 2, &Type::$ty)?
                    .equals(&Value::$vector([$second, $second]))?
            );
            let removed = vector.replace_range(
                0,
                1,
                Value::$vector([$first]).value_as::<Vector>()?,
                &Type::$ty,
                4,
            )?;
            assert!(removed.equals(&Value::$vector([$second]))?);
            vector.swap(0, 1, &Type::$ty)?;
            vector.reverse(&Type::$ty)?;
            vector.keep_range(0, 2, &Type::$ty)?;
            assert!(vector.pop(&Type::$ty)?.equals(&Value::$scalar($second))?);
            vector.push_back(Value::$scalar($second), &Type::$ty, 4)?;
            let unpacked = vector
                .copy_range(0, 2, &Type::$ty)?
                .value_as::<Vector>()?
                .unpack(&Type::$ty, 2)?;
            assert!(unpacked[0].equals(&Value::$scalar($first))?);
            assert!(unpacked[1].equals(&Value::$scalar($second))?);

            let cell = MemBox::new(value);
            let alias = cell.ptr_clone();
            {
                let mut guard = cell.try_borrow_mut()?;
                assert!(matches!(guard.view_mut(), ValueMut::PrimVec(_)));
            }
            {
                let guard = alias.try_borrow()?;
                assert!(matches!(guard.view(), ValueRef::PrimVec(_)));
                assert_eq!(guard.copy_value().serialize(), Some(bytes));
            }
            assert!(cell.take().equals(&Value::$vector([$first, $second]))?);
            assert!(alias.is_invalid());
        }};
    }

    check!(U8, vector_u8, u8, VecU8, u8::MAX, 1);
    check!(U16, vector_u16, u16, VecU16, u16::MAX, 1);
    check!(U32, vector_u32, u32, VecU32, u32::MAX, 1);
    check!(U64, vector_u64, u64, VecU64, u64::MAX, 1);
    check!(U128, vector_u128, u128, VecU128, u128::MAX, 1);
    check!(
        U256,
        vector_u256,
        u256,
        VecU256,
        u256::U256::max_value(),
        u256::U256::one()
    );
    check!(Bool, vector_bool, bool, VecBool, false, true);
    check!(
        Address,
        vector_address,
        address,
        VecAddress,
        AccountAddress::ZERO,
        AccountAddress::new([1; 32])
    );
    Ok(())
}

#[test]
fn baseline_contract_vector_error_diagnostics() -> PartialVMResult<()> {
    use move_core_types::vm_status::StatusCode;

    let vector = Value::vector_u8([1, 2, 3]).value_as::<VectorRef>()?;
    let errors = [
        (
            vector.keep_range(2, 1, &Type::U8),
            "range [2, 1) out of bounds for vector of length 3",
        ),
        (
            vector.copy_range(0, 4, &Type::U8).map(drop),
            "range [0, 4) out of bounds for vector of length 3",
        ),
        (
            vector
                .replace_range(
                    1,
                    4,
                    Value::vector_u8([9]).value_as::<Vector>()?,
                    &Type::U8,
                    3,
                )
                .map(drop),
            "range [1, 4) out of bounds for vector of length 3",
        ),
    ];
    for (result, message) in errors {
        let error = result
            .err()
            .ok_or_else(|| {
                move_binary_format::partial_vm_error!(
                    UNKNOWN_INVARIANT_VIOLATION_ERROR,
                    "invalid range unexpectedly succeeded"
                )
            })?
            .finish(move_binary_format::errors::Location::Undefined);
        assert_eq!(error.major_status(), StatusCode::VECTOR_OPERATION_ERROR);
        assert_eq!(error.sub_status(), Some(INDEX_OUT_OF_BOUNDS));
        assert_eq!(error.message(), Some(message));
    }
    for result in [
        vector.push_back(Value::u8(4), &Type::U8, 3),
        vector
            .replace_range(
                0,
                0,
                Value::vector_u8([9]).value_as::<Vector>()?,
                &Type::U8,
                3,
            )
            .map(drop),
    ] {
        let error = result
            .err()
            .ok_or_else(|| {
                move_binary_format::partial_vm_error!(
                    UNKNOWN_INVARIANT_VIOLATION_ERROR,
                    "capacity overflow unexpectedly succeeded"
                )
            })?
            .finish(move_binary_format::errors::Location::Undefined);
        assert_eq!(error.major_status(), StatusCode::VECTOR_OPERATION_ERROR);
        assert_eq!(error.sub_status(), Some(VEC_SIZE_LIMIT_REACHED));
        assert_eq!(error.message(), Some("vector size limit is 3"));
    }
    assert_eq!(vector.elem_len(&Type::U8)?, 3);
    Ok(())
}

#[test]
fn baseline_contract_global_struct_invariant() -> PartialVMResult<()> {
    use move_core_types::vm_status::StatusCode;

    fn corrupted_global() -> PartialVMResult<GlobalValue> {
        let global = GlobalValue::create(Value::make_struct([]))?;
        global
            .borrow_global()?
            .value_as::<Reference>()?
            .write_ref(Value::u64(7))?;
        Ok(global)
    }

    let mut moved = corrupted_global()?;
    let viewed = corrupted_global()?;
    let checks = [
        (
            "borrow_global",
            corrupted_global()?.borrow_global().map(drop),
            StatusCode::INTERNAL_TYPE_ERROR,
        ),
        (
            "move_from",
            moved.move_from().map(drop),
            StatusCode::INTERNAL_TYPE_ERROR,
        ),
        (
            "into_value",
            corrupted_global()?.into_value().map(drop),
            StatusCode::INTERNAL_TYPE_ERROR,
        ),
        (
            "view",
            viewed
                .view()
                .ok_or_else(|| {
                    move_binary_format::partial_vm_error!(
                        UNKNOWN_INVARIANT_VIOLATION_ERROR,
                        "occupied global has no view"
                    )
                })?
                .abstract_memory_size(&SizeConfig {
                    traverse_references: true,
                    include_vector_size: true,
                })
                .map(drop),
            StatusCode::UNREACHABLE,
        ),
    ];
    assert!(
        checks.iter().all(|(_, result, _)| result.is_err()),
        "{checks:?}"
    );
    for (_, result, status) in checks {
        let error = result.err().ok_or_else(|| {
            move_binary_format::partial_vm_error!(UNKNOWN_INVARIANT_VIOLATION_ERROR)
        })?;
        assert_eq!(error.major_status(), status);
    }
    Ok(())
}

#[test]
fn baseline_contract_annotated_enum_tag_limit() -> PartialVMResult<()> {
    use move_core_types::runtime_value::MoveEnumLayout;

    let max = move_binary_format::checked_as!(VARIANT_TAG_MAX_VALUE, u16)?;
    let invalid = max
        .checked_add(1)
        .ok_or_else(|| move_binary_format::partial_vm_error!(UNKNOWN_INVARIANT_VIOLATION_ERROR))?;
    let layout = MoveTypeLayout::Enum(Box::new(MoveEnumLayout(Box::new(vec![
        vec![];
        usize::from(invalid)
            + 1
    ]))));
    let valid = Value::make_variant(max, []);
    assert_eq!(valid.typed_serialize(&layout), valid.serialize());
    let invalid = Value::make_variant(invalid, []);
    assert!(invalid.serialize().is_none());
    assert!(
        bcs::to_bytes(&AnnotatedValue {
            layout: &layout,
            val: &invalid
        })
        .is_err()
    );
    Ok(())
}

#[test]
fn baseline_contract_deserialized_enum_tag_limit() -> PartialVMResult<()> {
    use move_core_types::runtime_value::MoveEnumLayout;

    let max = move_binary_format::checked_as!(VARIANT_TAG_MAX_VALUE, u8)?;
    let invalid = max
        .checked_add(1)
        .ok_or_else(|| move_binary_format::partial_vm_error!(UNKNOWN_INVARIANT_VIOLATION_ERROR))?;
    let layout = MoveTypeLayout::Enum(Box::new(MoveEnumLayout(Box::new(vec![
        vec![];
        usize::from(invalid)
            + 1
    ]))));
    assert!(Value::simple_deserialize(&[max], &layout).is_some());
    assert!(Value::simple_deserialize(&[invalid], &layout).is_none());
    Ok(())
}

#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "BCS failed to serialize value")]
fn baseline_contract_typed_serialization_requires_matching_layout() {
    let _ = Value::bool(true).typed_serialize(&MoveTypeLayout::U64);
}

#[test]
fn indexed_reference_conversions_use_the_element_layout() -> PartialVMResult<()> {
    use move_core_types::{annotated_value as annotated, runtime_value as runtime};

    macro_rules! check {
        ($vector:ident, $scalar:ident, $first:expr, $second:expr) => {{
            let vector = Value::$vector([$first, $second]).value_as::<VectorRef>()?;
            let reference = vector.borrow_elem(1, &Type::$scalar)?;
            assert_eq!(
                reference.as_annotated_move_value(&annotated::MoveTypeLayout::$scalar),
                Some(annotated::MoveValue::$scalar($second)),
            );
            assert_eq!(
                reference.as_move_value(&runtime::MoveTypeLayout::$scalar)?,
                runtime::MoveValue::$scalar($second),
            );
            assert!(
                reference
                    .as_annotated_move_value(&annotated::MoveTypeLayout::Vector(Box::new(
                        annotated::MoveTypeLayout::$scalar
                    )))
                    .is_none()
            );
        }};
    }
    check!(vector_u8, U8, 1, 2);
    check!(vector_u16, U16, 1, 2);
    check!(vector_u32, U32, 1, 2);
    check!(vector_u64, U64, 1, 2);
    check!(vector_u128, U128, 1, 2);
    check!(vector_u256, U256, u256::U256::one(), u256::U256::from(2u8));
    check!(vector_bool, Bool, true, false);
    check!(
        vector_address,
        Address,
        AccountAddress::ZERO,
        AccountAddress::ONE
    );
    Ok(())
}
