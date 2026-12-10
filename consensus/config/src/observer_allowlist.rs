// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::{collections::BTreeSet, sync::Arc};

use fastcrypto::{
    ed25519::Ed25519PublicKey,
    encoding::{Encoding, Hex},
    traits::ToFromBytes,
};
use parking_lot::RwLock;

use crate::NetworkPublicKey;

/// An empty restricted set denies admission, unlike the startup allow-all mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ObserverAdmission {
    AllowAll,
    Restricted(BTreeSet<NetworkPublicKey>),
}

/// Clones share runtime admission state across consensus epochs.
#[derive(Clone, Debug)]
pub struct ObserverAllowlist(Arc<RwLock<ObserverAdmission>>);

impl ObserverAllowlist {
    pub(crate) fn from_startup(keys: &[String]) -> Self {
        // Preserve startup behavior: invalid entries are logged and skipped, and an
        // empty parsed set allows everyone. Runtime inputs are validated separately.
        let keys: BTreeSet<_> = keys
            .iter()
            .filter_map(|key| match parse_observer_public_key(key) {
                Ok(key) => Some(key),
                Err(err) => {
                    tracing::error!("Failed to parse observer public key: {err}");
                    None
                }
            })
            .collect();
        let admission = if keys.is_empty() {
            ObserverAdmission::AllowAll
        } else {
            ObserverAdmission::Restricted(keys)
        };
        Self(Arc::new(RwLock::new(admission)))
    }

    pub fn snapshot(&self) -> ObserverAdmission {
        self.0.read().clone()
    }

    pub fn allowed(&self, key: &NetworkPublicKey) -> bool {
        match &*self.0.read() {
            ObserverAdmission::AllowAll => true,
            ObserverAdmission::Restricted(keys) => keys.contains(key),
        }
    }

    pub fn add(&self, key: NetworkPublicKey) {
        let mut admission = self.0.write();
        if matches!(*admission, ObserverAdmission::AllowAll) {
            *admission = ObserverAdmission::Restricted(BTreeSet::new());
        }
        if let ObserverAdmission::Restricted(keys) = &mut *admission {
            keys.insert(key);
        }
    }

    pub fn remove(&self, key: &NetworkPublicKey) {
        if let ObserverAdmission::Restricted(keys) = &mut *self.0.write() {
            keys.remove(key);
        }
    }
}

/// Runtime callers must validate the entire key before changing admission state.
pub fn parse_observer_public_key(key: &str) -> Result<NetworkPublicKey, String> {
    let bytes = Hex::decode(key).map_err(|err| format!("invalid hex public key: {err}"))?;
    Ed25519PublicKey::from_bytes(&bytes)
        .map(NetworkPublicKey::new)
        .map_err(|err| format!("invalid Ed25519 public key: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{NetworkKeyPair, ObserverParameters};

    fn key() -> NetworkPublicKey {
        NetworkKeyPair::generate(&mut rand::thread_rng()).public()
    }

    #[tokio::test]
    async fn admission_transitions_and_idempotency() {
        let params = ObserverParameters::default();
        let list = params.runtime_allowlist();
        let first = key();
        let other = key();
        assert_eq!(list.snapshot(), ObserverAdmission::AllowAll);
        list.remove(&first);
        assert!(list.allowed(&other));
        list.add(first.clone());
        list.add(first.clone());
        assert!(list.allowed(&first));
        assert!(!list.allowed(&other));
        assert_eq!(
            list.snapshot(),
            ObserverAdmission::Restricted(BTreeSet::from([first.clone()]))
        );
        list.remove(&other);
        list.remove(&first);
        list.remove(&first);
        assert_eq!(
            list.snapshot(),
            ObserverAdmission::Restricted(BTreeSet::new())
        );
        assert!(!list.allowed(&first));
        assert!(!list.allowed(&other));
    }

    #[tokio::test]
    async fn epoch_clones_retain_changes_but_restart_reloads_startup() {
        let first = key();
        let added = key();
        let params = ObserverParameters {
            allowlist: vec![Hex::encode(first.to_bytes())],
            ..Default::default()
        };
        // Epoch configuration can be cloned before the state is first used.
        let next_epoch = params.clone();
        let startup = serde_yaml::to_string(&params).unwrap();
        params.runtime_allowlist().remove(&first);
        next_epoch.runtime_allowlist().add(added.clone());
        assert_eq!(
            next_epoch.runtime_allowlist().snapshot(),
            ObserverAdmission::Restricted(BTreeSet::from([added]))
        );
        assert_eq!(
            params.runtime_allowlist().snapshot(),
            next_epoch.runtime_allowlist().snapshot()
        );
        assert_eq!(startup, serde_yaml::to_string(&params).unwrap());
        let restarted: ObserverParameters = serde_yaml::from_str(&startup).unwrap();
        assert_eq!(
            restarted.runtime_allowlist().snapshot(),
            ObserverAdmission::Restricted(BTreeSet::from([first]))
        );
        let empty_startup = ObserverParameters::default();
        let transient = key();
        empty_startup.runtime_allowlist().add(transient.clone());
        empty_startup.runtime_allowlist().remove(&transient);
        assert_eq!(
            empty_startup.runtime_allowlist().snapshot(),
            ObserverAdmission::Restricted(BTreeSet::new())
        );
        let empty_restart: ObserverParameters =
            serde_yaml::from_str(&serde_yaml::to_string(&empty_startup).unwrap()).unwrap();
        assert_eq!(
            empty_restart.runtime_allowlist().snapshot(),
            ObserverAdmission::AllowAll
        );
    }

    #[tokio::test]
    async fn concurrent_mutations_do_not_lose_updates() {
        let params = ObserverParameters::default();
        let list = params.runtime_allowlist();
        let keys: Vec<_> = (0..32).map(|_| key()).collect();
        let barrier = &std::sync::Barrier::new(keys.len());
        std::thread::scope(|scope| {
            for key in &keys {
                scope.spawn(move || {
                    barrier.wait();
                    list.add(key.clone());
                });
            }
        });
        assert_eq!(
            list.snapshot(),
            ObserverAdmission::Restricted(keys.iter().cloned().collect())
        );
        let additions: Vec<_> = (0..16).map(|_| key()).collect();
        std::thread::scope(|scope| {
            for key in &keys[..16] {
                scope.spawn(move || {
                    barrier.wait();
                    list.remove(key);
                });
            }
            for key in &additions {
                scope.spawn(move || {
                    barrier.wait();
                    list.add(key.clone());
                });
            }
        });
        assert_eq!(
            list.snapshot(),
            ObserverAdmission::Restricted(keys[16..].iter().chain(&additions).cloned().collect())
        );
    }

    #[tokio::test]
    async fn runtime_key_validation_and_legacy_startup_behavior() {
        assert!(parse_observer_public_key("not hex").is_err());
        assert!(parse_observer_public_key("abcd").is_err());
        let valid = key();
        assert_eq!(
            parse_observer_public_key(&Hex::encode(valid.to_bytes())).unwrap(),
            valid
        );
        let params = ObserverParameters {
            allowlist: vec!["invalid".into()],
            ..Default::default()
        };
        assert_eq!(
            params.runtime_allowlist().snapshot(),
            ObserverAdmission::AllowAll
        );
    }
}
