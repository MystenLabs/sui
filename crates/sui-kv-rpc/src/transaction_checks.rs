// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! User signature checks, under the rules validators apply.
//!
//! `ExecuteTransaction` verifies a transaction's user signatures before it submits the
//! transaction, as a fullnode does. Validators verify them again, but a replica that forwards a
//! transaction every validator refuses spends a round trip on it, and validators' traffic control
//! charges the refusal to the replica's address rather than to the client's.
//!
//! The rules come from the protocol config of the served epoch, through
//! [`SignatureVerificationParams`], which validators build their rules from too. The state the
//! rules read comes from the newest rows in BigTable: the signers' `AddressAliases` objects, and
//! the active JWKs of the authenticator state object, which zkLogin signatures verify against.
//! Validators read the same objects from their live state, so a replica whose BigTable lags them
//! can refuse a signature that relies on an alias or a JWK added since. A fullnode that lags has
//! the same gap.

use std::sync::Arc;
use std::sync::Mutex;

use futures::future::try_join;
use futures::future::try_join_all;
use mysten_common::ZipDebugEqIteratorExt;
use sui_core::signature_verifier::SignatureVerificationParams;
use sui_core::signature_verifier::signer_alias_set;
use sui_protocol_config::Chain;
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
use sui_types::digests::ZKLoginInputsDigest;
use sui_types::dynamic_field::DynamicFieldKey;
use sui_types::dynamic_field::Field;
use sui_types::object::Object;
use sui_types::signature::GenericSignature;
use sui_types::signature_verification::VerifiedDigestCache;
use sui_types::signature_verification::verify_sender_signed_data_message_signatures;
use sui_types::transaction::Transaction;
use sui_types::transaction::TransactionDataAPI;
use sui_types::transaction_driver_types::TransactionSubmissionError;

use crate::bigtable_client::BigTableClient;
use crate::v2::get_protocol_config::epoch_protocol_version;

/// Verifies user signatures as validators do in the epoch a request is served at.
pub(crate) struct TransactionChecker {
    chain: Chain,
    /// The rules of the newest epoch a check has run in. A request served at an older epoch
    /// builds its rules again rather than replace these.
    latest: Mutex<Option<Arc<EpochRules>>>,
}

/// The signature rules of one epoch.
struct EpochRules {
    epoch: EpochId,
    params: SignatureVerificationParams,
    /// Whether validators verify zkLogin signatures against the authenticator state's JWKs. They
    /// start each epoch with those JWKs only when the protocol config enables JWK updates, and
    /// with none otherwise.
    jwk_updates_enabled: bool,
    /// The zkLogin inputs verified in this epoch. A hit skips the proof and its JWK, which
    /// validators also cache for the epoch: JWKs expire only when an epoch ends.
    zklogin_inputs: Arc<VerifiedDigestCache<ZKLoginInputsDigest>>,
}

impl TransactionChecker {
    pub(crate) fn new(chain: Chain) -> Self {
        Self {
            chain,
            latest: Mutex::new(None),
        }
    }

    /// Verify the user signatures of `transaction` as validators running `epoch` verify them,
    /// reading what the rules need through `client`. A signature validators would refuse is
    /// `InvalidArgument`, with the message a fullnode returns for it. A failed read fails the
    /// check rather than skip the rule that needed it.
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
        let jwks = async {
            if rules.jwk_updates_enabled && data.tx_signatures().iter().any(may_hold_zklogin) {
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
        .map_err(|error| TransactionSubmissionError::InvalidUserSignature(error).into())
        .map(|_signature_indices| ())
    }

    /// The rules of `epoch`: the cached ones when `epoch` is the newest epoch a check has run in,
    /// and otherwise ones built from `epoch`'s protocol version.
    async fn rules(
        &self,
        client: &BigTableClient,
        epoch: EpochId,
    ) -> Result<Arc<EpochRules>, RpcError> {
        if let Some(rules) = self.cached_rules(epoch) {
            return Ok(rules);
        }

        let Some(version) = epoch_protocol_version(client, epoch).await? else {
            return Err(RpcError::new(
                tonic::Code::Internal,
                format!("epoch {epoch} has no protocol version"),
            ));
        };
        let protocol_config =
            ProtocolConfig::get_for_version_if_supported(version.into(), self.chain).ok_or_else(
                || {
                    RpcError::new(
                        tonic::Code::Internal,
                        format!("protocol version {version} is not supported"),
                    )
                },
            )?;
        let rules = Arc::new(EpochRules {
            epoch,
            params: SignatureVerificationParams::new(&protocol_config, self.chain),
            jwk_updates_enabled: protocol_config.enable_jwk_consensus_updates(),
            zklogin_inputs: Arc::new(VerifiedDigestCache::new_empty()),
        });

        let mut latest = self.latest.lock().expect("signature rules lock poisoned");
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
            .expect("signature rules lock poisoned")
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
    use sui_kvstore::tables::epochs;
    use sui_kvstore::tables::objects;
    use sui_kvstore::testing::MockBigtableServer;
    use sui_protocol_config::ProtocolVersion;
    use sui_types::base_types::random_object_ref;
    use sui_types::crypto::AccountKeyPair;
    use sui_types::crypto::Signer;
    use sui_types::crypto::get_key_pair;
    use sui_types::dynamic_field::DynamicFieldInfo;
    use sui_types::id::UID;
    use sui_types::programmable_transaction_builder::ProgrammableTransactionBuilder;
    use sui_types::storage::ObjectKey;
    use sui_types::transaction::TransactionData;
    use sui_types::utils::get_zklogin_user_address;
    use sui_types::utils::make_transaction_data;
    use sui_types::utils::sign_zklogin_tx_with_default_proof;
    use sui_types::zk_login_util::DEFAULT_JWK_BYTES;

    use super::*;
    use crate::bigtable_client::Metrics;
    use crate::v2::test_utils::framework_type;
    use crate::v2::test_utils::insert_address_aliases;
    use crate::v2::test_utils::insert_epoch_protocol_version;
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
        insert_epoch_protocol_version(&mock, 1, MAX).await;
        let (client, _server) = client(&mock).await;
        let checker = TransactionChecker::new(Chain::Unknown);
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
        insert_epoch_protocol_version(&mock, 1, without_aliases).await;
        insert_epoch_protocol_version(&mock, 2, MAX).await;
        let (sender, sender_key): (_, AccountKeyPair) = get_key_pair();
        let (alias, alias_key): (_, AccountKeyPair) = get_key_pair();
        insert_address_aliases(&mock, sender, vec![alias]).await;
        let (client, _server) = client(&mock).await;
        let checker = TransactionChecker::new(Chain::Unknown);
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
        insert_epoch_protocol_version(&mock, 1, without_jwk_updates).await;
        insert_epoch_protocol_version(&mock, 2, MAX).await;
        insert_epoch_protocol_version(&mock, 3, MAX).await;
        let (client, _server) = client(&mock).await;
        let checker = TransactionChecker::new(Chain::Unknown);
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

    /// The rules need the epoch's protocol version, and this binary must support it.
    #[tokio::test]
    async fn refuses_an_epoch_without_a_supported_protocol_version() {
        let mock = MockBigtableServer::new();
        insert_epoch_protocol_version(&mock, 2, MAX + 1).await;
        let (client, _server) = client(&mock).await;
        let checker = TransactionChecker::new(Chain::Unknown);
        let (sender, key): (_, AccountKeyPair) = get_key_pair();
        let transaction = signed(&make_transaction_data(sender), &[&key]);

        for (epoch, message) in [
            (1, "epoch 1 has no protocol version".to_owned()),
            (2, format!("protocol version {} is not supported", MAX + 1)),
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
            insert_epoch_protocol_version(&mock, 1, MAX).await;
            mock.insert_row(
                objects::NAME,
                objects::encode_key(&corrupt),
                [(objects::col::OBJECT, Bytes::from_static(b"not an object"))],
            )
            .await;
            let (client, _server) = client(&mock).await;

            let status = tonic::Status::from(
                TransactionChecker::new(Chain::Unknown)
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
    async fn reads_each_epochs_protocol_version_once_while_it_is_the_newest() {
        let mock = MockBigtableServer::new();
        insert_epoch_protocol_version(&mock, 1, MAX).await;
        insert_epoch_protocol_version(&mock, 2, MAX).await;
        let (client, _server) = client(&mock).await;
        let checker = TransactionChecker::new(Chain::Unknown);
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
