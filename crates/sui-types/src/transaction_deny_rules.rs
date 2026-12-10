// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::base_types::{ObjectID, SuiAddress};
use crate::crypto::SignatureScheme;

/// The shareable subset of `TransactionDenyConfig`, rules for transactions that
/// the node will refuse.
///
/// `SharedTransactionDenyConfigV2` carries this struct in BCS. Adding, removing or
/// reordering fields requires a new `SharedTransactionDenyConfig` version.
#[derive(Clone, Debug, Default, Hash, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub struct TransactionDenyRules {
    /// A list of object IDs that are not allowed to be accessed/used in transactions.
    /// Note that since this is checked during transaction signing, only root object ids
    /// are supported here (i.e. no child-objects).
    /// Similarly this does not apply to wrapped objects as they are not directly accessible.
    #[serde(default)]
    pub object_deny_list: BTreeSet<ObjectID>,

    /// A list of package object IDs that are not allowed to be called into in transactions,
    /// either directly or indirectly through transitive dependencies.
    /// Note that this does not apply to type arguments.
    /// Also since we only compare the deny list against the upgraded package ID of each dependency
    /// in the used package, when a package ID is denied, newer versions of that package are
    /// still allowed. If we want to deny the entire upgrade family of a package, we need to
    /// explicitly specify all the package IDs in the deny list.
    #[serde(default)]
    pub package_deny_list: BTreeSet<ObjectID>,

    /// A list of sui addresses that are not allowed to be used as the sender or sponsor.
    #[serde(default)]
    pub address_deny_list: BTreeSet<SuiAddress>,

    /// Whether publishing new packages is disabled.
    #[serde(default)]
    pub package_publish_disabled: bool,

    /// Whether upgrading existing packages is disabled.
    #[serde(default)]
    pub package_upgrade_disabled: bool,

    /// Whether usage of shared objects is disabled.
    #[serde(default)]
    pub shared_object_disabled: bool,

    /// Whether user transactions are disabled (i.e. only system transactions are allowed).
    /// This is essentially a kill switch for transactions processing to a degree.
    #[serde(default)]
    pub user_transaction_disabled: bool,

    /// Whether gasless transactions are disabled.
    #[serde(default)]
    pub gasless_disabled: bool,

    /// Whether receiving objects transferred to other objects is allowed.
    #[serde(default)]
    pub receiving_objects_disabled: bool,

    /// Whether zklogin transaction is disabled.
    #[serde(default)]
    pub zklogin_sig_disabled: bool,

    /// A list of disabled OAuth providers for zkLogin.
    #[serde(default)]
    pub zklogin_disabled_providers: BTreeSet<String>,

    /// Signature schemes that may not authorize transactions on their own. A zkLogin or
    /// passkey signature is denied if its inner key uses a denied scheme. A denied scheme can
    /// still co-sign a multisig: the multisig is denied only if every member signature uses a
    /// denied scheme, or if the multisig scheme itself is denied.
    #[serde(default)]
    pub denied_signature_schemes: BTreeSet<DeniedSignatureScheme>,
}

/// A signature scheme identified by its flag byte.
///
/// BCS encodes the raw byte and accepts unknown values, so that binaries that know different
/// sets of schemes agree on the validity of a consensus block. Human-readable formats use the
/// name of the scheme, e.g. `secp256r1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeniedSignatureScheme(u8);

impl From<SignatureScheme> for DeniedSignatureScheme {
    fn from(scheme: SignatureScheme) -> Self {
        Self(scheme.flag())
    }
}

impl fmt::Display for DeniedSignatureScheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match SignatureScheme::from_flag_byte(&self.0) {
            Ok(scheme) => write!(f, "{scheme}"),
            Err(_) => write!(f, "unknown({:#04x})", self.0),
        }
    }
}

impl FromStr for DeniedSignatureScheme {
    type Err = String;

    /// Parses a scheme name, or the `unknown(0xNN)` form that `Display` writes for a flag
    /// byte this binary does not know.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let unknown_flag = s
            .strip_prefix("unknown(0x")
            .and_then(|rest| rest.strip_suffix(')'))
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        if let Some(flag) = unknown_flag {
            return Ok(Self(flag));
        }
        SignatureScheme::from_str(s)
            .map(Self::from)
            .map_err(|_| format!("unknown signature scheme: {s}"))
    }
}

impl Serialize for DeniedSignatureScheme {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            serializer.collect_str(self)
        } else {
            self.0.serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for DeniedSignatureScheme {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if deserializer.is_human_readable() {
            let name = String::deserialize(deserializer)?;
            name.parse().map_err(serde::de::Error::custom)
        } else {
            u8::deserialize(deserializer).map(Self)
        }
    }
}

/// The rules carried by `SharedTransactionDenyConfigV1`. The BCS layout is frozen.
#[derive(Clone, Debug, Default, Hash, PartialEq, Eq, Deserialize, Serialize)]
pub struct TransactionDenyRulesV1 {
    pub object_deny_list: BTreeSet<ObjectID>,
    pub package_deny_list: BTreeSet<ObjectID>,
    pub address_deny_list: BTreeSet<SuiAddress>,
    pub package_publish_disabled: bool,
    pub package_upgrade_disabled: bool,
    pub shared_object_disabled: bool,
    pub user_transaction_disabled: bool,
    pub gasless_disabled: bool,
    pub receiving_objects_disabled: bool,
    pub zklogin_sig_disabled: bool,
    pub zklogin_disabled_providers: BTreeSet<String>,
}

impl TransactionDenyRulesV1 {
    /// Convert `rules`, dropping `denied_signature_schemes`, which V1 cannot represent.
    // TODO: remove once protocol version 147, which enables `share_transaction_deny_config_v2`,
    // is active on all networks and validators no longer send V1.
    pub fn from_rules_lossy(rules: TransactionDenyRules) -> Self {
        if !rules.denied_signature_schemes.is_empty() {
            tracing::warn!(
                denied_signature_schemes = ?rules.denied_signature_schemes,
                "Discarding denied_signature_schemes: V1 deny rules cannot represent them",
            );
        }
        let TransactionDenyRules {
            object_deny_list,
            package_deny_list,
            address_deny_list,
            package_publish_disabled,
            package_upgrade_disabled,
            shared_object_disabled,
            user_transaction_disabled,
            gasless_disabled,
            receiving_objects_disabled,
            zklogin_sig_disabled,
            zklogin_disabled_providers,
            denied_signature_schemes: _,
        } = rules;
        Self {
            object_deny_list,
            package_deny_list,
            address_deny_list,
            package_publish_disabled,
            package_upgrade_disabled,
            shared_object_disabled,
            user_transaction_disabled,
            gasless_disabled,
            receiving_objects_disabled,
            zklogin_sig_disabled,
            zklogin_disabled_providers,
        }
    }

    /// The size limit applies to the V1 encoding, so that the validity of a V1 message does
    /// not depend on the layout of `TransactionDenyRules`.
    pub fn check_share_limits(&self) -> Result<(), String> {
        TransactionDenyRules::from(self.clone())
            .check_share_limits_with_size(bcs::serialized_size(self))
    }
}

impl From<TransactionDenyRulesV1> for TransactionDenyRules {
    fn from(rules: TransactionDenyRulesV1) -> Self {
        let TransactionDenyRulesV1 {
            object_deny_list,
            package_deny_list,
            address_deny_list,
            package_publish_disabled,
            package_upgrade_disabled,
            shared_object_disabled,
            user_transaction_disabled,
            gasless_disabled,
            receiving_objects_disabled,
            zklogin_sig_disabled,
            zklogin_disabled_providers,
        } = rules;
        Self {
            object_deny_list,
            package_deny_list,
            address_deny_list,
            package_publish_disabled,
            package_upgrade_disabled,
            shared_object_disabled,
            user_transaction_disabled,
            gasless_disabled,
            receiving_objects_disabled,
            zklogin_sig_disabled,
            zklogin_disabled_providers,
            denied_signature_schemes: BTreeSet::new(),
        }
    }
}

impl TransactionDenyRules {
    /// Maximum total entry count across all set fields permitted in a single
    /// peer-broadcast deny rules message.
    pub const MAX_SHARE_ENTRIES: usize = 5_000;

    /// Maximum length, in bytes, of any single zkLogin provider string accepted from
    /// a peer recommendation. Real provider names are short (e.g. "Google", "Apple").
    pub const MAX_ZKLOGIN_PROVIDER_LENGTH: usize = 256;

    /// Maximum BCS-serialized size of a shared rules payload.
    pub const MAX_SHARE_SERIALIZED_BYTES: u64 = 200 * 1024;

    /// Union-merge another rules set into this one. Set fields are extended; boolean
    /// fields are OR'd.
    pub fn merge(&mut self, other: &Self) {
        self.object_deny_list
            .extend(other.object_deny_list.iter().copied());
        self.package_deny_list
            .extend(other.package_deny_list.iter().copied());
        self.address_deny_list
            .extend(other.address_deny_list.iter().copied());
        self.package_publish_disabled |= other.package_publish_disabled;
        self.package_upgrade_disabled |= other.package_upgrade_disabled;
        self.shared_object_disabled |= other.shared_object_disabled;
        self.user_transaction_disabled |= other.user_transaction_disabled;
        self.gasless_disabled |= other.gasless_disabled;
        self.receiving_objects_disabled |= other.receiving_objects_disabled;
        self.zklogin_sig_disabled |= other.zklogin_sig_disabled;
        self.zklogin_disabled_providers
            .extend(other.zklogin_disabled_providers.iter().cloned());
        self.denied_signature_schemes
            .extend(other.denied_signature_schemes.iter().copied());
    }

    /// Returns true if `self` contains every rule in `other`: each set field of
    /// `other` is a subset of `self`'s, and every boolean set in `other` is set in
    /// `self`. A peer's proposal "votes for" a pre-listed config only when it is a
    /// superset of that config's rules.
    pub fn is_superset_of(&self, other: &Self) -> bool {
        self.object_deny_list.is_superset(&other.object_deny_list)
            && self.package_deny_list.is_superset(&other.package_deny_list)
            && self.address_deny_list.is_superset(&other.address_deny_list)
            && self
                .zklogin_disabled_providers
                .is_superset(&other.zklogin_disabled_providers)
            && self
                .denied_signature_schemes
                .is_superset(&other.denied_signature_schemes)
            && (self.package_publish_disabled || !other.package_publish_disabled)
            && (self.package_upgrade_disabled || !other.package_upgrade_disabled)
            && (self.shared_object_disabled || !other.shared_object_disabled)
            && (self.user_transaction_disabled || !other.user_transaction_disabled)
            && (self.gasless_disabled || !other.gasless_disabled)
            && (self.receiving_objects_disabled || !other.receiving_objects_disabled)
            && (self.zklogin_sig_disabled || !other.zklogin_sig_disabled)
    }

    /// Iterate the individual rule elements of this rules set: one item per deny-list
    /// entry and one per `true` boolean flag.
    pub fn elements(&self) -> impl Iterator<Item = DenyElement> + '_ {
        self.object_deny_list
            .iter()
            .map(|o| DenyElement::Object(*o))
            .chain(
                self.package_deny_list
                    .iter()
                    .map(|p| DenyElement::Package(*p)),
            )
            .chain(
                self.address_deny_list
                    .iter()
                    .map(|a| DenyElement::Address(*a)),
            )
            .chain(
                self.zklogin_disabled_providers
                    .iter()
                    .map(|p| DenyElement::ZkLoginProvider(p.clone())),
            )
            .chain(
                self.denied_signature_schemes
                    .iter()
                    .map(|s| DenyElement::SignatureScheme(*s)),
            )
            .chain(
                self.package_publish_disabled
                    .then_some(DenyElement::PackagePublishDisabled),
            )
            .chain(
                self.package_upgrade_disabled
                    .then_some(DenyElement::PackageUpgradeDisabled),
            )
            .chain(
                self.shared_object_disabled
                    .then_some(DenyElement::SharedObjectDisabled),
            )
            .chain(
                self.user_transaction_disabled
                    .then_some(DenyElement::UserTransactionDisabled),
            )
            .chain(
                self.gasless_disabled
                    .then_some(DenyElement::GaslessDisabled),
            )
            .chain(
                self.receiving_objects_disabled
                    .then_some(DenyElement::ReceivingObjectsDisabled),
            )
            .chain(
                self.zklogin_sig_disabled
                    .then_some(DenyElement::ZkLoginSigDisabled),
            )
    }

    /// Apply a single rule element to this rules set.
    pub fn apply_element(&mut self, element: &DenyElement) {
        match element {
            DenyElement::Object(o) => {
                self.object_deny_list.insert(*o);
            }
            DenyElement::Package(p) => {
                self.package_deny_list.insert(*p);
            }
            DenyElement::Address(a) => {
                self.address_deny_list.insert(*a);
            }
            DenyElement::ZkLoginProvider(p) => {
                self.zklogin_disabled_providers.insert(p.clone());
            }
            DenyElement::SignatureScheme(s) => {
                self.denied_signature_schemes.insert(*s);
            }
            DenyElement::PackagePublishDisabled => self.package_publish_disabled = true,
            DenyElement::PackageUpgradeDisabled => self.package_upgrade_disabled = true,
            DenyElement::SharedObjectDisabled => self.shared_object_disabled = true,
            DenyElement::UserTransactionDisabled => self.user_transaction_disabled = true,
            DenyElement::GaslessDisabled => self.gasless_disabled = true,
            DenyElement::ReceivingObjectsDisabled => self.receiving_objects_disabled = true,
            DenyElement::ZkLoginSigDisabled => self.zklogin_sig_disabled = true,
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    pub fn entry_count(&self) -> usize {
        self.object_deny_list.len()
            + self.package_deny_list.len()
            + self.address_deny_list.len()
            + self.zklogin_disabled_providers.len()
            + self.denied_signature_schemes.len()
    }

    /// Reject rules whose V2 encoding is too large to share via consensus. The consensus
    /// validator checks received V2 messages with it. Senders should call
    /// `transaction_deny_config_manager::check_share_limits`, which checks the encoding they send.
    pub fn check_share_limits(&self) -> Result<(), String> {
        self.check_share_limits_with_size(bcs::serialized_size(self))
    }

    fn check_share_limits_with_size(
        &self,
        serialized_size: bcs::Result<usize>,
    ) -> Result<(), String> {
        if self.entry_count() > Self::MAX_SHARE_ENTRIES {
            return Err(format!(
                "rules entry count {} exceeds limit ({})",
                self.entry_count(),
                Self::MAX_SHARE_ENTRIES,
            ));
        }
        for provider in &self.zklogin_disabled_providers {
            if provider.len() > Self::MAX_ZKLOGIN_PROVIDER_LENGTH {
                return Err(format!(
                    "zklogin provider name too long: {} bytes (max {})",
                    provider.len(),
                    Self::MAX_ZKLOGIN_PROVIDER_LENGTH,
                ));
            }
        }
        let serialized_size = serialized_size
            .map_err(|e| format!("failed to compute rules serialized size: {e}"))?
            as u64;
        if serialized_size > Self::MAX_SHARE_SERIALIZED_BYTES {
            return Err(format!(
                "rules serialized size {serialized_size} bytes exceeds limit ({})",
                Self::MAX_SHARE_SERIALIZED_BYTES,
            ));
        }
        Ok(())
    }
}

/// A single indivisible rule within a `TransactionDenyRules`: one deny-list entry or
/// one boolean kill switch. The "default" deny-config bucket votes on these
/// individually.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub enum DenyElement {
    Object(ObjectID),
    Package(ObjectID),
    Address(SuiAddress),
    ZkLoginProvider(String),
    SignatureScheme(DeniedSignatureScheme),
    PackagePublishDisabled,
    PackageUpgradeDisabled,
    SharedObjectDisabled,
    UserTransactionDisabled,
    GaslessDisabled,
    ReceivingObjectsDisabled,
    ZkLoginSigDisabled,
}

impl DenyElement {
    pub fn kind(&self) -> DenyElementKind {
        match self {
            DenyElement::Object(_) => DenyElementKind::Object,
            DenyElement::Package(_) => DenyElementKind::Package,
            DenyElement::Address(_) => DenyElementKind::Address,
            DenyElement::ZkLoginProvider(_) => DenyElementKind::ZkLoginProvider,
            DenyElement::SignatureScheme(_) => DenyElementKind::SignatureScheme,
            DenyElement::PackagePublishDisabled => DenyElementKind::PackagePublishDisabled,
            DenyElement::PackageUpgradeDisabled => DenyElementKind::PackageUpgradeDisabled,
            DenyElement::SharedObjectDisabled => DenyElementKind::SharedObjectDisabled,
            DenyElement::UserTransactionDisabled => DenyElementKind::UserTransactionDisabled,
            DenyElement::GaslessDisabled => DenyElementKind::GaslessDisabled,
            DenyElement::ReceivingObjectsDisabled => DenyElementKind::ReceivingObjectsDisabled,
            DenyElement::ZkLoginSigDisabled => DenyElementKind::ZkLoginSigDisabled,
        }
    }
}

/// A `DenyElement` stripped of its payload — the category that the per-kind default
/// buckets in `PeerDenySyncConfig` partition over.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DenyElementKind {
    Object,
    Package,
    Address,
    ZkLoginProvider,
    SignatureScheme,
    PackagePublishDisabled,
    PackageUpgradeDisabled,
    SharedObjectDisabled,
    UserTransactionDisabled,
    GaslessDisabled,
    ReceivingObjectsDisabled,
    ZkLoginSigDisabled,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base_types::dbg_addr;

    #[test]
    fn merge_unions_sets_and_ors_bools() {
        let mut a = TransactionDenyRules::default();
        a.object_deny_list.insert(ObjectID::from_single_byte(1));
        a.address_deny_list.insert(dbg_addr(2));
        a.package_publish_disabled = true;

        let mut b = TransactionDenyRules::default();
        b.object_deny_list.insert(ObjectID::from_single_byte(3));
        b.address_deny_list.insert(dbg_addr(2));
        b.user_transaction_disabled = true;
        b.zklogin_disabled_providers.insert("Google".to_string());
        a.denied_signature_schemes
            .insert(SignatureScheme::Secp256r1.into());
        b.denied_signature_schemes
            .insert(SignatureScheme::PasskeyAuthenticator.into());

        a.merge(&b);

        assert_eq!(a.object_deny_list.len(), 2);
        assert!(a.object_deny_list.contains(&ObjectID::from_single_byte(1)));
        assert!(a.object_deny_list.contains(&ObjectID::from_single_byte(3)));
        assert_eq!(a.address_deny_list.len(), 1);
        assert!(a.package_publish_disabled);
        assert!(a.user_transaction_disabled);
        assert!(a.zklogin_disabled_providers.contains("Google"));
        assert_eq!(
            a.denied_signature_schemes,
            [
                SignatureScheme::Secp256r1.into(),
                SignatureScheme::PasskeyAuthenticator.into()
            ]
            .into()
        );
    }

    #[test]
    fn entry_count_sums_set_lengths() {
        let mut r = TransactionDenyRules::default();
        r.object_deny_list.insert(ObjectID::from_single_byte(1));
        r.object_deny_list.insert(ObjectID::from_single_byte(2));
        r.package_deny_list.insert(ObjectID::from_single_byte(3));
        r.address_deny_list.insert(dbg_addr(4));
        r.zklogin_disabled_providers.insert("a".to_string());
        assert_eq!(r.entry_count(), 5);
    }

    #[test]
    fn is_superset_of_sets_and_bools() {
        let mut larger = TransactionDenyRules::default();
        larger
            .object_deny_list
            .insert(ObjectID::from_single_byte(1));
        larger
            .object_deny_list
            .insert(ObjectID::from_single_byte(2));
        larger.package_publish_disabled = true;

        let mut smaller = TransactionDenyRules::default();
        smaller
            .object_deny_list
            .insert(ObjectID::from_single_byte(1));
        smaller.package_publish_disabled = true;

        assert!(larger.is_superset_of(&smaller));
        assert!(larger.is_superset_of(&TransactionDenyRules::default()));
        assert!(!smaller.is_superset_of(&larger));

        // A boolean set in `other` but not `self` breaks the superset relation.
        let mut other_bool = TransactionDenyRules::default();
        other_bool
            .object_deny_list
            .insert(ObjectID::from_single_byte(1));
        other_bool.user_transaction_disabled = true;
        assert!(!larger.is_superset_of(&other_bool));

        // Denied signature schemes follow the same subset rule as the other sets.
        larger
            .denied_signature_schemes
            .insert(SignatureScheme::Secp256r1.into());
        larger
            .denied_signature_schemes
            .insert(SignatureScheme::PasskeyAuthenticator.into());
        smaller
            .denied_signature_schemes
            .insert(SignatureScheme::Secp256r1.into());
        assert!(larger.is_superset_of(&smaller));
        smaller
            .denied_signature_schemes
            .insert(SignatureScheme::ED25519.into());
        assert!(!larger.is_superset_of(&smaller));
    }

    #[test]
    fn deny_element_kind_matches_variant() {
        let mut rules = TransactionDenyRules::default();
        rules.object_deny_list.insert(ObjectID::from_single_byte(1));
        rules
            .package_deny_list
            .insert(ObjectID::from_single_byte(2));
        rules.address_deny_list.insert(dbg_addr(3));
        rules
            .zklogin_disabled_providers
            .insert("Google".to_string());
        rules
            .denied_signature_schemes
            .insert(SignatureScheme::Secp256r1.into());
        rules.package_publish_disabled = true;
        rules.package_upgrade_disabled = true;
        rules.shared_object_disabled = true;
        rules.user_transaction_disabled = true;
        rules.gasless_disabled = true;
        rules.receiving_objects_disabled = true;
        rules.zklogin_sig_disabled = true;

        let expected_kinds = [
            DenyElementKind::Object,
            DenyElementKind::Package,
            DenyElementKind::Address,
            DenyElementKind::ZkLoginProvider,
            DenyElementKind::SignatureScheme,
            DenyElementKind::PackagePublishDisabled,
            DenyElementKind::PackageUpgradeDisabled,
            DenyElementKind::SharedObjectDisabled,
            DenyElementKind::UserTransactionDisabled,
            DenyElementKind::GaslessDisabled,
            DenyElementKind::ReceivingObjectsDisabled,
            DenyElementKind::ZkLoginSigDisabled,
        ];

        let actual_kinds: BTreeSet<DenyElementKind> = rules.elements().map(|e| e.kind()).collect();
        let expected: BTreeSet<DenyElementKind> = expected_kinds.iter().copied().collect();
        assert_eq!(actual_kinds, expected);
    }

    /// A payload within the entry and per-string caps can still exceed the wire
    /// budget: ~1,100 max-length provider strings BCS-encode past the serialized-size
    /// limit while sitting at a fifth of the entry cap.
    #[test]
    fn check_share_limits_bounds_serialized_size() {
        let rules = TransactionDenyRules {
            zklogin_disabled_providers: (0..1_100)
                .map(|i| {
                    format!(
                        "{i:0>width$}",
                        width = TransactionDenyRules::MAX_ZKLOGIN_PROVIDER_LENGTH
                    )
                })
                .collect(),
            ..Default::default()
        };
        assert!(rules.entry_count() < TransactionDenyRules::MAX_SHARE_ENTRIES);
        let err = rules.check_share_limits().unwrap_err();
        assert!(err.contains("serialized size"), "{err}");

        // A maximal all-ID config stays within the byte budget: the entry cap is the
        // binding limit for fixed-size entries.
        let max_ids = TransactionDenyRules {
            object_deny_list: (0..TransactionDenyRules::MAX_SHARE_ENTRIES)
                .map(|i| {
                    let mut bytes = [0u8; ObjectID::LENGTH];
                    bytes[..8].copy_from_slice(&(i as u64).to_be_bytes());
                    ObjectID::from_bytes(bytes).unwrap()
                })
                .collect(),
            ..Default::default()
        };
        assert_eq!(
            max_ids.entry_count(),
            TransactionDenyRules::MAX_SHARE_ENTRIES
        );
        max_ids.check_share_limits().unwrap();
    }

    /// `unknown` stands for a scheme that only a newer binary defines.
    #[test]
    fn denied_signature_scheme_encodings() {
        let r1 = DeniedSignatureScheme::from(SignatureScheme::Secp256r1);
        assert_eq!(bcs::to_bytes(&r1).unwrap(), vec![0x02]);
        assert_eq!(serde_json::to_string(&r1).unwrap(), "\"secp256r1\"");
        assert_eq!(
            serde_json::from_str::<DeniedSignatureScheme>("\"secp256r1\"").unwrap(),
            r1
        );
        assert!(serde_json::from_str::<DeniedSignatureScheme>("\"rot13\"").is_err());

        let unknown: DeniedSignatureScheme = bcs::from_bytes(&[0xf0]).unwrap();
        assert_eq!(bcs::to_bytes(&unknown).unwrap(), vec![0xf0]);
        assert_eq!(
            serde_json::to_string(&unknown).unwrap(),
            "\"unknown(0xf0)\""
        );
        assert_eq!(
            serde_json::from_str::<DeniedSignatureScheme>("\"unknown(0xf0)\"").unwrap(),
            unknown
        );
        assert!(serde_json::from_str::<DeniedSignatureScheme>("\"unknown(0xfff)\"").is_err());
    }

    /// Pins the BCS layouts carried by the V1 and V2 consensus messages.
    #[test]
    fn shared_rules_bcs_layouts() {
        let check = |rules: TransactionDenyRules, v1: &[u8], schemes: &[u8]| {
            assert_eq!(bcs::to_bytes(&rules).unwrap(), [v1, schemes].concat());
            let rules_v1 = TransactionDenyRulesV1::from_rules_lossy(rules.clone());
            assert_eq!(bcs::to_bytes(&rules_v1).unwrap(), v1);
            assert_eq!(
                TransactionDenyRules::from(rules_v1),
                TransactionDenyRules {
                    denied_signature_schemes: BTreeSet::new(),
                    ..rules
                }
            );
        };

        check(
            TransactionDenyRules {
                object_deny_list: [ObjectID::new([1; 32])].into(),
                package_deny_list: [ObjectID::new([2; 32])].into(),
                address_deny_list: [SuiAddress::from_bytes([3; 32]).unwrap()].into(),
                zklogin_disabled_providers: ["a".to_string()].into(),
                denied_signature_schemes: [SignatureScheme::Secp256r1.into()].into(),
                ..Default::default()
            },
            &[
                &[1][..],
                &[1; 32],
                &[1],
                &[2; 32],
                &[1],
                &[3; 32],
                &[0; 7],
                &[1, 1, b'a'],
            ]
            .concat(),
            &[1, 2],
        );

        let set_flag: [fn(&mut TransactionDenyRules); 7] = [
            |r| r.package_publish_disabled = true,
            |r| r.package_upgrade_disabled = true,
            |r| r.shared_object_disabled = true,
            |r| r.user_transaction_disabled = true,
            |r| r.gasless_disabled = true,
            |r| r.receiving_objects_disabled = true,
            |r| r.zklogin_sig_disabled = true,
        ];
        for (i, set_flag) in set_flag.into_iter().enumerate() {
            let mut rules = TransactionDenyRules::default();
            set_flag(&mut rules);
            // Three empty lists precede the flags, and one follows them.
            let mut v1 = [0; 11];
            v1[3 + i] = 1;
            check(rules, &v1, &[0]);
        }
    }

    #[test]
    fn elements_round_trips_through_apply_element() {
        let mut original = TransactionDenyRules::default();
        original
            .object_deny_list
            .insert(ObjectID::from_single_byte(1));
        original
            .package_deny_list
            .insert(ObjectID::from_single_byte(2));
        original.address_deny_list.insert(dbg_addr(3));
        original
            .zklogin_disabled_providers
            .insert("Google".to_string());
        original
            .denied_signature_schemes
            .insert(SignatureScheme::Secp256r1.into());
        original.package_publish_disabled = true;
        original.user_transaction_disabled = true;
        original.zklogin_sig_disabled = true;

        let elements: Vec<DenyElement> = original.elements().collect();
        assert_eq!(elements.len(), 8);

        let mut rebuilt = TransactionDenyRules::default();
        for element in &elements {
            rebuilt.apply_element(element);
        }
        assert_eq!(rebuilt, original);
    }
}
