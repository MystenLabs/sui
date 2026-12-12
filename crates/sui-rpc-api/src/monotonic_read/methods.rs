// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! The fullnode's method table: which height each gRPC method's opted-in requests wait for.

/// The kind of call a method is, which decides the height its opted-in requests wait for. See
/// [`super::GroupHeights`] for each group's height.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MethodGroup {
    /// Point reads of checkpoints, transactions and current state: objects, Move datatypes and
    /// functions, name records, coin info and the protocol config. Some `GetObject` and
    /// `BatchGetObjects` answers depend on every rpc index, so their handlers refuse an
    /// `OUT_OF_RANGE` answer as retryable unless those indexes had reached the floor when the
    /// request was admitted (`AdmittedFloor`).
    Tip,
    /// Reads of the ledger-history indexes, and reads through them.
    History,
    /// Reads of the live-object indexes, which hold only current state.
    Live,
    /// `SubscriptionService`: waits, before the subscription is registered, until the
    /// subscription service has delivered the floor, since a new subscription starts after the
    /// last checkpoint delivered.
    Streams,
    /// `SimulateTransaction`: runs against the node's committed state (live state at `executed`
    /// finality), and its gas selection reads the owned-object index.
    Simulation,
    /// `SignatureVerificationService`: reads only the node's current state: committed state, or
    /// live state at `executed` finality.
    NonLedger,
}

impl MethodGroup {
    /// The group's metric label.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tip => "tip",
            Self::History => "history",
            Self::Live => "live",
            Self::Streams => "streams",
            Self::Simulation => "simulation",
            Self::NonLedger => "non_ledger",
        }
    }
}

/// A method's entry in the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MethodEntry {
    pub group: MethodGroup,
    /// The method cannot answer any request without the rpc indexes, so a node without them
    /// refuses its requests with `NOT_SERVED_HERE` (`no_rpc_indexes`).
    pub needs_rpc_indexes: bool,
    /// The method needs the transaction-to-checkpoint index (`executed_transactions_to_checkpoint`),
    /// which fullnodes populate even without rpc indexes, and validators do not keep.
    pub needs_tx_checkpoint_index: bool,
    /// The method answers with a listing stream whose items are read after its response headers
    /// are sent, so the wait layer stamps the checkpoint its handler capped the listing at
    /// (`ListingHeight`), or the floor if that is higher, instead of the committed height.
    pub stream: bool,
    /// The method's answers can describe the current epoch, or its protocol config, as the
    /// current one, or judge a request against it (`VerifySignature` checks a zkLogin
    /// signature's `max_epoch` against the current epoch). At an epoch's last checkpoint X the
    /// change-epoch transaction in X has put committed `0x5` in the next epoch, so such an answer
    /// is stamped with X + 1. Set by method, whatever the request names.
    pub reports_current_epoch: bool,
}

const fn entry(group: MethodGroup, needs_rpc_indexes: bool) -> Option<MethodEntry> {
    Some(MethodEntry {
        group,
        needs_rpc_indexes,
        needs_tx_checkpoint_index: false,
        stream: false,
        reports_current_epoch: false,
    })
}

const fn tx_checkpoint_entry(group: MethodGroup) -> Option<MethodEntry> {
    Some(MethodEntry {
        group,
        needs_rpc_indexes: false,
        needs_tx_checkpoint_index: true,
        stream: false,
        reports_current_epoch: false,
    })
}

/// The entry of a listing method that answers with a stream.
const fn stream_entry(group: MethodGroup, needs_rpc_indexes: bool) -> Option<MethodEntry> {
    Some(MethodEntry {
        group,
        needs_rpc_indexes,
        needs_tx_checkpoint_index: false,
        stream: true,
        reports_current_epoch: false,
    })
}

/// The entry of a method whose answers can describe the current epoch as the current one, or
/// judge a request against it.
const fn current_epoch_entry(group: MethodGroup, needs_rpc_indexes: bool) -> Option<MethodEntry> {
    Some(MethodEntry {
        group,
        needs_rpc_indexes,
        needs_tx_checkpoint_index: false,
        stream: false,
        reports_current_epoch: true,
    })
}
use MethodGroup::*;

/// Every `sui.rpc` method the fullnode mounts, with `None` for a method that ignores the floor.
/// Methods outside the table (gRPC health, reflection, services added with
/// `RpcService::with_custom_service`) ignore it too.
const METHODS: &[(&str, Option<MethodEntry>)] = &[
    // Tip
    (
        "/sui.rpc.v2.LedgerService/GetServiceInfo",
        entry(Tip, false),
    ),
    ("/sui.rpc.v2.LedgerService/GetCheckpoint", entry(Tip, false)),
    (
        "/sui.rpc.v2.LedgerService/GetTransaction",
        tx_checkpoint_entry(Tip),
    ),
    (
        "/sui.rpc.v2.LedgerService/BatchGetTransactions",
        tx_checkpoint_entry(Tip),
    ),
    ("/sui.rpc.v2.LedgerService/GetObject", entry(Tip, false)),
    (
        "/sui.rpc.v2.LedgerService/BatchGetObjects",
        entry(Tip, false),
    ),
    (
        "/sui.rpc.v2.LedgerService/GetProtocolConfig",
        current_epoch_entry(Tip, false),
    ),
    (
        "/sui.rpc.v2.MovePackageService/GetDatatype",
        entry(Tip, false),
    ),
    (
        "/sui.rpc.v2.MovePackageService/GetFunction",
        entry(Tip, false),
    ),
    ("/sui.rpc.v2.NameService/LookupName", entry(Tip, false)),
    (
        "/sui.rpc.v2.NameService/ReverseLookupName",
        entry(Tip, false),
    ),
    // The coin registry, then the live `object_by_type` index.
    ("/sui.rpc.v2.StateService/GetCoinInfo", entry(Tip, true)),
    // History
    (
        "/sui.rpc.v2.LedgerService/ListCheckpoints",
        stream_entry(History, true),
    ),
    (
        "/sui.rpc.v2.LedgerService/ListTransactions",
        stream_entry(History, true),
    ),
    (
        "/sui.rpc.v2.LedgerService/ListEvents",
        stream_entry(History, true),
    ),
    (
        "/sui.rpc.v2.LedgerService/ListObjectVersions",
        stream_entry(History, true),
    ),
    // They read the `epochs` and `package_versions` history indexes.
    (
        "/sui.rpc.v2.LedgerService/GetEpoch",
        current_epoch_entry(History, false),
    ),
    (
        "/sui.rpc.v2.MovePackageService/GetPackage",
        entry(History, false),
    ),
    (
        "/sui.rpc.v2.MovePackageService/ListPackageVersions",
        entry(History, true),
    ),
    (
        "/sui.rpc.v2.MovePackageService/ListSystemPackages",
        entry(History, true),
    ),
    (
        "/sui.rpc.v2alpha.ProofService/GetCheckpointObjectProof",
        entry(History, true),
    ),
    // Live
    (
        "/sui.rpc.v2.StateService/ListOwnedObjects",
        entry(Live, true),
    ),
    (
        "/sui.rpc.v2.StateService/ListDynamicFields",
        entry(Live, true),
    ),
    (
        "/sui.rpc.v2.StateService/ListObjects",
        stream_entry(Live, true),
    ),
    ("/sui.rpc.v2.StateService/GetBalance", entry(Live, true)),
    (
        "/sui.rpc.v2.StateService/BatchGetBalances",
        entry(Live, true),
    ),
    ("/sui.rpc.v2.StateService/ListBalances", entry(Live, true)),
    // Streams
    (
        "/sui.rpc.v2.SubscriptionService/SubscribeCheckpoints",
        entry(Streams, false),
    ),
    (
        "/sui.rpc.v2.SubscriptionService/SubscribeTransactions",
        entry(Streams, false),
    ),
    (
        "/sui.rpc.v2.SubscriptionService/SubscribeEvents",
        entry(Streams, false),
    ),
    // Simulation
    (
        "/sui.rpc.v2.TransactionExecutionService/SimulateTransaction",
        current_epoch_entry(Simulation, false),
    ),
    // Non-ledger
    (
        "/sui.rpc.v2.SignatureVerificationService/VerifySignature",
        current_epoch_entry(NonLedger, false),
    ),
    // `ExecuteTransaction` never waits or refuses for the floor: the signed transaction and the
    // validators decide its outcome, not this node's height.
    (
        "/sui.rpc.v2.TransactionExecutionService/ExecuteTransaction",
        None,
    ),
];

/// The table entry for the gRPC method at `path` (`/package.Service/Method`), `None` for a method
/// that ignores the floor.
pub fn method_entry(path: &str) -> Option<MethodEntry> {
    METHODS
        .iter()
        .find(|(method, _)| *method == path)
        .and_then(|(_, entry)| *entry)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    /// Every `sui.rpc` method the fullnode serves needs an entry, and every entry must name a real
    /// method: a method added to the protos without an entry would silently ignore the floor.
    #[test]
    fn table_covers_every_served_method() {
        let served: HashSet<String> = crate::grpc_method_paths_from_file_descriptor_sets(&[
            sui_rpc::proto::sui::rpc::v2::FILE_DESCRIPTOR_SET,
            sui_rpc::proto::sui::rpc::v2alpha::FILE_DESCRIPTOR_SET,
        ])
        .unwrap()
        .into_iter()
        .filter(|path| path.starts_with("/sui.rpc."))
        .collect();
        let listed: HashSet<String> = METHODS.iter().map(|(path, _)| (*path).to_owned()).collect();

        let mut missing: Vec<_> = served.difference(&listed).collect();
        missing.sort();
        assert!(missing.is_empty(), "methods without an entry: {missing:?}");

        let mut unknown: Vec<_> = listed.difference(&served).collect();
        unknown.sort();
        assert!(
            unknown.is_empty(),
            "entries for unknown methods: {unknown:?}"
        );

        assert_eq!(listed.len(), METHODS.len(), "duplicate entries");
    }

    /// A listing that streams its answer must be entered with `stream_entry`, and only such a
    /// listing: the committed height read when a stream's headers are sent does not bound the
    /// items it reads afterwards. Subscriptions stream too, and carry no stamp.
    #[test]
    fn stream_entries_are_the_server_streaming_listings() {
        use prost::Message;

        for encoded in [
            sui_rpc::proto::sui::rpc::v2::FILE_DESCRIPTOR_SET,
            sui_rpc::proto::sui::rpc::v2alpha::FILE_DESCRIPTOR_SET,
        ] {
            let set = prost_types::FileDescriptorSet::decode(encoded).unwrap();
            for file in set.file {
                let package = file.package();
                for service in &file.service {
                    for method in &service.method {
                        let path = format!("/{package}.{}/{}", service.name(), method.name());
                        let Some(entry) = method_entry(&path) else {
                            continue;
                        };
                        let streams_a_listing =
                            method.server_streaming() && entry.group != MethodGroup::Streams;
                        assert_eq!(entry.stream, streams_a_listing, "{path}");
                    }
                }
            }
        }
    }
}
