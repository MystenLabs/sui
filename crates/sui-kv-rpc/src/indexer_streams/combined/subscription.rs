// Copyright (c) Mysten Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

use anyhow::Context as _;
use bytes::Bytes;
use rand::Rng;
use sui_kvstore::rpc::proto::v1alpha::SubscribeObjectVersionsRequest;
use sui_kvstore::rpc::proto::v1alpha::SubscribeObjectVersionsResponse;
use sui_kvstore::rpc::proto::v1alpha::SubscribeWatermarksRequest;
use sui_kvstore::rpc::proto::v1alpha::SubscribeWatermarksResponse;
use sui_kvstore::rpc::proto::v1alpha::watermark_service_client::WatermarkServiceClient;
use sui_kvstore::rpc::watermark_service::LEGACY_FALLBACK_HEADER;
use sui_kvstore::rpc::watermark_service::OBJECT_VERSION_SCHEMA_VERSION;
use sui_kvstore::rpc::watermark_service::decode_watermark;
use sui_kvstore::streamed_watermarks::FIRST_RESPONSE_TIMEOUT;
use tokio::time::sleep;
use tokio::time::timeout;
use tonic::Code;
use tonic::Status;
use tonic::Streaming;
use tonic::transport::Endpoint;
use tracing::debug;
use tracing::warn;

use super::Position;
use super::VersionStreams;
use crate::KvRpcServer;

const LEGACY_REPROBE: Duration = Duration::from_secs(30);

/// One task owns each endpoint. Even during a probe only this task can publish a response.
pub(super) async fn follow(server: KvRpcServer, endpoint: Endpoint) -> anyhow::Result<()> {
    let streams = server.version_streams.get().unwrap();
    let mut failing = false;
    loop {
        match follow_once(&server, streams, &endpoint, &mut failing).await {
            Ok(()) => streams.event("ended"),
            Err(error) => {
                streams.event("failure");
                if failing {
                    debug!(url = %endpoint.uri(), "Object version subscription failed: {error:#}");
                } else {
                    warn!(url = %endpoint.uri(), "Object version subscription failed: {error:#}");
                    failing = true;
                }
            }
        }
        let delay = rand::thread_rng().gen_range(250..=750);
        sleep(Duration::from_millis(delay)).await;
    }
}

struct Subscription {
    stream: Streaming<SubscribeObjectVersionsResponse>,
    cursor: u64,
}

async fn follow_once(
    server: &KvRpcServer,
    streams: &VersionStreams,
    endpoint: &Endpoint,
    failing: &mut bool,
) -> anyhow::Result<()> {
    let Subscription {
        mut stream,
        mut cursor,
    } = match subscribe(server, streams, endpoint).await {
        Ok(stream) => stream,
        Err(error)
            if error.downcast_ref::<Status>().map(Status::code) == Some(Code::Unimplemented) =>
        {
            streams.event("unsupported");
            // Keep consuming numbers until a probe applies a valid frame. A legacy
            // disconnect cancels any unfinished probe.
            tokio::select! {
                result = consume_legacy(server, streams, endpoint, failing) => return result,
                upgraded = wait_for_upgrade(server, streams, endpoint) => upgraded?,
            }
        }
        Err(error) => return Err(error),
    };
    *failing = false;
    streams.event("subscribed");
    while let Some(response) = stream.message().await? {
        cursor = streams.apply(server, Position::Update(cursor), response)?;
    }
    Ok(())
}

async fn wait_for_upgrade(
    server: &KvRpcServer,
    streams: &VersionStreams,
    endpoint: &Endpoint,
) -> anyhow::Result<Subscription> {
    loop {
        sleep(LEGACY_REPROBE).await;
        match subscribe(server, streams, endpoint).await {
            Ok(stream) => return Ok(stream),
            Err(error) => match error.downcast_ref::<Status>().map(Status::code) {
                Some(Code::Unimplemented) => streams.event("unsupported"),
                // The writer explicitly rejected our chain or schema. Other errors
                // before the first frame don't invalidate the established stream.
                Some(Code::FailedPrecondition) => return Err(error),
                _ => streams.event("probe_failure"),
            },
        }
    }
}

async fn consume_legacy(
    server: &KvRpcServer,
    streams: &VersionStreams,
    endpoint: &Endpoint,
    failing: &mut bool,
) -> anyhow::Result<()> {
    let (mut stream, first) = timeout(FIRST_RESPONSE_TIMEOUT, async {
        let channel = endpoint.connect().await?;
        // This connection can reach a different pod than the combined handshake.
        let mut request = tonic::Request::new(SubscribeWatermarksRequest {});
        request.metadata_mut().insert(
            LEGACY_FALLBACK_HEADER,
            tonic::metadata::MetadataValue::from_static("1"),
        );
        let mut stream = WatermarkServiceClient::new(channel)
            .subscribe_watermarks(request)
            .await?
            .into_inner();
        let first = stream
            .message()
            .await?
            .context("empty watermark subscription")?;
        anyhow::Ok((stream, first))
    })
    .await
    .context("timed out establishing watermark subscription")??;
    *failing = false;
    apply_legacy(server, streams, first);
    while let Some(response) = stream.message().await? {
        apply_legacy(server, streams, response);
    }
    Ok(())
}

fn apply_legacy(
    server: &KvRpcServer,
    streams: &VersionStreams,
    response: SubscribeWatermarksResponse,
) {
    let updates = response
        .watermarks
        .into_iter()
        .filter_map(decode_watermark)
        .filter_map(|(name, watermark)| {
            let name = server.served_pipelines.names().find(|&n| n == name)?;
            Some((name, watermark))
        })
        .collect();
    streams.apply_legacy(server, updates);
}

async fn subscribe(
    server: &KvRpcServer,
    streams: &VersionStreams,
    endpoint: &Endpoint,
) -> anyhow::Result<Subscription> {
    let resume_after = streams.frontier.lock().cursor();
    let (stream, initial) = timeout(FIRST_RESPONSE_TIMEOUT, async {
        let channel = endpoint.connect().await?;
        let mut stream = WatermarkServiceClient::new(channel)
            .subscribe_object_versions(SubscribeObjectVersionsRequest {
                chain_genesis_digest: Some(Bytes::copy_from_slice(server.chain_id.as_bytes())),
                index_schema_version: Some(OBJECT_VERSION_SCHEMA_VERSION),
                resume_after,
            })
            .await?
            .into_inner();
        let initial = stream
            .message()
            .await?
            .context("empty version subscription")?;
        anyhow::Ok((stream, initial))
    })
    .await
    .context("timed out establishing version subscription")??;
    let cursor = streams.apply(server, Position::Initial(resume_after), initial)?;
    Ok(Subscription { stream, cursor })
}
