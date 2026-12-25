// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::*;
use move_core_types::vm_status::StatusCode;
use move_vm_config::runtime::VMConfig;

#[test]
fn primitive_vectors_preserve_copy_mutation_unpack_and_constant_semantics() -> PartialVMResult<()> {
    let arena = ArenaBuilder::new_bounded(&VMConfig::new_for_test(false, None));
    macro_rules! check {
        ($constructor:ident, $type:ident, $items:expr) => {{
            let items = $items;
            let value = Value::$constructor(items);
            let copy = value.copy_value();
            let constant = value.copy_value().into_constant_value(&arena)?;
            assert!(constant.to_value().equals(&copy)?);
            let reference = value.value_as::<VectorRef>()?;
            reference.swap(0, 3, &Type::$type)?;
            reference.reverse(&Type::$type)?;
            let range = reference.copy_range(1, 3, &Type::$type)?;
            let expected = Value::$constructor([items[2], items[1]]);
            assert!(range.equals(&expected)?);
            reference.keep_range(1, 3, &Type::$type)?;
            let guard = reference.0.try_borrow()?;
            assert!(guard.copy_value().equals(&expected)?);
            assert!(copy.equals(&Value::$constructor(items))?);
            let unpacked = guard
                .copy_value()
                .value_as::<Vector>()?
                .unpack(&Type::$type, 2)?;
            let repacked = Vector::pack(VectorSpecialization::$type, unpacked)?;
            assert!(repacked.equals(&expected)?);
        }};
    }
    check!(vector_u8, U8, [1, 2, 3, 4]);
    check!(vector_u16, U16, [1, 2, 3, 4]);
    check!(vector_u32, U32, [1, 2, 3, 4]);
    check!(vector_u64, U64, [1, 2, 3, 4]);
    check!(vector_u128, U128, [1, 2, 3, 4]);
    check!(vector_u256, U256, [1u8, 2, 3, 4].map(u256::U256::from));
    check!(vector_bool, Bool, [false, true, false, true]);
    check!(
        vector_address,
        Address,
        [0, 1, 2, 3].map(|n| AccountAddress::new([n; 32]))
    );
    Ok(())
}

#[test]
fn copied_generic_vectors_have_independent_field_cells() -> PartialVMResult<()> {
    let value = Vector::pack(
        VectorSpecialization::Container,
        [Value::make_struct([Value::u64(7)])],
    )?;
    let copy = value.copy_value();
    let reference = value.value_as::<VectorRef>()?;
    reference
        .borrow_elem_specialized(0, VectorSpecialization::Container)?
        .value_as::<StructRef>()?
        .borrow_field(0)?
        .value_as::<Reference>()?
        .write_ref(Value::u64(99))?;
    let expected = Vector::pack(
        VectorSpecialization::Container,
        [Value::make_struct([Value::u64(7)])],
    )?;
    assert!(copy.equals(&expected)?);
    let values = copy.value_as::<Vec<Value>>()?;
    assert_eq!(values.len(), 1);
    assert!(values[0].equals(&Value::make_struct([Value::u64(7)]))?);
    assert!(!reference.0.try_borrow()?.copy_value().equals(&expected)?);
    Ok(())
}

fn expect_vm_error<T>(result: PartialVMResult<T>) -> PartialVMResult<VMError> {
    result
        .err()
        .map(|error| error.finish(Location::Undefined))
        .ok_or_else(|| partial_vm_error!(UNKNOWN_INVARIANT_VIOLATION_ERROR, "expected a VM error"))
}

#[test]
fn casts_preserve_type_error_diagnostics() -> PartialVMResult<()> {
    let immediate = expect_vm_error(Value::u64(7).value_as::<u8>())?;
    assert_eq!(immediate.major_status(), StatusCode::INTERNAL_TYPE_ERROR);
    assert_eq!(
        immediate.message(),
        Some("Expected Value::U8 but found U64(7)")
    );
    let boxed = expect_vm_error(Value::u64(7).value_as::<u128>())?;
    assert_eq!(boxed.major_status(), StatusCode::INTERNAL_TYPE_ERROR);
    assert_eq!(
        boxed.message(),
        Some("Expected Value::U128 but found U64(7)")
    );
    let vector = expect_vm_error(Value::u64(7).value_as::<Vec<Value>>())?;
    assert_eq!(vector.major_status(), StatusCode::INTERNAL_TYPE_ERROR);
    assert_eq!(vector.message(), Some("cannot cast U64(7) to Vec<Value>"));
    Ok(())
}

#[test]
fn native_constant_conversion_respects_the_arena_limit() -> PartialVMResult<()> {
    let mut config = VMConfig::new_for_test(false, None);
    config.runtime_limits_config.package_arena_size = Some(0);
    let arena = ArenaBuilder::new_bounded(&config);
    let error = expect_vm_error(Value::vector_u128([7; 64]).into_constant_value(&arena))?;
    assert_eq!(
        error.major_status(),
        StatusCode::PACKAGE_ARENA_LIMIT_REACHED
    );
    Ok(())
}
