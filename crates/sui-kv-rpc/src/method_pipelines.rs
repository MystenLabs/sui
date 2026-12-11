// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! The method table: which pipelines each gRPC method kv-rpc mounts reads.
//!
//! A request is served at the lowest watermark of its method's pipelines (see
//! [`crate::served_watermarks`]). Admission sees only the method path, never the read mask or the
//! request's selectors, so each entry is the union of every table the method can read. A method
//! reads the objects table whenever it renders JSON, because the package resolver loads
//! packages from it. `Objects` is the pipeline of the objects table the replica reads:
//! `objects_v2` with that alpha feature, else `objects`.
//!
//! The table also names the methods that ignore `x-sui-min-checkpoint` (see
//! [`ignores_min_checkpoint`]), as the fullnode's monotonic-read table does.

use crate::served_watermarks::Pipeline;
use crate::served_watermarks::Pipeline::*;

/// Every pipeline: what a method that reads the whole ledger view waits for.
const EVERY: &[Pipeline] = Pipeline::ALL;

/// `GetCheckpoint`: the checkpoint row, by sequence number or by digest, and its transactions and
/// their objects for the read mask. Checkpoint contents are rebuilt from the transactions' rows.
const CHECKPOINT: &[Pipeline] = &[Checkpoints, CheckpointsByDigest, Transactions, Objects];

/// Transaction lookups by digest: the transaction rows, and the objects their read mask asks for.
const TRANSACTION: &[Pipeline] = &[Transactions, Objects];

/// `GetObject`, `BatchGetObjects` and `ListObjectVersions`: every row from the objects table,
/// and, with `objects_v2`, the version index for reads at a checkpoint and for the edges of a
/// listing's window.
const OBJECT: &[Pipeline] = &[Objects, ObjectVersionsByCheckpoint];

/// `GetEpoch`: the epoch rows, the running epoch's system state at the served height from
/// `objects_v2`, and its protocol config.
const EPOCH: &[Pipeline] = &[EpochStart, EpochEnd, Objects, ProtocolConfigsV2];

/// `GetProtocolConfig`: the served epoch's protocol version and that version's row.
const PROTOCOL_CONFIG: &[Pipeline] = &[EpochStart, ProtocolConfigsV2];

/// `ListCheckpoints` and `ListTransactions`: checkpoint boundaries, the transaction bitmap and
/// `tx_seq_digest` for filters, and the transactions and objects of the read mask.
const TRANSACTION_LIST: &[Pipeline] = &[
    Checkpoints,
    Transactions,
    Objects,
    TxSeqDigest,
    TransactionBitmap,
];

/// `ListEvents`: as transaction lists, over the event bitmap.
const EVENT_LIST: &[Pipeline] = &[Checkpoints, Transactions, Objects, TxSeqDigest, EventBitmap];

/// `GetPackage`: the package object and its `packages` row, and `packages_by_id` to resolve a
/// storage ID for the version and checkpoint selectors.
const PACKAGE: &[Pipeline] = &[Objects, Packages, PackagesById];

/// `GetDatatype` and `GetFunction`: the package object and its `packages` row.
const PACKAGE_MEMBER: &[Pipeline] = &[Objects, Packages];

/// `ListPackageVersions`: a package's lineage, or every package by checkpoint.
const PACKAGE_VERSIONS: &[Pipeline] = &[Objects, Packages, PackagesById, PackagesByCheckpoint];

/// `ListSystemPackages`: the system package IDs and each one's version at the checkpoint.
const SYSTEM_PACKAGES: &[Pipeline] = &[SystemPackages, Packages];

/// `ExecuteTransaction`: the served epoch's system state, whose protocol version, reference gas
/// price, and committee set the signature and validity rules, and whose protocol version decides
/// how a clever error is resolved; from the `objects` table, the signers' aliases, the
/// authenticator state's JWKs, the read-only consensus inputs that type the effects' unchanged
/// consensus entries, and the packages that render events and clever errors; and the `packages`
/// rows that locate the system package versions a clever error resolves against.
const EXECUTE_TRANSACTION: &[Pipeline] = &[EpochStart, Objects, Packages];

/// `SimulateTransaction`: the served epoch's system state, whose protocol version and reference
/// gas price set the rules of the simulation, and whose protocol version decides how a clever
/// error is resolved; the version index, which locates each object the simulation reads at the
/// served checkpoint; that version's `objects` row, or the tombstone of an object removed there;
/// from the `objects` table, the packages that render the JSON of events, objects, and command
/// outputs, and the clever errors of ordinary packages; and the `packages` rows that locate the
/// system package versions a clever error resolves against.
const SIMULATE_TRANSACTION: &[Pipeline] = &[
    EpochStart,
    Objects,
    ObjectTombstones,
    ObjectVersionsByCheckpoint,
    Packages,
];

/// Every method of the services kv-rpc mounts, with the pipelines it reads.
const METHODS: &[(&str, &[Pipeline])] = &[
    // `GetServiceInfo` reports the height every method can serve.
    ("/sui.rpc.v2.LedgerService/GetServiceInfo", EVERY),
    ("/sui.rpc.v2.LedgerService/GetCheckpoint", CHECKPOINT),
    ("/sui.rpc.v2.LedgerService/GetTransaction", TRANSACTION),
    (
        "/sui.rpc.v2.LedgerService/BatchGetTransactions",
        TRANSACTION,
    ),
    ("/sui.rpc.v2.LedgerService/GetObject", OBJECT),
    ("/sui.rpc.v2.LedgerService/BatchGetObjects", OBJECT),
    ("/sui.rpc.v2.LedgerService/ListObjectVersions", OBJECT),
    ("/sui.rpc.v2.LedgerService/GetEpoch", EPOCH),
    (
        "/sui.rpc.v2.LedgerService/GetProtocolConfig",
        PROTOCOL_CONFIG,
    ),
    (
        "/sui.rpc.v2.LedgerService/ListCheckpoints",
        TRANSACTION_LIST,
    ),
    (
        "/sui.rpc.v2.LedgerService/ListTransactions",
        TRANSACTION_LIST,
    ),
    ("/sui.rpc.v2.LedgerService/ListEvents", EVENT_LIST),
    ("/sui.rpc.v2.MovePackageService/GetPackage", PACKAGE),
    ("/sui.rpc.v2.MovePackageService/GetDatatype", PACKAGE_MEMBER),
    ("/sui.rpc.v2.MovePackageService/GetFunction", PACKAGE_MEMBER),
    (
        "/sui.rpc.v2.MovePackageService/ListPackageVersions",
        PACKAGE_VERSIONS,
    ),
    (
        "/sui.rpc.v2.MovePackageService/ListSystemPackages",
        SYSTEM_PACKAGES,
    ),
    (
        "/sui.rpc.v2.TransactionExecutionService/ExecuteTransaction",
        EXECUTE_TRANSACTION,
    ),
    (
        "/sui.rpc.v2.TransactionExecutionService/SimulateTransaction",
        SIMULATE_TRANSACTION,
    ),
];

/// The methods whose requests admission serves at the current watermark of their pipelines,
/// without reading `x-sui-min-checkpoint`, as a fullnode does: the signed transaction and
/// validators decide `ExecuteTransaction`'s outcome, not this replica's height.
const IGNORE_MIN_CHECKPOINT: &[&str] =
    &["/sui.rpc.v2.TransactionExecutionService/ExecuteTransaction"];

/// Whether admission ignores `x-sui-min-checkpoint` on a request to the gRPC method at `path`.
pub(crate) fn ignores_min_checkpoint(path: &str) -> bool {
    IGNORE_MIN_CHECKPOINT.contains(&path)
}

/// The pipelines the gRPC method at `path` (`/package.Service/Method`) reads. A path outside the
/// table (reflection, or a method missing from it) waits for every served pipeline.
pub(crate) fn pipelines_read_by(path: &str) -> &'static [Pipeline] {
    METHODS
        .iter()
        .find(|(method, _)| *method == path)
        .map_or(EVERY, |(_, pipelines)| *pipelines)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use sui_kvstore::BitmapSchema;
    use sui_rpc::proto::sui::rpc::v2::ledger_service_server::LedgerServiceServer;
    use sui_rpc::proto::sui::rpc::v2::move_package_service_server::MovePackageServiceServer;
    use sui_rpc::proto::sui::rpc::v2::transaction_execution_service_server::TransactionExecutionServiceServer;
    use tonic::server::NamedService;

    use super::*;
    use crate::AlphaFeatures;
    use crate::KvRpcServer;
    use crate::served_watermarks::ServedPipelines;
    use crate::served_watermarks::testing::served_watermarks;
    use crate::v2::test_utils::OBJECTS_V2;

    /// Every method of the services kv-rpc mounts needs an entry, and every entry must name one:
    /// a method missing from the table would wait for every pipeline, and an entry for a method
    /// nobody serves is dead.
    #[test]
    fn table_covers_every_mounted_method() {
        let mounted = [
            <LedgerServiceServer<KvRpcServer> as NamedService>::NAME,
            <MovePackageServiceServer<KvRpcServer> as NamedService>::NAME,
            <TransactionExecutionServiceServer<KvRpcServer> as NamedService>::NAME,
        ];
        let served: HashSet<String> = sui_rpc_api::grpc_method_paths_from_file_descriptor_sets(&[
            sui_rpc::proto::sui::rpc::v2::FILE_DESCRIPTOR_SET,
        ])
        .unwrap()
        .into_iter()
        .filter(|path| {
            mounted
                .iter()
                .any(|service| path.starts_with(&format!("/{service}/")))
        })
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

    /// A method ignores `x-sui-min-checkpoint` on kv-rpc exactly when it does on a fullnode.
    #[test]
    fn min_checkpoint_policy_matches_the_fullnode() {
        for (path, _) in METHODS {
            assert_eq!(
                ignores_min_checkpoint(path),
                sui_rpc_api::monotonic_read::method_entry(path).is_none(),
                "{path}"
            );
        }
        for path in IGNORE_MIN_CHECKPOINT {
            assert!(
                METHODS.iter().any(|(method, _)| method == path),
                "{path} has no table entry"
            );
        }
    }

    /// A lagging alpha pipeline holds back the methods that read it only on a replica that serves
    /// it, and never the methods that do not read it.
    #[test]
    fn lagging_alpha_pipeline_holds_back_only_its_readers_when_served() {
        let height = |alpha_features, path| {
            let served = ServedPipelines::new(BitmapSchema::V2, alpha_features);
            served_watermarks(&served, |pipeline| {
                if pipeline == ObjectVersionsByCheckpoint {
                    10
                } else {
                    50
                }
            })
            .watermark(pipelines_read_by(path))
            .checkpoint
        };
        let get_object = "/sui.rpc.v2.LedgerService/GetObject";
        let get_transaction = "/sui.rpc.v2.LedgerService/GetTransaction";

        assert_eq!(height(OBJECTS_V2, get_object), 10);
        assert_eq!(height(OBJECTS_V2, get_transaction), 50);
        assert_eq!(height(AlphaFeatures::default(), get_object), 50);
        assert_eq!(
            height(
                AlphaFeatures::default(),
                "/grpc.reflection.v1.ServerReflection/ServerReflectionInfo"
            ),
            50
        );
        assert_eq!(
            height(
                OBJECTS_V2,
                "/grpc.reflection.v1.ServerReflection/ServerReflectionInfo"
            ),
            10
        );
    }

    /// A lagging objects table holds back every method that reads objects, through its read
    /// mask or the package resolver, but neither `GetProtocolConfig` nor `ListSystemPackages`,
    /// which read none.
    #[test]
    fn lagging_objects_table_holds_back_every_method_that_reads_objects() {
        let reads_no_objects = [
            "/sui.rpc.v2.LedgerService/GetProtocolConfig",
            "/sui.rpc.v2.MovePackageService/ListSystemPackages",
        ];
        for alpha_features in [AlphaFeatures::default(), OBJECTS_V2] {
            let served = ServedPipelines::new(BitmapSchema::V2, alpha_features);
            let watermarks = served_watermarks(
                &served,
                |pipeline| {
                    if pipeline == Objects { 10 } else { 50 }
                },
            );
            for (method, pipelines) in METHODS {
                let held_back = !reads_no_objects.contains(method);
                assert_eq!(
                    watermarks.watermark(pipelines).checkpoint,
                    if held_back { 10 } else { 50 },
                    "{method} {alpha_features:?}",
                );
            }
        }
    }
}
