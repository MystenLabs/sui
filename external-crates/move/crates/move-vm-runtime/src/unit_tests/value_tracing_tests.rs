// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::{
    execution::values::{MemBox, VMValueCast, Value, VectorRef},
    jit::execution::ast::Type,
};
use move_core_types::annotated_value::{MoveTypeLayout, MoveValue};

#[cfg(feature = "tracing")]
use crate::{
    dev_utils::{
        compilation_utils::{as_module, compile_units},
        in_memory_test_adapter::InMemoryTestAdapter,
        storage::StoredPackage,
        vm_arguments::ValueFrame,
        vm_test_adapter::VMTestAdapter,
    },
    natives::functions::{NativeFunction, NativeFunctions, NativeResult, make_table},
    runtime::MoveRuntime,
    shared::gas::UnmeteredGasMeter,
};
#[cfg(feature = "tracing")]
use move_core_types::{
    account_address::AccountAddress, identifier::Identifier, language_storage::ModuleId,
    runtime_value::MoveValue as RuntimeMoveValue,
};
#[cfg(feature = "tracing")]
use move_trace_format::{
    format::{
        DataLoad, Effect, MoveTraceBuilder, MoveTraceReader, RefType, TraceEvent, TraceValue,
    },
    value::SerializableMoveValue,
};
#[cfg(feature = "tracing")]
use smallvec::smallvec;
#[cfg(feature = "tracing")]
use std::{io::Cursor, sync::Arc};

#[cfg(feature = "tracing")]
const TEST_ADDR: AccountAddress = AccountAddress::new([42; AccountAddress::LENGTH]);

#[test]
fn value_converts_direct_and_indexed_references_to_annotated_values() {
    let direct = MemBox::new(Value::u64(42)).as_ref_value();
    assert_eq!(
        direct.as_annotated_move_value(&MoveTypeLayout::U64),
        Some(MoveValue::U64(42))
    );

    let vector = MemBox::new(Value::vector_u8([5, 8, 13]));
    let vector_ref: VectorRef = VMValueCast::cast(vector.as_ref_value()).unwrap();
    let indexed = vector_ref.borrow_elem(1, &Type::U8).unwrap();
    assert_eq!(
        indexed.as_annotated_move_value(&MoveTypeLayout::U8),
        Some(MoveValue::U8(8))
    );
}

#[cfg(feature = "tracing")]
#[test]
fn tracing_initial_reference_arguments_records_snapshots_without_errors() {
    let mut adapter = InMemoryTestAdapter::new();
    let module_id = publish_test_module(
        &mut adapter,
        r#"
            fun trace_references(immutable: &u64, mutable: &mut u64): (u64, u64) {
                let immutable_value = *immutable;
                *mutable = 23;
                (immutable_value, *mutable)
            }
        "#,
    );

    let (mut frame, events) = execute_with_trace(
        &adapter,
        &module_id,
        "trace_references",
        vec![
            RuntimeMoveValue::U64(7).simple_serialize().unwrap(),
            RuntimeMoveValue::U64(11).simple_serialize().unwrap(),
        ],
    );

    assert_eq!(
        frame.values.iter().map(Value::as_u64).collect::<Vec<_>>(),
        vec![Some(7), Some(23)]
    );
    let mutable_id = frame.heap_mut_refs[&1];
    assert_eq!(frame.heap.take_loc(mutable_id).unwrap().as_u64(), Some(23));
    assert_no_trace_errors(&events);

    let parameters = events
        .iter()
        .find_map(|event| match event {
            TraceEvent::OpenFrame { frame, .. } if frame.function_name == "trace_references" => {
                Some(frame.parameters.as_slice())
            }
            _ => None,
        })
        .unwrap();
    let [
        TraceValue::ImmRef {
            snapshot: immutable_snapshot,
            ..
        },
        TraceValue::MutRef {
            snapshot: mutable_snapshot,
            ..
        },
    ] = parameters
    else {
        panic!("unexpected traced parameters: {parameters:?}");
    };
    assert_eq!(immutable_snapshot.as_ref(), &SerializableMoveValue::U64(7));
    assert_eq!(mutable_snapshot.as_ref(), &SerializableMoveValue::U64(11));
}

#[cfg(feature = "tracing")]
#[test]
fn tracing_native_returned_reference_records_snapshot_without_errors() {
    let native: NativeFunction = Arc::new(|context, type_args, mut arguments| {
        assert!(type_args.is_empty());
        assert_eq!(arguments.len(), 1);
        Ok(NativeResult::ok(
            context.gas_used(),
            smallvec![arguments.pop_back().unwrap()],
        ))
    });
    let natives =
        NativeFunctions::new(make_table(TEST_ADDR, [("M", "native_identity", native)])).unwrap();
    let runtime = MoveRuntime::new_with_test_config(natives);
    let mut adapter = InMemoryTestAdapter::new_with_runtime(runtime);
    let module_id = publish_test_module(
        &mut adapter,
        r#"
            native fun native_identity(value: &u64): &u64;

            fun trace_native_return(value: &u64): u64 {
                *native_identity(value)
            }
        "#,
    );

    let (frame, events) = execute_with_trace(
        &adapter,
        &module_id,
        "trace_native_return",
        vec![RuntimeMoveValue::U64(31).simple_serialize().unwrap()],
    );

    assert_eq!(frame.values[0].as_u64(), Some(31));
    assert_no_trace_errors(&events);

    let native_frame_id = events
        .iter()
        .find_map(|event| match event {
            TraceEvent::OpenFrame { frame, .. }
                if frame.function_name == "native_identity" && frame.is_native =>
            {
                Some(frame.frame_id)
            }
            _ => None,
        })
        .unwrap();
    let native_return = events
        .iter()
        .find_map(|event| match event {
            TraceEvent::CloseFrame {
                frame_id, return_, ..
            } if *frame_id == native_frame_id => Some(return_.as_slice()),
            _ => None,
        })
        .unwrap();
    assert!(matches!(
        native_return,
        [TraceValue::ImmRef { snapshot, .. }]
            if snapshot.as_ref() == &SerializableMoveValue::U64(31)
    ));

    let immutable_loads = events
        .iter()
        .filter(|event| {
            matches!(
                event,
                TraceEvent::Effect(effect)
                    if matches!(
                        effect.as_ref(),
                        Effect::DataLoad(DataLoad {
                            ref_type: RefType::Imm,
                            snapshot: SerializableMoveValue::U64(31),
                            ..
                        })
                    )
            )
        })
        .count();
    assert!(immutable_loads >= 2);
}

#[cfg(feature = "tracing")]
fn publish_test_module(adapter: &mut InMemoryTestAdapter, body: &str) -> ModuleId {
    let code = format!(
        r#"
        module 0x{}::M {{
            {}
        }}
        "#,
        TEST_ADDR, body
    );
    let mut units = compile_units(&code).unwrap();
    assert_eq!(units.len(), 1);
    let module = as_module(units.pop().unwrap());
    adapter.insert_package_into_storage(
        StoredPackage::from_modules_for_testing(TEST_ADDR, vec![module]).unwrap(),
    );
    ModuleId::new(TEST_ADDR, Identifier::new("M").unwrap())
}

#[cfg(feature = "tracing")]
fn execute_with_trace(
    adapter: &InMemoryTestAdapter,
    module_id: &ModuleId,
    function_name: &str,
    args: Vec<Vec<u8>>,
) -> (ValueFrame, Vec<TraceEvent>) {
    let linkage = adapter.get_linkage_context(TEST_ADDR).unwrap();
    let mut vm = adapter.make_vm(linkage).unwrap();
    let mut trace = MoveTraceBuilder::new();
    let frame = ValueFrame::serialized_call(
        &mut vm,
        module_id,
        &Identifier::new(function_name).unwrap(),
        vec![],
        args,
        &mut UnmeteredGasMeter,
        Some(&mut trace),
        true,
    )
    .unwrap();
    let bytes = trace.into_trace().into_compressed_json_bytes();
    let events = MoveTraceReader::new(Cursor::new(bytes))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    (frame, events)
}

#[cfg(feature = "tracing")]
fn assert_no_trace_errors(events: &[TraceEvent]) {
    assert!(
        events.iter().all(|event| !matches!(
            event,
            TraceEvent::Effect(effect) if matches!(effect.as_ref(), Effect::ExecutionError(_))
        )),
        "trace contained execution errors: {events:#?}"
    );
}
