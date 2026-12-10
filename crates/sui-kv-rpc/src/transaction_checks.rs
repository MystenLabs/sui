// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! The checks a transaction must pass before `ExecuteTransaction` submits it, under the rules
//! validators apply.
//!
//! `ExecuteTransaction` checks a transaction before it submits it, as a fullnode does: it verifies
//! the transaction's user signatures, and then runs the validity checks that read no object state,
//! `SenderSignedData::validity_check`. Validators run both checks again, but a replica that
//! forwards a transaction every validator refuses spends a round trip on it, and validators'
//! traffic control charges the refusal to the replica's address rather than to the client's.
//!
//! The rules come from the system state in the served epoch's `epochs` row: the protocol config of
//! the epoch's protocol version, through [`SignatureVerificationParams`] for the signatures, which
//! validators build their rules from too, and the epoch's reference gas price and committee size
//! for the validity checks. A replica that still serves an epoch validators have ended refuses a
//! transaction whose expiration admits only the next epoch, as a fullnode that has not reached the
//! next epoch does. The state the signature rules read comes from the newest rows in BigTable: the
//! signers' `AddressAliases` objects, and the active JWKs of the authenticator state object, which
//! zkLogin signatures verify against. Validators read the same objects from their live state, so a
//! replica whose BigTable lags them can refuse a signature that relies on an alias or a JWK added
//! since. A fullnode that lags has the same gap.
//!
//! A fullnode also checks the transaction against its object state before it submits it: it runs
//! the deny-list checks, and it refuses an owned input older than the live version it holds.
//! kv-rpc leaves those refusals to validators. A fullnode skips its refusal for a transaction it
//! has executed, to answer with the effects it holds. kv-rpc holds no such effects, and validators
//! run the validity checks before they look for a transaction's effects, so kv-rpc refuses the
//! transaction as validators would.

use std::sync::Arc;
use std::sync::Mutex;

use futures::future::try_join;
use futures::future::try_join_all;
use mysten_common::ZipDebugEqIteratorExt;
use sui_core::signature_verifier::SignatureVerificationParams;
use sui_core::signature_verifier::signer_alias_set;
use sui_kvstore::tables::epochs;
use sui_protocol_config::ProtocolConfig;
use sui_rpc_api::RpcError;
use sui_types::SUI_AUTHENTICATOR_STATE_OBJECT_ID;
use sui_types::TypeTag;
use sui_types::address_alias::AddressAliases;
use sui_types::address_alias::address_aliases_object_id;
use sui_types::authenticator_state::AUTHENTICATOR_STATE_VERSION;
use sui_types::authenticator_state::ActiveJwk;
use sui_types::authenticator_state::AuthenticatorState;
use sui_types::authenticator_state::AuthenticatorStateInner;
use sui_types::base_types::SuiAddress;
use sui_types::committee::EpochId;
use sui_types::crypto::PublicKey;
use sui_types::digests::ChainIdentifier;
use sui_types::digests::ZKLoginInputsDigest;
use sui_types::dynamic_field::DynamicFieldKey;
use sui_types::dynamic_field::Field;
use sui_types::object::Object;
use sui_types::signature::GenericSignature;
use sui_types::signature_verification::VerifiedDigestCache;
use sui_types::signature_verification::verify_sender_signed_data_message_signatures;
use sui_types::sui_system_state::SuiSystemStateTrait;
use sui_types::sui_system_state::epoch_start_sui_system_state::EpochStartSystemStateTrait;
use sui_types::transaction::Transaction;
use sui_types::transaction::TransactionDataAPI;
use sui_types::transaction::TxValidityCheckContext;
use sui_types::transaction_driver_types::TransactionSubmissionError;

use crate::bigtable_client::BigTableClient;

/// Checks transactions as validators do in the epoch a request is served at.
pub(crate) struct TransactionChecker {
    chain_identifier: ChainIdentifier,
    /// The rules of the newest epoch a check has run in. A request served at an older epoch
    /// builds its rules again rather than replace these.
    latest: Mutex<Option<Arc<EpochRules>>>,
}

/// The rules of one epoch.
struct EpochRules {
    epoch: EpochId,
    protocol_config: ProtocolConfig,
    reference_gas_price: u64,
    committee_size: u32,
    params: SignatureVerificationParams,
    /// The zkLogin inputs verified in this epoch. A hit skips the proof and its JWK, which
    /// validators also cache for the epoch: JWKs expire only when an epoch ends.
    zklogin_inputs: Arc<VerifiedDigestCache<ZKLoginInputsDigest>>,
}

impl TransactionChecker {
    /// A checker for the chain `chain_identifier` names, which a transaction's `ValidDuring`
    /// expiration must name too.
    pub(crate) fn new(chain_identifier: ChainIdentifier) -> Self {
        Self {
            chain_identifier,
            latest: Mutex::new(None),
        }
    }

    /// Check `transaction` as validators running `epoch` check it, reading what the rules need
    /// through `client`: verify its user signatures, and then run its validity checks. A
    /// transaction validators would refuse is `InvalidArgument`, with the message a fullnode
    /// returns for it. A failed read fails the check rather than skip the rule that needed it.
    pub(crate) async fn check_transaction(
        &self,
        client: &BigTableClient,
        epoch: EpochId,
        transaction: &Transaction,
    ) -> Result<(), RpcError> {
        let rules = self.rules(client, epoch).await?;
        let data = transaction.data();
        let signers = data.intent_message().value.required_signers();

        let aliases = async {
            if rules.params.address_aliases_enabled() {
                try_join_all(
                    signers
                        .iter()
                        .map(|signer| address_aliases(client, *signer)),
                )
                .await
            } else {
                Ok(signers.iter().map(|_| None).collect())
            }
        };
        // Validators start each epoch with the authenticator state's JWKs only when the protocol
        // config enables JWK updates, and with none otherwise.
        let jwk_updates_enabled = rules.protocol_config.enable_jwk_consensus_updates();
        let jwks = async {
            if jwk_updates_enabled && data.tx_signatures().iter().any(may_hold_zklogin) {
                Ok(authenticator_state(client)
                    .await?
                    .map_or_else(Vec::new, |state| state.active_jwks))
            } else {
                Ok(vec![])
            }
        };
        let (aliases, jwks) = try_join(aliases, jwks).await?;

        let aliased_addresses = signers
            .iter()
            .zip_debug_eq(&aliases)
            .map(|(signer, aliases)| (*signer, signer_alias_set(*signer, aliases.as_ref())))
            .collect();
        let verify_params = rules.params.verify_params(
            jwks.into_iter()
                .map(|ActiveJwk { jwk_id, jwk, .. }| (jwk_id, jwk))
                .collect(),
        );
        verify_sender_signed_data_message_signatures(
            data,
            epoch,
            &verify_params,
            rules.zklogin_inputs.clone(),
            aliased_addresses,
        )
        .map_err(TransactionSubmissionError::InvalidUserSignature)?;

        if let Err(error) = data.validity_check(&TxValidityCheckContext {
            config: &rules.protocol_config,
            epoch,
            chain_identifier: self.chain_identifier,
            reference_gas_price: rules.reference_gas_price,
            committee_size: rules.committee_size,
        }) {
            let category = error.categorize();
            // A fullnode submits a transaction whose check fails with an error that a later
            // submission could pass, and leaves the answer to validators.
            if !category.is_submission_retriable() {
                return Err(TransactionSubmissionError::TransactionFailed {
                    category,
                    details: error.to_string(),
                }
                .into());
            }
        }
        Ok(())
    }

    /// The rules of `epoch`: the cached ones when `epoch` is the newest epoch a check has run in,
    /// and otherwise ones built from the system state in `epoch`'s `epochs` row.
    async fn rules(
        &self,
        client: &BigTableClient,
        epoch: EpochId,
    ) -> Result<Arc<EpochRules>, RpcError> {
        if let Some(rules) = self.cached_rules(epoch) {
            return Ok(rules);
        }

        let Some(system_state) = client
            .get_epochs_filtered(&[epoch], Some(&[epochs::col::SYSTEM_STATE]))
            .await?
            .pop()
            .and_then(|row| row.system_state)
        else {
            return Err(RpcError::new(
                tonic::Code::Internal,
                format!("epoch {epoch} has no system state"),
            ));
        };
        if system_state.epoch() != epoch {
            return Err(RpcError::new(
                tonic::Code::Internal,
                format!(
                    "the epochs row of epoch {epoch} holds the system state of epoch {}",
                    system_state.epoch()
                ),
            ));
        }
        let start_state = system_state.into_epoch_start_state();

        let chain = self.chain_identifier.chain();
        let version = start_state.protocol_version();
        let protocol_config = ProtocolConfig::get_for_version_if_supported(version, chain)
            .ok_or_else(|| {
                RpcError::new(
                    tonic::Code::Internal,
                    format!("protocol version {} is not supported", version.as_u64()),
                )
            })?;
        let rules = Arc::new(EpochRules {
            epoch,
            params: SignatureVerificationParams::new(&protocol_config, chain),
            protocol_config,
            reference_gas_price: start_state.reference_gas_price(),
            committee_size: start_state.get_sui_committee().num_members() as u32,
            zklogin_inputs: Arc::new(VerifiedDigestCache::new_empty()),
        });

        let mut latest = self.latest.lock().expect("epoch rules lock poisoned");
        match latest.as_ref() {
            // Another check built this epoch's rules first: share its zkLogin cache.
            Some(cached) if cached.epoch == epoch => Ok(cached.clone()),
            Some(cached) if cached.epoch > epoch => Ok(rules),
            _ => {
                *latest = Some(rules.clone());
                Ok(rules)
            }
        }
    }

    fn cached_rules(&self, epoch: EpochId) -> Option<Arc<EpochRules>> {
        self.latest
            .lock()
            .expect("epoch rules lock poisoned")
            .as_ref()
            .filter(|rules| rules.epoch == epoch)
            .cloned()
    }
}

/// Whether `signature` may hold a zkLogin signature, which alone needs the active JWKs.
fn may_hold_zklogin(signature: &GenericSignature) -> bool {
    let is_zklogin = |(key, _weight): &(PublicKey, _)| matches!(key, PublicKey::ZkLogin(_));
    match signature {
        GenericSignature::ZkLoginAuthenticator(_) => true,
        GenericSignature::MultiSig(multisig) => multisig.get_pk().pubkeys().iter().any(is_zklogin),
        GenericSignature::MultiSigLegacy(multisig) => {
            multisig.get_pk().pubkeys().iter().any(is_zklogin)
        }
        GenericSignature::Signature(_) | GenericSignature::PasskeyAuthenticator(_) => false,
    }
}

/// The `AddressAliases` object of `address`, from its newest row, or `None` when it has none.
pub(crate) async fn address_aliases(
    client: &BigTableClient,
    address: SuiAddress,
) -> Result<Option<AddressAliases>, RpcError> {
    let id = address_aliases_object_id(address).map_err(|error| {
        RpcError::new(
            tonic::Code::Internal,
            format!("failed to derive the address aliases object ID of {address}: {error}"),
        )
    })?;
    let Some(object) = client.get_latest_object(id).await? else {
        return Ok(None);
    };
    move_contents(&object, "address aliases").map(Some)
}

/// The inner state of the authenticator state object, from the newest rows of the object and of
/// the dynamic field that holds the inner state, or `None` on a chain without the object.
pub(crate) async fn authenticator_state(
    client: &BigTableClient,
) -> Result<Option<AuthenticatorStateInner>, RpcError> {
    let Some(object) = client
        .get_latest_object(SUI_AUTHENTICATOR_STATE_OBJECT_ID)
        .await?
    else {
        return Ok(None);
    };
    let outer: AuthenticatorState = move_contents(&object, "authenticator state")?;
    if outer.version != AUTHENTICATOR_STATE_VERSION {
        return Err(RpcError::new(
            tonic::Code::Internal,
            format!(
                "authenticator state version {} is not supported",
                outer.version
            ),
        ));
    }

    let inner_id = DynamicFieldKey(outer.id.id.bytes, outer.version, TypeTag::U64)
        .object_id()
        .map_err(|error| {
            RpcError::new(
                tonic::Code::Internal,
                format!("failed to derive the inner authenticator state ID: {error}"),
            )
        })?;
    let Some(inner) = client.get_latest_object(inner_id).await? else {
        return Err(RpcError::new(
            tonic::Code::Internal,
            format!("inner authenticator state {inner_id} not found"),
        ));
    };
    let field: Field<u64, AuthenticatorStateInner> =
        move_contents(&inner, "inner authenticator state")?;
    Ok(Some(field.value))
}

/// The contents of Move object `object`, deserialized as `T`. `what` names the object in errors.
fn move_contents<T: serde::de::DeserializeOwned>(
    object: &Object,
    what: &str,
) -> Result<T, RpcError> {
    let Some(move_object) = object.data.try_as_move() else {
        return Err(RpcError::new(
            tonic::Code::Internal,
            format!("{what} object {} is not a Move object", object.id()),
        ));
    };
    bcs::from_bytes(move_object.contents()).map_err(|error| {
        RpcError::new(
            tonic::Code::Internal,
            format!(
                "failed to deserialize {what} object {}: {error}",
                object.id()
            ),
        )
    })
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use nonempty::NonEmpty;
    use sui_kvstore::tables::objects;
    use sui_kvstore::testing::MockBigtableServer;
    use sui_protocol_config::Chain;
    use sui_protocol_config::ProtocolVersion;
    use sui_types::base_types::random_object_ref;
    use sui_types::crypto::AccountKeyPair;
    use sui_types::crypto::Signer;
    use sui_types::crypto::get_key_pair;
    use sui_types::digests::CheckpointDigest;
    use sui_types::dynamic_field::DynamicFieldInfo;
    use sui_types::id::UID;
    use sui_types::programmable_transaction_builder::ProgrammableTransactionBuilder;
    use sui_types::storage::ObjectKey;
    use sui_types::transaction::AllowedProposers;
    use sui_types::transaction::TransactionData;
    use sui_types::transaction::TransactionExpiration;
    use sui_types::transaction::TransactionKind;
    use sui_types::utils::get_zklogin_user_address;
    use sui_types::utils::make_transaction_data;
    use sui_types::utils::sign_zklogin_tx_with_default_proof;
    use sui_types::zk_login_util::DEFAULT_JWK_BYTES;

    use super::*;
    use crate::bigtable_client::Metrics;
    use crate::transaction_driver::tests::genesis_system_state;
    use crate::transaction_driver::tests::insert_epoch;
    use crate::transaction_driver::tests::system_state_running;
    use crate::v2::test_utils::framework_type;
    use crate::v2::test_utils::insert_address_aliases;
    use crate::v2::test_utils::insert_object;
    use crate::v2::test_utils::move_object;

    const MAX: u64 = ProtocolVersion::MAX.as_u64();

    /// A client of `mock`, limited as a request's client is.
    async fn client(mock: &MockBigtableServer) -> (BigTableClient, tokio::task::JoinHandle<()>) {
        let (addr, server) = mock.start().await.expect("start mock BigTable");
        let inner = sui_kvstore::BigTableClient::new_local(addr.to_string(), "test".into())
            .await
            .expect("connect to mock BigTable");
        let client = BigTableClient::new(inner, 8, Metrics::for_testing().0, "Test");
        (client, server)
    }

    /// A checker for a chain whose identifier is the default, as a test chain's is.
    fn checker() -> TransactionChecker {
        TransactionChecker::new(ChainIdentifier::default())
    }

    /// Write the `epochs` row of each `(epoch, protocol_version)` of `rows`, whose system state
    /// has the reference gas price and the two-validator committee of [`genesis_system_state`].
    async fn insert_epochs(mock: &MockBigtableServer, rows: &[(EpochId, u64)]) {
        let genesis = genesis_system_state();
        for (epoch, protocol_version) in rows {
            let state = system_state_running(&genesis, *epoch, *protocol_version);
            insert_epoch(mock, *epoch, &state).await;
        }
    }

    /// The newest protocol version for `Chain::Unknown` in which `enabled` is false.
    fn last_version_without(enabled: impl Fn(&ProtocolConfig) -> bool) -> u64 {
        (ProtocolVersion::MIN.as_u64()..=MAX)
            .rev()
            .find(|version| {
                !enabled(&ProtocolConfig::get_for_version(
                    (*version).into(),
                    Chain::Unknown,
                ))
            })
            .expect("a version without the feature")
    }

    /// `data` signed by each of `signers`.
    fn signed(data: &TransactionData, signers: &[&AccountKeyPair]) -> Transaction {
        let signers: Vec<&dyn Signer<_>> = signers.iter().map(|key| *key as _).collect();
        Transaction::from_data_and_signer(data.clone(), signers)
    }

    /// Write the authenticator state object at `version`, with `active_jwks` in its inner state.
    async fn insert_authenticator_state(
        mock: &MockBigtableServer,
        version: u64,
        active_jwks: Vec<ActiveJwk>,
    ) {
        let outer = bcs::to_bytes(&AuthenticatorState {
            id: UID::new(SUI_AUTHENTICATOR_STATE_OBJECT_ID),
            version: AUTHENTICATOR_STATE_VERSION,
        })
        .unwrap();
        insert_object(
            mock,
            &move_object(
                SUI_AUTHENTICATOR_STATE_OBJECT_ID,
                version,
                framework_type("authenticator_state", "AuthenticatorState"),
                outer,
            ),
        )
        .await;

        let inner_id = DynamicFieldKey(
            SUI_AUTHENTICATOR_STATE_OBJECT_ID,
            AUTHENTICATOR_STATE_VERSION,
            TypeTag::U64,
        )
        .object_id()
        .unwrap();
        let inner = bcs::to_bytes(&Field {
            id: UID::new(inner_id),
            name: AUTHENTICATOR_STATE_VERSION,
            value: AuthenticatorStateInner {
                version: AUTHENTICATOR_STATE_VERSION,
                active_jwks,
            },
        })
        .unwrap();
        let inner_type = DynamicFieldInfo::dynamic_field_type(
            TypeTag::U64,
            TypeTag::Struct(Box::new(framework_type(
                "authenticator_state",
                "AuthenticatorStateInner",
            ))),
        );
        insert_object(mock, &move_object(inner_id, version, inner_type, inner)).await;
    }

    /// The Twitch JWK the default zkLogin proof of `sui_types::utils` verifies against.
    fn twitch_jwk() -> ActiveJwk {
        let keys: serde_json::Value = serde_json::from_slice(DEFAULT_JWK_BYTES).unwrap();
        let key = &keys["keys"][0];
        ActiveJwk {
            jwk_id: serde_json::from_value(serde_json::json!({
                "iss": "https://id.twitch.tv/oauth2",
                "kid": key["kid"],
            }))
            .unwrap(),
            jwk: serde_json::from_value(key.clone()).unwrap(),
            epoch: 0,
        }
    }

    /// An expiration that limits a transaction to `epoch` on `chain`, and to the members at
    /// `proposers` of the epoch's committee if it names any.
    fn validity(
        epoch: EpochId,
        chain: ChainIdentifier,
        proposers: &[u32],
    ) -> TransactionExpiration {
        TransactionExpiration::Validity {
            min_epoch: Some(epoch),
            max_epoch: Some(epoch),
            min_timestamp: None,
            max_timestamp: None,
            chain,
            nonce: 0,
            allowed_proposers: NonEmpty::from_slice(proposers)
                .map(|proposers| AllowedProposers { epoch, proposers }),
        }
    }

    fn assert_invalid_signature(result: Result<(), RpcError>, expected: &str) {
        let status = tonic::Status::from(result.expect_err("the signature check passed"));
        assert_eq!(status.code(), tonic::Code::InvalidArgument, "{status:?}");
        assert!(
            status.message().starts_with("Invalid user signature: ")
                && status.message().contains(expected),
            "expected {expected:?}: {status:?}"
        );
    }

    /// A transaction needs a signature from each required signer, the sender and a sponsor that
    /// pays its gas, and nothing else.
    #[tokio::test]
    async fn each_required_signer_must_sign() {
        let mock = MockBigtableServer::new();
        insert_epochs(&mock, &[(1, MAX)]).await;
        let (client, _server) = client(&mock).await;
        let checker = checker();
        let (sender, sender_key): (_, AccountKeyPair) = get_key_pair();
        let (sponsor, sponsor_key): (_, AccountKeyPair) = get_key_pair();
        let (_, other_key): (_, AccountKeyPair) = get_key_pair();

        let own_gas = make_transaction_data(sender);
        checker
            .check_transaction(&client, 1, &signed(&own_gas, &[&sender_key]))
            .await
            .unwrap();
        assert_invalid_signature(
            checker
                .check_transaction(&client, 1, &signed(&own_gas, &[&other_key]))
                .await,
            &sender.to_string(),
        );

        let sponsored = TransactionData::new_programmable_allow_sponsor(
            sender,
            vec![random_object_ref()],
            ProgrammableTransactionBuilder::new().finish(),
            1_000_000,
            1,
            sponsor,
        );
        checker
            .check_transaction(
                &client,
                1,
                &signed(&sponsored, &[&sender_key, &sponsor_key]),
            )
            .await
            .unwrap();
        assert_invalid_signature(
            checker
                .check_transaction(&client, 1, &signed(&sponsored, &[&sender_key]))
                .await,
            "Expect 2 signer signatures but got 1",
        );
        assert_invalid_signature(
            checker
                .check_transaction(&client, 1, &signed(&sponsored, &[&sender_key, &other_key]))
                .await,
            &sponsor.to_string(),
        );
    }

    /// Under a protocol version with address aliases, an address with an `AddressAliases` object
    /// signs only through the aliases it lists. Under one without, the object is ignored.
    #[tokio::test]
    async fn an_address_signs_through_its_aliases_when_the_protocol_has_them() {
        let without_aliases = last_version_without(ProtocolConfig::address_aliases);
        let mock = MockBigtableServer::new();
        insert_epochs(&mock, &[(1, without_aliases), (2, MAX)]).await;
        let (sender, sender_key): (_, AccountKeyPair) = get_key_pair();
        let (alias, alias_key): (_, AccountKeyPair) = get_key_pair();
        insert_address_aliases(&mock, sender, vec![alias]).await;
        let (client, _server) = client(&mock).await;
        let checker = checker();
        let data = make_transaction_data(sender);
        let by_sender = signed(&data, &[&sender_key]);
        let by_alias = signed(&data, &[&alias_key]);

        checker
            .check_transaction(&client, 2, &by_alias)
            .await
            .unwrap();
        assert_invalid_signature(
            checker.check_transaction(&client, 2, &by_sender).await,
            &alias.to_string(),
        );

        checker
            .check_transaction(&client, 1, &by_sender)
            .await
            .unwrap();
        assert_invalid_signature(
            checker.check_transaction(&client, 1, &by_alias).await,
            &sender.to_string(),
        );
    }

    /// A zkLogin signature verifies against the active JWKs of the authenticator state, and only
    /// under a protocol version with JWK updates, as validators load JWKs only then. A proof
    /// verified in an epoch stays verified for the rest of it, as on validators, and is verified
    /// again in the next.
    #[tokio::test]
    async fn zklogin_verifies_against_the_authenticator_states_jwks() {
        let without_jwk_updates =
            last_version_without(ProtocolConfig::enable_jwk_consensus_updates);
        let mock = MockBigtableServer::new();
        insert_epochs(&mock, &[(1, without_jwk_updates), (2, MAX), (3, MAX)]).await;
        let (client, _server) = client(&mock).await;
        let checker = checker();
        let (_, transaction, _) = sign_zklogin_tx_with_default_proof(
            make_transaction_data(get_zklogin_user_address()),
            false,
        );

        assert_invalid_signature(
            checker.check_transaction(&client, 2, &transaction).await,
            "JWK not found",
        );

        insert_authenticator_state(&mock, 5, vec![twitch_jwk()]).await;
        assert_invalid_signature(
            checker.check_transaction(&client, 1, &transaction).await,
            "JWK not found",
        );
        checker
            .check_transaction(&client, 2, &transaction)
            .await
            .unwrap();

        insert_authenticator_state(&mock, 6, vec![]).await;
        checker
            .check_transaction(&client, 2, &transaction)
            .await
            .unwrap();
        assert_invalid_signature(
            checker.check_transaction(&client, 3, &transaction).await,
            "JWK not found",
        );
    }

    /// A transaction whose signatures verify is refused when it fails the validity checks of the
    /// served epoch, which read the epoch's protocol config, reference gas price, and committee,
    /// and the chain's identifier, with the status and message a fullnode refuses it with.
    #[tokio::test]
    async fn refuses_a_transaction_that_fails_the_served_epochs_validity_checks() {
        let without_proposers = last_version_without(ProtocolConfig::allowed_proposers);
        let reference_gas_price = genesis_system_state().reference_gas_price();
        let mock = MockBigtableServer::new();
        insert_epochs(&mock, &[(1, MAX), (2, MAX), (3, without_proposers)]).await;
        let (client, _server) = client(&mock).await;
        let chain = ChainIdentifier::from(CheckpointDigest::random());
        let checker = TransactionChecker::new(chain);
        let (sender, key): (_, AccountKeyPair) = get_key_pair();
        let expiring = |expiration| {
            let mut data = make_transaction_data(sender);
            *data.expiration_mut() = expiration;
            data
        };
        let paid_from_address_balance = |price| {
            let mut data = expiring(validity(1, chain, &[]));
            *data.kind_mut() = TransactionKind::ProgrammableTransaction(
                ProgrammableTransactionBuilder::new().finish(),
            );
            let gas = data.gas_data_mut();
            gas.payment = vec![];
            gas.price = price;
            gas.budget = 1_000 * reference_gas_price;
            data
        };
        let mut system = make_transaction_data(sender);
        *system.kind_mut() = TransactionKind::EndOfEpochTransaction(vec![]);

        for (case, epoch, data, refusal) in [
            (
                "expiring in its epoch",
                1,
                expiring(TransactionExpiration::Epoch(1)),
                None,
            ),
            (
                "expired",
                2,
                expiring(TransactionExpiration::Epoch(1)),
                Some("Transaction Expired".to_owned()),
            ),
            (
                "valid on the chain",
                1,
                expiring(validity(1, chain, &[1])),
                None,
            ),
            (
                "valid on another chain",
                1,
                expiring(validity(1, ChainIdentifier::default(), &[])),
                Some(format!("does not match network chain ID {chain:?}")),
            ),
            (
                "proposed by a validator outside the committee",
                1,
                expiring(validity(1, chain, &[2])),
                Some("contains index 2, but the committee has 2 members".to_owned()),
            ),
            (
                "naming proposers before the protocol allows them",
                3,
                expiring(validity(3, chain, &[1])),
                Some("Restricting the proposers of a transaction is not supported".to_owned()),
            ),
            (
                "paid from an address balance at the reference gas price",
                1,
                paid_from_address_balance(reference_gas_price),
                None,
            ),
            (
                "paid from an address balance under the reference gas price",
                1,
                paid_from_address_balance(reference_gas_price - 1),
                Some(format!(
                    "under reference gas price (RGP) {reference_gas_price}"
                )),
            ),
            (
                "a system transaction",
                1,
                system,
                Some("SenderSignedData must not contain system transaction".to_owned()),
            ),
        ] {
            let result = checker
                .check_transaction(&client, epoch, &signed(&data, &[&key]))
                .await;
            match refusal {
                None => result.unwrap_or_else(|error| panic!("{case}: {error:?}")),
                Some(refusal) => {
                    let status = tonic::Status::from(result.expect_err(case));
                    assert_eq!(
                        status.code(),
                        tonic::Code::InvalidArgument,
                        "{case}: {status:?}"
                    );
                    assert!(status.message().contains(&refusal), "{case}: {status:?}");
                }
            }
        }
    }

    /// The rules need the epoch's own system state, and this binary must support the protocol
    /// version it records.
    #[tokio::test]
    async fn refuses_an_epoch_without_a_system_state_this_binary_supports() {
        let mock = MockBigtableServer::new();
        insert_epochs(&mock, &[(2, MAX + 1)]).await;
        insert_epoch(
            &mock,
            3,
            &system_state_running(&genesis_system_state(), 4, MAX),
        )
        .await;
        let (client, _server) = client(&mock).await;
        let checker = checker();
        let (sender, key): (_, AccountKeyPair) = get_key_pair();
        let transaction = signed(&make_transaction_data(sender), &[&key]);

        for (epoch, message) in [
            (1, "epoch 1 has no system state".to_owned()),
            (2, format!("protocol version {} is not supported", MAX + 1)),
            (
                3,
                "the epochs row of epoch 3 holds the system state of epoch 4".to_owned(),
            ),
        ] {
            let status = tonic::Status::from(
                checker
                    .check_transaction(&client, epoch, &transaction)
                    .await
                    .unwrap_err(),
            );
            assert_eq!(status.code(), tonic::Code::Internal, "{status:?}");
            assert_eq!(status.message(), message);
        }
    }

    /// A read the rules need that fails, fails the check rather than skip the rule.
    #[tokio::test]
    async fn a_failed_read_fails_the_check() {
        let (sender, key): (_, AccountKeyPair) = get_key_pair();
        let by_key = signed(&make_transaction_data(sender), &[&key]);
        let (_, zklogin, _) = sign_zklogin_tx_with_default_proof(
            make_transaction_data(get_zklogin_user_address()),
            false,
        );
        let address_aliases = ObjectKey(address_aliases_object_id(sender).unwrap(), 2.into());
        let authenticator_state = ObjectKey(SUI_AUTHENTICATOR_STATE_OBJECT_ID, 2.into());

        for (transaction, corrupt) in [(by_key, address_aliases), (zklogin, authenticator_state)] {
            let mock = MockBigtableServer::new();
            insert_epochs(&mock, &[(1, MAX)]).await;
            mock.insert_row(
                objects::NAME,
                objects::encode_key(&corrupt),
                [(objects::col::OBJECT, Bytes::from_static(b"not an object"))],
            )
            .await;
            let (client, _server) = client(&mock).await;

            let status = tonic::Status::from(
                checker()
                    .check_transaction(&client, 1, &transaction)
                    .await
                    .unwrap_err(),
            );
            assert_eq!(
                status.code(),
                tonic::Code::Internal,
                "{corrupt:?}: {status:?}"
            );
        }
    }

    /// Checks in the newest epoch seen reuse its rules, and a check in an older epoch builds its
    /// own without replacing them.
    #[tokio::test]
    async fn reads_each_epochs_system_state_once_while_it_is_the_newest() {
        let mock = MockBigtableServer::new();
        insert_epochs(&mock, &[(1, MAX), (2, MAX)]).await;
        let (client, _server) = client(&mock).await;
        let checker = checker();
        let (sender, key): (_, AccountKeyPair) = get_key_pair();
        let transaction = signed(&make_transaction_data(sender), &[&key]);
        let epoch_reads = || async {
            mock.read_rows_calls()
                .await
                .iter()
                .filter(|call| call.table == epochs::NAME)
                .count()
        };

        for (epoch, reads) in [(1, 1), (1, 1), (2, 2), (2, 2), (1, 3), (2, 3), (1, 4)] {
            checker
                .check_transaction(&client, epoch, &transaction)
                .await
                .unwrap();
            assert_eq!(epoch_reads().await, reads, "after a check in epoch {epoch}");
        }
    }
}
