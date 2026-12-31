// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use move_core_types::vm_status::StatusCode;

fn assert_error<T>(result: PartialVMResult<T>, status: StatusCode, message: &str) {
    let actual = result.err().map(|error| {
        let (status, _, message, _, _, _) = error.all_data();
        (status, message)
    });
    assert_eq!(actual, Some((status, Some(message.into()))));
}

#[test]
fn integer_type_mismatches_retain_operation_diagnostics() {
    type Make = fn(u8) -> IntegerValue;
    type Op = fn(IntegerValue, IntegerValue) -> PartialVMResult<IntegerValue>;
    type Compare = fn(IntegerValue, IntegerValue) -> PartialVMResult<bool>;
    let makers: [Make; 6] = [
        IntegerValue::U8,
        |x| IntegerValue::U16(x.into()),
        |x| IntegerValue::U32(x.into()),
        |x| IntegerValue::U64(x.into()),
        |x| IntegerValue::U128(x.into()),
        |x| IntegerValue::U256(x.into()),
    ];
    let operations: [(Op, &str, &str); 8] = [
        (IntegerValue::add_checked, "add", "and"),
        (IntegerValue::sub_checked, "sub", "from"),
        (IntegerValue::mul_checked, "mul", "and"),
        (IntegerValue::div_checked, "div", "by"),
        (IntegerValue::rem_checked, "rem", "by"),
        (IntegerValue::bit_or, "bit_or", "and"),
        (IntegerValue::bit_and, "bit_and", "and"),
        (IntegerValue::bit_xor, "bit_xor", "and"),
    ];
    let comparisons: [Compare; 4] = [
        IntegerValue::lt,
        IntegerValue::le,
        IntegerValue::gt,
        IntegerValue::ge,
    ];
    for (i, lhs) in makers.iter().enumerate() {
        for (j, rhs) in makers.iter().enumerate() {
            if i == j {
                continue;
            }
            for (operation, name, connector) in operations {
                let expected = format!("Cannot {name} {:?} {connector} {:?}", lhs(7), rhs(3));
                assert_error(
                    operation(lhs(7), rhs(3)),
                    StatusCode::INTERNAL_TYPE_ERROR,
                    &expected,
                );
            }
            for comparison in comparisons {
                let expected = format!(
                    "Cannot compare {:?} and {:?}: incompatible integer types",
                    lhs(7),
                    rhs(3)
                );
                assert_error(
                    comparison(lhs(7), rhs(3)),
                    StatusCode::INTERNAL_TYPE_ERROR,
                    &expected,
                );
            }
        }
    }
}

#[test]
fn primitive_casts_retain_expected_kind_diagnostics() {
    macro_rules! reject {
        ($target:ty, $variant:ident) => {
            assert_error(
                Value::bool(true).value_as::<$target>(),
                StatusCode::INTERNAL_TYPE_ERROR,
                concat!(
                    "Expected Value::",
                    stringify!($variant),
                    " but found Bool(true)"
                ),
            );
        };
    }
    reject!(u8, U8);
    reject!(u16, U16);
    reject!(u32, U32);
    reject!(u64, U64);
    reject!(u128, U128);
    reject!(u256::U256, U256);
    reject!(AccountAddress, Address);
    reject!(Reference, Reference);
}

#[test]
fn container_equality_checks_later_fields_after_unequal_values() -> PartialVMResult<()> {
    let lhs = Value::make_struct([Value::u64(1), Value::bool(true)]);
    let rhs = Value::make_struct([Value::u64(2), Value::u8(0)]);
    assert_error(
        lhs.equals(&rhs),
        StatusCode::INTERNAL_TYPE_ERROR,
        "cannot compare values: Bool(true), U8(0)",
    );
    let lhs = Value::make_variant(0, [Value::u64(1), Value::bool(true)]);
    let rhs = Value::make_variant(0, [Value::u64(2), Value::u8(0)]);
    assert_error(
        lhs.equals(&rhs),
        StatusCode::INTERNAL_TYPE_ERROR,
        "cannot compare values: Bool(true), U8(0)",
    );
    let lhs = Vector::pack(
        VectorSpecialization::Container,
        [Value::u64(1), Value::bool(true)],
    )?;
    let rhs = Vector::pack(
        VectorSpecialization::Container,
        [Value::u64(2), Value::u8(0)],
    )?;
    assert_error(
        lhs.equals(&rhs),
        StatusCode::INTERNAL_TYPE_ERROR,
        "cannot compare values: Bool(true), U8(0)",
    );
    Ok(())
}

#[test]
fn primitive_vector_equality_preserves_length_and_kind_check_order() -> PartialVMResult<()> {
    assert!(!Value::vector_u8([]).equals(&Value::vector_u64([1]))?);
    assert_error(
        Value::vector_u8([1]).equals(&Value::vector_u64([1])),
        StatusCode::INTERNAL_TYPE_ERROR,
        "cannot compare values: VecU8([1]), VecU64([1])",
    );
    Ok(())
}

#[test]
fn fixed_size_equality_rejects_different_lengths() {
    let lhs = FixedSizeVec::from_vec(vec![]);
    let rhs = FixedSizeVec::from_vec(vec![MemBox::new(Value::u8(1))]);
    let expected = format!(
        "cannot compare fixed size vectors of different lengths: {:?}, {:?}",
        lhs, rhs
    );
    assert_error(lhs.equals(&rhs), StatusCode::INTERNAL_TYPE_ERROR, &expected);
}

#[test]
fn indexed_writes_retain_type_mismatch_diagnostics() -> PartialVMResult<()> {
    let parent = MemBox::new(Value::vector_u64([7]));
    let vector = parent.as_ref_value().value_as::<VectorRef>()?;
    let reference = vector.borrow_elem(0, &Type::U64)?.value_as::<Reference>()?;
    assert_error(
        reference.write_ref(Value::bool(false)),
        StatusCode::UNKNOWN_INVARIANT_VIOLATION_ERROR,
        "failed in write_ref: type mismatch",
    );
    Ok(())
}

#[test]
fn runtime_conversion_retains_primitive_vector_layout_diagnostics() {
    let value = Value::vector_u8([1]);
    let layout = MoveTypeLayout::Vector(Box::new(MoveTypeLayout::U64));
    assert_error(
        value.as_move_value(&layout),
        StatusCode::UNREACHABLE,
        "Mismatched type U64 for primitive vector VecU8([1])",
    );
}
