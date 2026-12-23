// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::{
    SUI_FRAMEWORK_ADDRESS, SUI_SYSTEM_STATE_OBJECT_ID,
    base_types::ObjectID,
    derived_object,
    dynamic_field::{
        DynamicFieldObject, derive_dynamic_field_id, get_dynamic_field_object_from_store,
    },
    error::{SuiErrorKind, SuiResult},
    id::UID,
    storage::ObjectStore,
};
use move_core_types::{
    ident_str,
    language_storage::{StructTag, TypeTag},
};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
struct ZkLoginGuardianState {
    _id: UID,
    version: u64,
}

#[derive(Serialize, Deserialize)]
struct ZkLoginGuardianStateV1 {
    active_enclave_public_keys: Vec<Option<Vec<u8>>>,
}

#[derive(Clone, Debug)]
pub struct GuardianSnapshot {
    pub active_enclave_public_keys: Vec<Option<Vec<u8>>>,
}

pub fn guardian_object_id() -> ObjectID {
    let key = StructTag {
        address: SUI_FRAMEWORK_ADDRESS,
        module: ident_str!("zklogin_guardian").to_owned(),
        name: ident_str!("GuardianStateKey").to_owned(),
        type_params: vec![],
    };
    // Move encodes an empty struct as a single false field.
    derived_object::derive_object_id(SUI_SYSTEM_STATE_OBJECT_ID, &key.into(), &[0])
        .expect("static guardian key")
}

/// Registry wrapper and V1 dynamic field for clients fetching a snapshot over RPC.
pub fn guardian_object_ids() -> [ObjectID; 2] {
    let id = guardian_object_id();
    let child = derive_dynamic_field_id(id, &TypeTag::U64, &1u64.to_le_bytes())
        .expect("static guardian field key");
    [id, child]
}

impl GuardianSnapshot {
    pub(crate) fn active_key(&self, index: u8) -> SuiResult<&[u8]> {
        self.active_enclave_public_keys
            .get(index as usize)
            .and_then(Option::as_deref)
            .ok_or_else(|| {
                SuiErrorKind::InvalidSignature {
                    error: "inactive guardian key".into(),
                }
                .into()
            })
    }

    pub fn load(store: &dyn ObjectStore) -> SuiResult<Self> {
        let id = guardian_object_id();
        let object = store
            .get_object(&id)
            .ok_or_else(|| SuiErrorKind::InvalidSignature {
                error: "missing guardian registry".into(),
            })?;
        let state = object
            .to_rust::<ZkLoginGuardianState>()
            .filter(|s| s.version == 1)
            .ok_or_else(|| {
                SuiErrorKind::DynamicFieldReadError("unsupported guardian registry".into())
            })?;
        let child = get_dynamic_field_object_from_store(store, id, &state.version)?;
        // An aborted transaction can advance the shared wrapper alone. A newer
        // child, however, means a key change raced the wrapper read.
        if child.version() > object.version() {
            return Err(SuiErrorKind::DynamicFieldReadError(
                "guardian registry changed during verification".into(),
            )
            .into());
        }
        let inner = DynamicFieldObject::<u64>::new(child).load_value::<ZkLoginGuardianStateV1>()?;
        Ok(Self {
            active_enclave_public_keys: inner.active_enclave_public_keys,
        })
    }
}
