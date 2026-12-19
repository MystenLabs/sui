// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::{
    SUI_FRAMEWORK_ADDRESS, SUI_SYSTEM_STATE_OBJECT_ID,
    base_types::{ObjectID, SequenceNumber},
    derived_object,
    dynamic_field::{DynamicFieldObject, get_dynamic_field_object_from_store},
    error::{SuiErrorKind, SuiResult},
    id::UID,
    storage::ObjectStore,
};
use move_core_types::{ident_str, language_storage::StructTag};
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
    pub version: SequenceNumber,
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

impl GuardianSnapshot {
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
        let child_version = child.version();
        // An aborted transaction can advance the shared wrapper alone. A newer
        // child, however, means a key change raced the wrapper read.
        if child_version > object.version() {
            return Err(SuiErrorKind::DynamicFieldReadError(
                "guardian registry changed during verification".into(),
            )
            .into());
        }
        let inner = DynamicFieldObject::<u64>::new(child).load_value::<ZkLoginGuardianStateV1>()?;
        Ok(Self {
            // Use the inner dynamic field's version so unauthorized transactions
            // that bump only the shared wrapper cannot invalidate pending claims.
            version: child_version,
            active_enclave_public_keys: inner.active_enclave_public_keys,
        })
    }
}
