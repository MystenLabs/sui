// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! The start state of an epoch, which the rules of the requests served in the epoch come from.

use sui_kvstore::tables::epochs;
use sui_rpc_api::RpcError;
use sui_types::committee::EpochId;
use sui_types::sui_system_state::SuiSystemStateTrait;
use sui_types::sui_system_state::epoch_start_sui_system_state::EpochStartSystemState;

use crate::bigtable_client::BigTableClient;

/// The start state of `epoch`, from the system state in its `epochs` row. `Internal` if the row
/// has no system state, or holds the system state of another epoch.
pub(crate) async fn epoch_start_state(
    client: &BigTableClient,
    epoch: EpochId,
) -> Result<EpochStartSystemState, RpcError> {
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
    Ok(system_state.into_epoch_start_state())
}
