// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use better_any::{Tid, TidAble};
use move_binary_format::errors::PartialVMResult;
use move_binary_format::partial_vm_error;
use move_core_types::account_address::AccountAddress;
use move_vm_runtime::{
    execution::{
        interpreter::locals::{BaseHeap, BaseHeapId},
        values::Value,
    },
    natives::extensions::NativeExtensionMarker,
};
use std::{cell::RefCell, rc::Rc};
use sui_types::{
    base_types::{ObjectID, SuiAddress, TxContext},
    committee::EpochId,
    digests::TransactionDigest,
};

// TransactionContext is a wrapper around TxContext that is exposed to NativeContextExtensions
// in order to provide transaction context information to Move native functions.
// Holds a Rc<RefCell<TxContext>> to allow for mutation of the TxContext.
#[derive(Tid)]
pub struct TransactionContext {
    pub(crate) tx_context: Rc<RefCell<TxContext>>,
    test_only: bool,
    // Holds the digest values that `borrow_digest` returns references to.
    heap: BaseHeap,
    // Location of the current digest in `heap`, set by the first call to `borrow_digest`.
    digest: Option<BaseHeapId>,
}

impl NativeExtensionMarker<'_> for TransactionContext {}

impl TransactionContext {
    pub fn new(tx_context: Rc<RefCell<TxContext>>) -> Self {
        Self {
            tx_context,
            test_only: false,
            heap: BaseHeap::new(),
            digest: None,
        }
    }

    pub fn new_for_testing(tx_context: Rc<RefCell<TxContext>>) -> Self {
        Self {
            tx_context,
            test_only: true,
            heap: BaseHeap::new(),
            digest: None,
        }
    }

    pub fn sender(&self) -> SuiAddress {
        self.tx_context.borrow().sender()
    }

    pub fn epoch(&self) -> EpochId {
        self.tx_context.borrow().epoch()
    }

    pub fn epoch_timestamp_ms(&self) -> u64 {
        self.tx_context.borrow().epoch_timestamp_ms()
    }

    pub fn digest(&self) -> TransactionDigest {
        self.tx_context.borrow().digest()
    }

    /// Returns a Move reference, of type `&vector<u8>`, to the digest.
    pub fn borrow_digest(&mut self) -> PartialVMResult<Value> {
        if let Some(digest) = self.digest {
            return self.heap.borrow_loc(digest);
        }

        let digest = Value::vector_u8(self.digest().into_inner());
        let (id, digest_ref) = self.heap.allocate_and_borrow_loc(digest)?;
        self.digest = Some(id);
        Ok(digest_ref)
    }

    pub fn sponsor(&self) -> Option<SuiAddress> {
        self.tx_context.borrow().sponsor()
    }

    pub fn rgp(&self) -> u64 {
        self.tx_context.borrow().rgp()
    }

    pub fn gas_price(&self) -> u64 {
        self.tx_context.borrow().gas_price()
    }

    pub fn gas_budget(&self) -> u64 {
        self.tx_context.borrow().gas_budget()
    }

    pub fn ids_created(&self) -> u64 {
        self.tx_context.borrow().ids_created()
    }

    pub fn fresh_id(&self) -> ObjectID {
        self.tx_context.borrow_mut().fresh_id()
    }

    //
    // Test only function
    //
    pub fn replace(
        &mut self,
        sender: AccountAddress,
        tx_hash: Vec<u8>,
        epoch: u64,
        epoch_timestamp_ms: u64,
        ids_created: u64,
        rgp: u64,
        gas_price: u64,
        gas_budget: u64,
        sponsor: Option<AccountAddress>,
    ) -> PartialVMResult<()> {
        if !self.test_only {
            return Err(partial_vm_error!(
                UNKNOWN_INVARIANT_VIOLATION_ERROR,
                "`replace` called on a non testing scenario"
            ));
        }
        self.tx_context.borrow_mut().replace(
            sender,
            tx_hash,
            epoch,
            epoch_timestamp_ms,
            ids_created,
            rgp,
            gas_price,
            gas_budget,
            sponsor,
        );
        // We do not touch the BaseHeap, so references from earlier `borrow_digest` calls keep the
        // previous digest.
        self.digest = None;
        Ok(())
    }
}
