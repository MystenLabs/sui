// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use better_any::{Tid, TidAble};
use fastcrypto::hash::HashFunction;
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
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};
use sui_types::{
    base_types::{ObjectID, SuiAddress, TxContext},
    committee::EpochId,
    crypto::DefaultHash,
    digests::TransactionDigest,
};

// TransactionContext is a wrapper around TxContext that is exposed to NativeContextExtensions
// in order to provide transaction context information to Move native functions.
// Holds a Rc<RefCell<TxContext>> to allow for mutation of the TxContext.
#[derive(Tid)]
pub struct TransactionContext {
    pub(crate) tx_context: Rc<RefCell<TxContext>>,
    // Holds the digest values that `borrow_digest` returns references to.
    heap: BaseHeap,
    // Location of the current digest in `heap`, set by the first call to `borrow_digest`.
    digest: Option<BaseHeapId>,
    // `Some` only in Move unit tests.
    test_tx_hashes: Option<TestTxHashes>,
}

// Digests in the current Move unit test. A digest is used once a `TxContext` has it, and is only
// reserved if `unique_tx_hash` returned it.
#[derive(Default)]
struct TestTxHashes(BTreeMap<Vec<u8>, /* used */ bool>);

impl TestTxHashes {
    /// Marks `tx_hash` as used. Returns false if it was already used.
    fn register(&mut self, tx_hash: Vec<u8>) -> bool {
        self.0.insert(tx_hash, /* used */ true) != Some(true)
    }

    /// Reserves `tx_hash`. Returns false if it was already used or reserved.
    fn reserve(&mut self, tx_hash: &[u8]) -> bool {
        if self.0.contains_key(tx_hash) {
            return false;
        }
        self.0.insert(tx_hash.to_vec(), /* used */ false);
        true
    }
}

impl NativeExtensionMarker<'_> for TransactionContext {}

impl TransactionContext {
    pub fn new(tx_context: Rc<RefCell<TxContext>>) -> Self {
        Self {
            tx_context,
            heap: BaseHeap::new(),
            digest: None,
            test_tx_hashes: None,
        }
    }

    pub fn new_for_testing(tx_context: Rc<RefCell<TxContext>>) -> Self {
        Self {
            tx_context,
            heap: BaseHeap::new(),
            digest: None,
            test_tx_hashes: Some(TestTxHashes::default()),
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
        self.check_test_only("replace")?;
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

    /// Records `tx_hash` as used by a `TxContext`. Returns false if it was already used.
    pub fn register_tx_hash(&mut self, tx_hash: Vec<u8>) -> PartialVMResult<bool> {
        let test_tx_hashes = self.test_tx_hashes("register_tx_hash")?;
        Ok(test_tx_hashes.register(tx_hash))
    }

    /// Returns `tx_hash` if it is neither used nor reserved, and a new deterministic digest
    /// otherwise. Reserves the result.
    pub fn unique_tx_hash(&mut self, tx_hash: Vec<u8>) -> PartialVMResult<Vec<u8>> {
        let test_tx_hashes = self.test_tx_hashes("unique_tx_hash")?;
        let is_available = test_tx_hashes.reserve(&tx_hash);
        if is_available {
            return Ok(tx_hash);
        }
        // The number of digests grows with each new digest, which makes retries rare.
        let mut counter = test_tx_hashes.0.len() as u64;
        loop {
            let mut hasher = DefaultHash::default();
            hasher.update(&tx_hash);
            hasher.update(counter.to_le_bytes());
            let candidate = hasher.finalize().digest.to_vec();
            // A test can pass a previously generated digest to `register_tx_hash`.
            let is_available = test_tx_hashes.reserve(&candidate);
            if is_available {
                return Ok(candidate);
            }
            let Some(next_counter) = counter.checked_add(1) else {
                return Err(partial_vm_error!(
                    UNKNOWN_INVARIANT_VIOLATION_ERROR,
                    "overflow when generating a unique tx hash"
                ));
            };
            counter = next_counter;
        }
    }

    /// Returns an error if this context was not created with `new_for_testing`.
    fn check_test_only(&self, function: &str) -> PartialVMResult<()> {
        if self.test_tx_hashes.is_none() {
            return Err(partial_vm_error!(
                UNKNOWN_INVARIANT_VIOLATION_ERROR,
                "`{function}` called on a non testing scenario"
            ));
        }
        Ok(())
    }

    /// Returns the digests used by the current Move unit test, and an error outside of one.
    fn test_tx_hashes(&mut self, function: &str) -> PartialVMResult<&mut TestTxHashes> {
        let Some(test_tx_hashes) = self.test_tx_hashes.as_mut() else {
            return Err(partial_vm_error!(
                UNKNOWN_INVARIANT_VIOLATION_ERROR,
                "`{function}` called on a non testing scenario"
            ));
        };
        Ok(test_tx_hashes)
    }
}
