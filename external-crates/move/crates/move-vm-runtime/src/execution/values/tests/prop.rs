// Copyright (c) Mysten Labs, Inc.
// Copyright (c) The Diem Core Contributors
// Copyright (c) The Move Contributors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use move_core_types::runtime_value::{MoveEnumLayout, MoveStructLayout};
use proptest::{collection::vec, prelude::*};

pub fn value_strategy_with_layout(layout: &MoveTypeLayout) -> impl Strategy<Value = Value> + use<> {
    use MoveTypeLayout as L;

    match layout {
        L::U8 => any::<u8>().prop_map(Value::u8).boxed(),
        L::U16 => any::<u16>().prop_map(Value::u16).boxed(),
        L::U32 => any::<u32>().prop_map(Value::u32).boxed(),
        L::U64 => any::<u64>().prop_map(Value::u64).boxed(),
        L::U128 => any::<u128>().prop_map(Value::u128).boxed(),
        L::U256 => any::<u256::U256>().prop_map(Value::u256).boxed(),
        L::Bool => any::<bool>().prop_map(Value::bool).boxed(),
        L::Address => any::<AccountAddress>().prop_map(Value::address).boxed(),
        L::Signer => any::<AccountAddress>().prop_map(Value::signer).boxed(),
        L::Vector(layout) => match &**layout {
            L::U8 => vec(any::<u8>(), 0..10).prop_map(Value::vector_u8).boxed(),
            L::U16 => vec(any::<u16>(), 0..10).prop_map(Value::vector_u16).boxed(),
            L::U32 => vec(any::<u32>(), 0..10).prop_map(Value::vector_u32).boxed(),
            L::U64 => vec(any::<u64>(), 0..10).prop_map(Value::vector_u64).boxed(),
            L::U128 => vec(any::<u128>(), 0..10)
                .prop_map(Value::vector_u128)
                .boxed(),
            L::U256 => vec(any::<u256::U256>(), 0..10)
                .prop_map(Value::vector_u256)
                .boxed(),
            L::Bool => vec(any::<bool>(), 0..10)
                .prop_map(Value::vector_bool)
                .boxed(),
            L::Address => vec(any::<AccountAddress>(), 0..10)
                .prop_map(Value::vector_address)
                .boxed(),
            layout => vec(value_strategy_with_layout(layout), 0..10)
                .prop_map(|values| Value::generic_vector(values.into_iter().map(MemBox::new)))
                .boxed(),
        },
        L::Struct(layout) => layout
            .fields()
            .iter()
            .map(value_strategy_with_layout)
            .collect::<Vec<_>>()
            .prop_map(Value::make_struct)
            .boxed(),
        L::Enum(layout) => {
            let MoveEnumLayout(variants) = &**layout;
            let strategies: Vec<_> = variants
                .iter()
                .enumerate()
                .map(|(tag, fields)| {
                    let tag = u16::try_from(tag).unwrap_or_else(|_| std::process::abort());
                    fields
                        .iter()
                        .map(value_strategy_with_layout)
                        .collect::<Vec<_>>()
                        .prop_map(move |values| Value::make_variant(tag, values))
                        .boxed()
                })
                .collect();
            proptest::strategy::Union::new(strategies).boxed()
        }
    }
}

pub fn layout_strategy() -> impl Strategy<Value = MoveTypeLayout> {
    use MoveTypeLayout as L;

    let leaf = prop_oneof![
        Just(L::U8),
        Just(L::U16),
        Just(L::U32),
        Just(L::U64),
        Just(L::U128),
        Just(L::U256),
        Just(L::Bool),
        Just(L::Address),
        Just(L::Signer),
    ];

    leaf.prop_recursive(8, 32, 2, |inner| {
        prop_oneof![
            inner.clone().prop_map(|layout| L::Vector(Box::new(layout))),
            vec(inner.clone(), 0..3)
                .prop_map(|fields| L::Struct(Box::new(MoveStructLayout::new(fields)))),
            vec(vec(inner, 0..3), 1..4)
                .prop_map(|variants| L::Enum(Box::new(MoveEnumLayout(Box::new(variants))))),
        ]
    })
}

pub fn layout_and_value_strategy() -> impl Strategy<Value = (MoveTypeLayout, Value)> {
    layout_strategy().no_shrink().prop_flat_map(|layout| {
        let value = value_strategy_with_layout(&layout);
        (Just(layout), value)
    })
}
