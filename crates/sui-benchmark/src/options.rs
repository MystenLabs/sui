// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use clap::*;

use strum_macros::EnumString;

use crate::drivers::{Interval, SubmissionAmplification, ValidatorSelection};
use std::str::FromStr;

#[derive(Parser)]
#[clap(name = "Stress Testing Framework")]
pub struct Opts {
    /// Size of the Sui committee.
    #[clap(long, default_value = "4", global = true)]
    pub committee_size: u64,
    /// Num of accounts to use for transfer objects
    #[clap(long, default_value = "5", global = true)]
    pub num_transfer_accounts: u64,
    /// Num server threads
    #[clap(long, default_value = "24", global = true)]
    pub num_server_threads: u64,
    /// Num client threads
    /// ideally same as number of workers
    #[clap(long, default_value = "3", global = true)]
    pub num_client_threads: u64,
    #[clap(long, default_value = "", global = true)]
    pub log_path: String,
    /// [Required for remote benchmark]
    /// Path where genesis.blob is stored when running remote benchmark
    #[clap(long, default_value = "/tmp/genesis.blob", global = true)]
    pub genesis_blob_path: String,
    /// [Required for remote benchmark]
    /// Path where keypair for primary gas account is stored. The format of
    /// this file is same as what `sui keytool generate` outputs
    #[clap(long, default_value = "", global = true)]
    pub keystore_path: String,
    /// [Required for remote benchmark]
    /// Object id of the primary gas coin used for benchmark
    /// NOTE: THe remote network should have this coin in its genesis config
    /// with large enough gas.
    #[clap(long, default_value = "", global = true)]
    pub primary_gas_owner_id: String,
    #[clap(long, default_value = "500", global = true)]
    pub gas_request_chunk_size: u64,
    /// Required in remote benchmark, namely when local = false
    /// Multiple fullnodes can be specified.
    #[clap(long, num_args(1..), value_delimiter = ',', global = true)]
    pub fullnode_rpc_addresses: Vec<String>,
    /// Whether to submit transactions to a fullnode.
    /// If true, use FullNodeProxy.
    /// Otherwise, use LocalValidatorAggregatorProxy.
    /// This param only matters when local = false, namely local runs always
    /// use a LocalValidatorAggregatorProxy.
    #[clap(long, action = clap::ArgAction::Set, default_value = "false", global = true)]
    pub use_fullnode_for_execution: bool,
    /// Default workload is 100% transfer object
    #[clap(subcommand)]
    pub run_spec: RunSpec,
    #[clap(long, default_value = "127.0.0.1", global = true)]
    pub client_metric_host: String,
    #[clap(long, default_value = "8081", global = true)]
    pub client_metric_port: u16,
    /// Whether or no to download TXes during follow
    #[clap(long, global = true)]
    pub download_txes: bool,
    /// Number of transactions or duration to
    /// run the benchmark for. Default set to
    /// "unbounded" i.e. benchmark runs forever
    /// until terminated with a ctrl-c. However,
    /// if we wanted to run the test for
    /// 60 seconds, this could be set as "60s".
    /// And if we wanted to run the test for
    /// 10,000 transactions we could set it to
    /// "10000"
    #[clap(long, global = true, default_value = "unbounded")]
    pub run_duration: Interval,
    /// Path where benchmark stats is stored
    #[clap(long, default_value = "/tmp/bench_result", global = true)]
    pub benchmark_stats_path: String,
    /// Path where previous benchmark stats is stored to use for comparison
    #[clap(long, default_value = "", global = true)]
    pub compare_with: String,
    // Stat collection interval seconds
    #[clap(long, default_value = "10", global = true)]
    pub stat_collection_interval: u64,
    // Enable stress stat collection. When enabled the sysinfo crate will be used
    // to gather system information. For example cpu usage will be polled every
    // 1 second and the P50/P99 usage statistics will be outputted either at
    // the end of the benchmark or periodically during a continuous run.
    #[clap(long, action, global = true)]
    pub stress_stat_collection: bool,
    // When starting multiple stress clients, stagger the start time by a random multiplier
    // between 0 and this value, times initialization time which is 1min. This helps to avoid
    // transaction conflicts between clients.
    #[clap(long, default_value = "0", global = true)]
    pub staggered_start_max_multiplier: u32,
    /// Gas price for the benchmark's own setup transactions (gas coin splits, package
    /// publishing, shared object creation) as a multiple of the reference gas price. Setup
    /// transactions must commit ahead of the workload they bootstrap, so that a client that
    /// starts while other clients already load the network does not time out on its first
    /// transaction and restart. Must be at least 1.0.
    #[clap(long, default_value = "2.0", global = true, value_parser = parse_gas_price_multiplier)]
    pub setup_gas_price_multiplier: f64,

    /// Start the stress test at a given protocol version. (Usually unnecessary if stress test is
    /// built at the same commit as the validators.
    #[clap(long, global = true)]
    pub protocol_version: Option<u64>,

    /// If set, the stress binary will exit with a non-zero status code if the
    /// achieved TPS is below this threshold.
    #[clap(long, global = true)]
    pub min_tps: Option<f64>,

    /// Fraction of each workload's accounts that sign their transactions with ML-DSA-65. The
    /// other accounts sign with Ed25519. Multisig accounts of the composite workload and the
    /// accounts of the expected-failure workload always sign with classical keys.
    #[clap(long, default_value = "0.0", global = true, value_parser = parse_fraction)]
    pub pq_account_fraction: f64,
}

#[derive(Debug, Clone, Parser, PartialEq, EnumString)]
#[non_exhaustive]
#[clap(rename_all = "kebab-case")]
pub enum RunSpec {
    // Allow the ability to mix shared object and
    // single owner transactions in the benchmarking
    // framework. Currently, only shared counter
    // and transfer object transaction types are
    // supported but there will be more in future. Also
    // there is no dependency between individual
    // transactions such that they can all be executed
    // and make progress in parallel. But this too
    // will likely change in future to support
    // more representative workloads.
    //
    // The Bench command allow us to define multiple benchmark groups in order to simulate different
    // traffic characteristics across the whole benchmark duration. For that reason all arguments are
    // expressed as vectors. Each benchmark group runs for the specified duration - as defined on the
    // duration field - and for each group the parameters of the same vector position are considered.
    // For example, for benchmark group 0, the vector arguments on position 0 refer to the properties
    // of that benchmark group. The benchmark groups will run in a rotation fashion, unless the duration
    // of the last group is set as "unbounded" which will run of the rest of the whole benchmark.
    //
    // Example: for Bench argument:
    //
    // Bench {
    //      num_of_benchmarks: 2,
    //      shared_counter: vec![100, 200],
    //      transfer_object: vec![50, 50],
    //      target_qps: vec![1000, 2000]
    //      ...
    //      duration: vec!["10s", "30s"]
    // }
    //
    // It will run 2 "benchmarks" in a cycle . First the benchmark with parameters {shared_counter: 100, transfer_object: 50, target_qps: 1000, duration: "10s"...}
    // will run for 10 seconds. Once finished, then a second benchmark will run immediately with parameters {shared_counter: 200, transfer_object: 50, target_qps: 2000, duration: "30s"...}
    // for 30 seconds. Once finished, then again the fist benchmark will run. That will happen perpetually unless a `run_duration` is defined.
    // If the second benchmark group had as duration "unbounded" then this benchmark would run forever and no cycling would occur.
    // It has to be noted that all those benchmark groups are running under the same benchmark. The benchmark groups are essentially a way
    // for someone to define for example different traffic loads to simulate things like peaks, lows etc.
    Bench {
        // ----- workloads ----
        // the number of benchmarks that we are willing to run. For example, if `num_of_benchmark_groups = 2`,
        // then we expect all the arguments under this subcommand to contain two values on their vectors - one for each
        // benchmark set. If an argument doesn't contain the right number of values then it will panic.
        #[clap(long, default_value = "1")]
        num_of_benchmark_groups: u32,
        // relative weight of shared counter
        // transaction in the benchmark workload
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [0])]
        shared_counter: Vec<u32>,
        // relative weight of transfer object
        // transactions in the benchmark workload
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [1])]
        transfer_object: Vec<u32>,
        // relative weight of delegation transactions in the benchmark workload
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [0])]
        delegation: Vec<u32>,
        // relative weight of batch payment transactions in the benchmark workload
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [0])]
        batch_payment: Vec<u32>,
        // relative weight of adversarial transactions in the benchmark workload
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [0])]
        adversarial: Vec<u32>,
        // relative weight of large transactions (payload-only transactions of a configurable
        // size, for block-size benchmarking)
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [0])]
        large_transaction: Vec<u32>,
        // payload bytes attached to each large transaction (capped by max_tx_size).
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [100_000])]
        large_transaction_size_bytes: Vec<u64>,
        // relative weight of shared deletion transactions in the benchmark workload
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [0])]
        shared_deletion: Vec<u32>,
        // relative weight of randomness transactions in the benchmark workload
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [0])]
        randomness: Vec<u32>,
        // relative weight of expected failure transactions in the benchmark workload
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [0])]
        expected_failure: Vec<u32>,
        // relative weight of randomized transaction in the benchmark workload
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [0])]
        randomized_transaction: Vec<u32>,
        // relative weight of slow transactions in the benchmark workload
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [0])]
        slow: Vec<u32>,
        // relative weight of conflicting transfer transactions in the benchmark workload
        // DEPRECATED: use composite instead (not deleting yet to avoid breaking stress docker)
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [0])]
        conflicting_transfer: Vec<u32>,
        // relative weight of composite transactions in the benchmark workload
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [0])]
        composite: Vec<u32>,
        // relative weight of transactions that race distinct transactions over the same gas object
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [0])]
        gas_double_spend: Vec<u32>,
        // Target address(es) for deposit load test. When set, runs the
        // addr_bal_deposit workload exclusively: every transaction withdraws
        // from the sender's address balance and deposits to these addresses.
        // Multiple addresses can be specified to deposit to all of them in
        // a single transaction.
        #[clap(long, num_args(1..), value_delimiter = ',')]
        deposit_target_address: Option<Vec<String>>,
        // Amount of SUI (not MIST) to seed each sender's address balance with.
        // Each payload sender gets a gas coin of this size, half of which is
        // deposited into the sender's address balance during init.
        // Total primary gas needed = this value * target_qps * in_flight_ratio.
        #[clap(long, default_value = "100000")]
        deposit_seed_sui: u64,

        // --- workload-specific options --- (TODO: use subcommands or similar)
        // 100 for max hotness i.e all requests target
        // just the same shared counter, 0 for no hotness
        // i.e. all requests target a different shared
        // counter. The way total number of counters to
        // create is computed roughly as:
        // total_shared_counters = max(1, qps * (1.0 - hotness/100.0))
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [50])]
        shared_counter_hotness_factor: Vec<u32>,
        // The number of shared counters this stress client will create and use.
        // This parameter takes precedence over `shared_counter_hotness_factor`, meaning that when this
        // parameter is specified, `shared_counter_hotness_factor` is ignored when deciding the number of shared
        // counters to create.
        #[clap(long, num_args(1..), value_delimiter = ',')]
        num_shared_counters: Option<Vec<u64>>,
        // Maximum gas price increment over the RGP for shared counter transactions.
        // The actual increment for each transaction is chosen at random a value between 0 and this value.
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [0])]
        shared_counter_max_tip: Vec<u64>,
        // Gas price for shared counter transactions as a multiple of the RGP, applied before
        // `shared_counter_max_tip`. Must be at least 1.0.
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [1.0], value_parser = parse_gas_price_multiplier)]
        shared_counter_gas_price_multiplier: Vec<f64>,
        // batch size use for batch payment workload
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [15])]
        batch_payment_size: Vec<u32>,
        // type and load % of adversarial transactions in the benchmark workload.
        // Format is "{adversarial_type}-{load_factor}".
        // `load_factor` is a number between 0.0 and 1.0 which dictates how much load per tx
        // Default is (0-0.5) implying random load at 50% load. See `AdversarialPayloadType` enum for `adversarial_type`
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = ["0-1.0".to_string()])]
        adversarial_cfg: Vec<String>,
        // type of expected failure transactions in the benchmark workload.
        // See `ExpectedFailureType` enum for `expected_failure_type`
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [0])]
        expected_failure_type: Vec<u32>,
        // Number of contested objects for conflicting transfer workload.
        // Each contested object will have PAYLOADS_PER_CONTESTED_OBJECT payloads contending for it.
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [2])]
        num_contested_objects: Vec<u64>,
        // Number of distinct transactions to submit concurrently with the same gas object.
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [2])]
        gas_double_spend_copies: Vec<usize>,
        // How the conflicting copies are submitted: "direct" submits each copy independently,
        // "soft-bundle" packs all copies into a single soft bundle.
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [String::from("direct")])]
        gas_double_spend_submission: Vec<String>,

        // --- generic options ---
        // Target qps
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [1000])]
        target_qps: Vec<u64>,
        // Number of workers
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [12])]
        num_workers: Vec<u64>,
        // Max in-flight ratio
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [5])]
        in_flight_ratio: Vec<u64>,
        // Probability that a logical transaction is submitted to multiple validators.
        // Defaults to zero, so amplified traffic must be explicitly enabled.
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [0.0])]
        amplification_probability: Vec<f64>,
        // Number of validators to submit to when amplification_probability triggers.
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [SubmissionAmplification::DEFAULT_AMPLIFICATION_VALIDATORS_PER_TX])]
        amplification_validators_per_tx: Vec<usize>,
        // Probability that each selected validator receives multiple copies.
        // Defaults to zero, so duplicate traffic must be explicitly enabled.
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [0.0])]
        duplicate_probability: Vec<f64>,
        // Number of copies sent to each selected validator when duplicate_probability triggers.
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [SubmissionAmplification::DEFAULT_DUPLICATE_COPIES_PER_VALIDATOR])]
        duplicate_copies_per_validator: Vec<usize>,
        // Validator selection strategy for duplicate/amplified submissions.
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [SubmissionAmplification::DEFAULT_VALIDATOR_SELECTION])]
        validator_selection: Vec<ValidatorSelection>,

        // Setting the duration of each benchmark. Benchmarks will run in sequence.
        #[clap(long, num_args(1..), value_delimiter = ',', default_values_t = [Interval::from_str("unbounded").unwrap()])]
        duration: Vec<Interval>,
    },
}

/// Parses a fraction in [0, 1]. The benchmark stores the fraction in parts per million, so a
/// positive value that rounds to 0, or a value below 1 that rounds to 1, is rejected.
fn parse_fraction(s: &str) -> Result<f64, String> {
    let fraction: f64 = s.parse().map_err(|e| format!("{e}"))?;
    if !(0.0..=1.0).contains(&fraction) {
        return Err(format!("fraction must be in [0, 1], got {s}"));
    }
    let ppm = (fraction * 1_000_000.0).round();
    if (fraction > 0.0 && ppm == 0.0) || (fraction < 1.0 && ppm == 1_000_000.0) {
        return Err(format!(
            "fraction {s} is not representable in parts per million; use a multiple of 0.000001"
        ));
    }
    Ok(fraction)
}

fn parse_gas_price_multiplier(s: &str) -> Result<f64, String> {
    let multiplier: f64 = s.parse().map_err(|e| format!("{e}"))?;
    if multiplier.is_finite() && multiplier >= 1.0 {
        Ok(multiplier)
    } else {
        Err(format!(
            "gas price multiplier must be at least 1.0, got {s}"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_multiplier(value: &str) -> Result<Vec<f64>, clap::Error> {
        let opts = Opts::try_parse_from([
            "stress",
            "bench",
            "--shared-counter-gas-price-multiplier",
            value,
        ])?;
        let RunSpec::Bench {
            shared_counter_gas_price_multiplier,
            ..
        } = opts.run_spec;
        Ok(shared_counter_gas_price_multiplier)
    }

    #[test]
    fn setup_gas_price_multiplier_defaults_to_two_and_requires_at_least_one() {
        let opts = Opts::try_parse_from(["stress", "bench"]).unwrap();
        assert_eq!(opts.setup_gas_price_multiplier, 2.0);
        let opts = Opts::try_parse_from(["stress", "--setup-gas-price-multiplier", "3.5", "bench"])
            .unwrap();
        assert_eq!(opts.setup_gas_price_multiplier, 3.5);
        assert!(
            Opts::try_parse_from(["stress", "--setup-gas-price-multiplier", "0.5", "bench"])
                .is_err()
        );
    }

    #[test]
    fn shared_counter_gas_price_multiplier_requires_at_least_one() {
        assert_eq!(parse_multiplier("1.0").unwrap(), vec![1.0]);
        assert_eq!(parse_multiplier("2.5,10").unwrap(), vec![2.5, 10.0]);
        assert!(parse_multiplier("0.99").is_err());
        assert!(parse_multiplier("0").is_err());
        assert!(parse_multiplier("nan").is_err());
    }

    #[test]
    fn pq_account_fraction_must_be_between_zero_and_one() {
        let parse = |v: &str| {
            Opts::try_parse_from(["stress", &format!("--pq-account-fraction={v}"), "bench"])
        };
        assert_eq!(parse("0.25").unwrap().pq_account_fraction, 0.25);
        assert_eq!(parse("1").unwrap().pq_account_fraction, 1.0);
        assert!(parse("1.5").is_err());
        assert!(parse("-0.1").is_err());
        assert!(parse("nan").is_err());
        assert!(parse("0.000001").is_ok());
        assert!(parse("0.0000004").is_err());
        assert!(parse("0.9999996").is_err());
    }
}
