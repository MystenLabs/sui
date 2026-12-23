// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::{
    SUI_FRAMEWORK_ADDRESS, SUI_SYSTEM_STATE_OBJECT_ID,
    base_types::ObjectID,
    crypto::DefaultHash,
    derived_object,
    digests::ZkLoginGuardianKeysDigest,
    dynamic_field::{DynamicFieldObject, derive_dynamic_field_id},
    error::{SuiErrorKind, SuiResult},
    storage::ObjectStore,
};
use fastcrypto::hash::HashFunction;
use move_core_types::{
    ident_str,
    language_storage::{StructTag, TypeTag},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Move's `ZkLoginGuardianStateV1` dynamic field value.
#[derive(Clone, Debug, Serialize, Deserialize)]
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

/// V1 is the only registry layout. Revisit the field selection before a schema upgrade.
pub fn guardian_field_id() -> ObjectID {
    derive_dynamic_field_id(guardian_object_id(), &TypeTag::U64, &1u64.to_le_bytes())
        .expect("static guardian field key")
}

impl GuardianSnapshot {
    /// Commit to each referenced slot and its flagged key in ascending slot order.
    /// BCS frames variable-length keys so the pairs have an unambiguous encoding.
    pub fn keys_digest(&self, indices: &BTreeSet<u8>) -> SuiResult<ZkLoginGuardianKeysDigest> {
        let mut hash = DefaultHash::default();
        hash.update(b"Sui zkLogin guardian keys");
        for &index in indices {
            let key = self.active_key(index)?;
            bcs::serialize_into(&mut hash, &(index, key))
                .expect("registry key has a BCS representation");
        }
        Ok(ZkLoginGuardianKeysDigest::new(hash.finalize().digest))
    }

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
        let field = store.get_object(&guardian_field_id()).ok_or_else(|| {
            SuiErrorKind::InvalidSignature {
                error: "missing guardian registry".into(),
            }
        })?;
        DynamicFieldObject::<u64>::new(field).load_value()
    }
}
