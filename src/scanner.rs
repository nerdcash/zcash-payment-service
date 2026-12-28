use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    future::Future,
    hash::Hash,
    sync::{Mutex, OnceLock},
    time::Duration,
};

use http::Uri;
use tokio::time::sleep;
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};
use tonic::{Code, Status};

use zcash_client_backend::{
    data_api::ScannedBlock,
    proto::{
        compact_formats::CompactBlock,
        service::{
            compact_tx_streamer_client::CompactTxStreamerClient, BlockId, BlockRange, ChainSpec,
            Empty, GetMempoolTxRequest, RawTransaction, TreeState, TxFilter,
        },
    },
    scanning::{scan_block, ScanningKeys, SpendIdentifiers},
};
use zcash_keys::keys::UnifiedIncomingViewingKey;
use zcash_primitives::transaction::Transaction;
use zcash_protocol::consensus::{BlockHeight, BranchId};
use zip32::Scope;

use crate::{
    error::AppError,
    zcash::{consensus_network, scanning_keys_from_uivk},
};

const LIGHTWALLETD_RETRY_ATTEMPT_LIMIT: u32 = 3;
const LIGHTWALLETD_RETRY_DELAY: Duration = Duration::from_secs(2);
/// Bounds how long a TCP connect or TLS handshake to lightwalletd may take.
const LIGHTWALLETD_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Interval between HTTP/2 PINGs on the shared lightwalletd connection.
/// A silently dropped connection otherwise hangs every call multiplexed on it
/// until the OS gives up on TCP retransmits, which can take many minutes.
const LIGHTWALLETD_HTTP2_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
/// How long to wait for a PING acknowledgement before closing the connection.
const LIGHTWALLETD_HTTP2_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(10);
/// Upper bound on a unary lightwalletd request (or a short snapshot stream).
const LIGHTWALLETD_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// While parked on the mempool stream, also poll the chain tip this often so a
/// stalled stream cannot delay block scanning.
pub const MEMPOOL_STREAM_TIP_POLL_INTERVAL: Duration = Duration::from_secs(15);

fn lightwalletd_channels() -> &'static Mutex<HashMap<String, Channel>> {
    static CHANNELS: OnceLock<Mutex<HashMap<String, Channel>>> = OnceLock::new();
    CHANNELS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn parse_lightwalletd_uri(lightwalletd_url: &str) -> Result<Uri, AppError> {
    lightwalletd_url.parse::<Uri>().map_err(|error| {
        AppError::InvalidConfig(format!(
            "LIGHTWALLETD_URL must be a valid URI; got {lightwalletd_url}: {error}"
        ))
    })
}

fn remove_lightwalletd_channel(lightwalletd_url: &str) {
    if let Ok(mut channels) = lightwalletd_channels().lock() {
        channels.remove(lightwalletd_url);
    }
}

async fn get_lightwalletd_channel(lightwalletd_url: &str) -> Result<Channel, AppError> {
    {
        let channels = lightwalletd_channels()
            .lock()
            .map_err(|_| AppError::Wallet("lightwalletd channel cache lock was poisoned".into()))?;
        if let Some(channel) = channels.get(lightwalletd_url) {
            return Ok(channel.clone());
        }
    }

    let uri = parse_lightwalletd_uri(lightwalletd_url)?;
    let mut endpoint = Endpoint::from_shared(lightwalletd_url.to_string())
        .map_err(|error| {
            AppError::InvalidConfig(format!(
                "LIGHTWALLETD_URL must be a valid endpoint; got {lightwalletd_url}: {error}"
            ))
        })?
        .connect_timeout(LIGHTWALLETD_CONNECT_TIMEOUT)
        .tcp_keepalive(Some(LIGHTWALLETD_HTTP2_KEEPALIVE_INTERVAL))
        .http2_keep_alive_interval(LIGHTWALLETD_HTTP2_KEEPALIVE_INTERVAL)
        .keep_alive_timeout(LIGHTWALLETD_HTTP2_KEEPALIVE_TIMEOUT)
        .keep_alive_while_idle(true);

    if uri.scheme_str() == Some("https") {
        let host = uri.host().ok_or_else(|| {
            AppError::InvalidConfig(format!(
                "LIGHTWALLETD_URL must include a host when using https: {lightwalletd_url}"
            ))
        })?;
        let tls = ClientTlsConfig::new()
            .with_webpki_roots()
            .domain_name(host.to_string());
        endpoint = endpoint.tls_config(tls).map_err(|error| {
            AppError::InvalidConfig(format!(
                "failed to configure TLS for LIGHTWALLETD_URL {lightwalletd_url}: {error}"
            ))
        })?;
    }

    let channel = endpoint.connect().await.map_err(|error| {
        AppError::Wallet(format!(
            "failed to connect to lightwalletd at {lightwalletd_url}: {error}"
        ))
    })?;

    let mut channels = lightwalletd_channels()
        .lock()
        .map_err(|_| AppError::Wallet("lightwalletd channel cache lock was poisoned".into()))?;
    channels.insert(lightwalletd_url.to_string(), channel.clone());
    Ok(channel)
}

async fn get_lightwalletd_client(
    lightwalletd_url: &str,
) -> Result<CompactTxStreamerClient<Channel>, AppError> {
    Ok(CompactTxStreamerClient::new(
        get_lightwalletd_channel(lightwalletd_url).await?,
    ))
}

fn is_retryable_lightwalletd_error(error: &AppError) -> bool {
    matches!(error, AppError::Wallet(_))
}

async fn with_lightwalletd_retry<T, Operation, OperationFuture>(
    lightwalletd_url: &str,
    operation_name: &str,
    mut operation: Operation,
) -> Result<T, AppError>
where
    Operation: FnMut(CompactTxStreamerClient<Channel>) -> OperationFuture,
    OperationFuture: Future<Output = Result<T, AppError>>,
{
    let mut attempt = 0;
    loop {
        attempt += 1;

        let result = match get_lightwalletd_client(lightwalletd_url).await {
            Ok(client) => operation(client).await,
            Err(error) => Err(error),
        };

        match result {
            Ok(value) => return Ok(value),
            Err(error)
                if attempt < LIGHTWALLETD_RETRY_ATTEMPT_LIMIT
                    && is_retryable_lightwalletd_error(&error) =>
            {
                remove_lightwalletd_channel(lightwalletd_url);
                tracing::warn!(
                    attempt,
                    max_attempts = LIGHTWALLETD_RETRY_ATTEMPT_LIMIT,
                    lightwalletd_url,
                    operation = operation_name,
                    error = %error,
                    "lightwalletd request failed; retrying"
                );
                sleep(LIGHTWALLETD_RETRY_DELAY).await;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Fails a lightwalletd call that does not finish within `limit`, as a
/// retryable wallet error, so a stalled connection cannot hang the sync loop.
async fn with_request_timeout<T, F>(
    limit: Duration,
    lightwalletd_url: &str,
    operation_name: &str,
    future: F,
) -> Result<T, AppError>
where
    F: Future<Output = Result<T, AppError>>,
{
    match tokio::time::timeout(limit, future).await {
        Ok(result) => result,
        Err(_) => Err(AppError::Wallet(format!(
            "{operation_name} against {lightwalletd_url} timed out after {}s",
            limit.as_secs()
        ))),
    }
}

fn missing_mempool_transaction_is_benign(status: &Status) -> bool {
    matches!(status.code(), Code::NotFound)
        || (status.code() == Code::Unknown
            && (status
                .message()
                .contains("No such mempool or main chain transaction")
                || status.message().contains("Transaction not found")))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingPayment {
    pub txid_hex: String,
    pub mined_height: u32,
    pub sapling_received_zat: u64,
    pub orchard_received_zat: u64,
    pub ironwood_received_zat: u64,
    pub transaction_received_zat: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingReceipt {
    pub txid_hex: String,
    pub mined_height: u32,
    pub is_mempool: bool,
    pub pool: String,
    pub output_index: u16,
    pub value_zat: u64,
    pub receiver_fingerprint: Vec<u8>,
}

pub struct ScannedCompactBlockBatch<AccountId> {
    pub receipts: Vec<IncomingReceipt>,
    pub scanned_blocks: Vec<ScannedBlock<AccountId>>,
}

pub async fn fetch_compact_blocks_for_heights(
    lightwalletd_url: &str,
    heights: &[u32],
) -> Result<Vec<CompactBlock>, AppError> {
    let mut blocks = Vec::new();
    let unique_heights = heights.iter().copied().collect::<BTreeSet<_>>();
    for height in unique_heights {
        let mut fetched_blocks = with_lightwalletd_retry(
            lightwalletd_url,
            "fetch compact block by height",
            move |mut client| async move {
                let request = BlockRange {
                    start: Some(BlockId {
                        height: u64::from(height),
                        hash: vec![],
                    }),
                    end: Some(BlockId {
                        height: u64::from(height),
                        hash: vec![],
                    }),
                    pool_types: vec![],
                };

                let mut stream = client
                    .get_block_range(request)
                    .await
                    .map_err(|error| {
                        AppError::Wallet(format!(
                            "failed to request block {height} from {lightwalletd_url}: {error}"
                        ))
                    })?
                    .into_inner();

                let mut fetched_blocks = Vec::new();
                while let Some(block) = stream.message().await.map_err(|error| {
                    AppError::Wallet(format!(
                        "failed to read block stream for height {height} from {lightwalletd_url}: {error}"
                    ))
                })? {
                    fetched_blocks.push(block);
                }

                Ok(fetched_blocks)
            },
        )
        .await?;
        blocks.append(&mut fetched_blocks);
    }

    blocks.sort_by_key(|block| block.height);
    Ok(blocks)
}

pub async fn latest_block_height(lightwalletd_url: &str) -> Result<u32, AppError> {
    let response =
        with_lightwalletd_retry(lightwalletd_url, "fetch latest block", move |mut client| {
            with_request_timeout(
                LIGHTWALLETD_REQUEST_TIMEOUT,
                lightwalletd_url,
                "fetch latest block",
                async move {
                    client
                        .get_latest_block(ChainSpec::default())
                        .await
                        .map_err(|error| {
                            AppError::Wallet(format!(
                                "failed to fetch latest block from {lightwalletd_url}: {error}"
                            ))
                        })
                },
            )
        })
        .await?;
    u32::try_from(response.get_ref().height)
        .map_err(|_| AppError::Wallet("latest lightwalletd height overflowed u32".into()))
}

pub async fn fetch_tree_state(lightwalletd_url: &str, height: u32) -> Result<TreeState, AppError> {
    with_lightwalletd_retry(
        lightwalletd_url,
        "fetch tree state",
        move |mut client| async move {
            client
                .get_tree_state(BlockId {
                    height: u64::from(height),
                    hash: vec![],
                })
                .await
                .map(|response| response.into_inner())
                .map_err(|error| {
                    AppError::Wallet(format!(
                    "failed to fetch tree state at height {height} from {lightwalletd_url}: {error}"
                ))
                })
        },
    )
    .await
}

pub fn tree_state_to_chain_state(
    tree_state: &TreeState,
) -> Result<zcash_client_backend::data_api::chain::ChainState, AppError> {
    tree_state.to_chain_state().map_err(|error| {
        AppError::Wallet(format!(
            "failed to convert tree state at height {} into chain state: {error}",
            tree_state.height
        ))
    })
}

pub async fn wait_for_block_mempool_stream(
    lightwalletd_url: &str,
    expected_tip_height: u32,
) -> Result<(), AppError> {
    let mut stream = with_lightwalletd_retry(
        lightwalletd_url,
        "open mempool stream",
        move |mut client| async move {
            client
                .get_mempool_stream(Empty {})
                .await
                .map(|response| response.into_inner())
                .map_err(|error| {
                    AppError::Wallet(format!(
                        "failed to open mempool stream from {lightwalletd_url}: {error}"
                    ))
                })
        },
    )
    .await?;

    wait_for_block_mempool_stream_with(
        expected_tip_height,
        MEMPOOL_STREAM_TIP_POLL_INTERVAL,
        || latest_block_height(lightwalletd_url),
        || async {
            while stream
                .message()
                .await
                .map_err(|error| {
                    AppError::Wallet(format!(
                        "failed while waiting on mempool stream from {lightwalletd_url}: {error}"
                    ))
                })?
                .is_some()
            {}

            Ok(())
        },
    )
    .await
}

async fn wait_for_block_mempool_stream_with<
    LatestHeight,
    LatestHeightFuture,
    WaitForStream,
    WaitForStreamFuture,
>(
    expected_tip_height: u32,
    tip_poll_interval: Duration,
    mut latest_height: LatestHeight,
    wait_for_stream: WaitForStream,
) -> Result<(), AppError>
where
    LatestHeight: FnMut() -> LatestHeightFuture,
    LatestHeightFuture: Future<Output = Result<u32, AppError>>,
    WaitForStream: FnOnce() -> WaitForStreamFuture,
    WaitForStreamFuture: Future<Output = Result<(), AppError>>,
{
    if latest_height().await? > expected_tip_height {
        return Ok(());
    }

    // lightwalletd ends the mempool stream when a block is mined, but a stream
    // on a half-open connection may never end. Poll the tip independently so
    // block scanning keeps moving even if the stream stalls.
    let stream = wait_for_stream();
    tokio::pin!(stream);
    let mut interval = tokio::time::interval(tip_poll_interval);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval.tick().await;
    loop {
        tokio::select! {
            result = &mut stream => return result,
            _ = interval.tick() => {
                // Keep watching the stream while the tip request runs, so a
                // slow or retrying tip check never hides a stream close.
                let tip_check = latest_height();
                tokio::pin!(tip_check);
                let tip_height = tokio::select! {
                    result = &mut stream => return result,
                    tip_height = &mut tip_check => tip_height?,
                };
                if tip_height > expected_tip_height {
                    tracing::debug!(
                        expected_tip_height,
                        "chain tip advanced while the mempool stream was still open"
                    );
                    return Ok(());
                }
            }
        }
    }
}

pub async fn fetch_current_mempool_txids(lightwalletd_url: &str) -> Result<Vec<Vec<u8>>, AppError> {
    with_lightwalletd_retry(
        lightwalletd_url,
        "fetch mempool snapshot",
        move |mut client| {
            with_request_timeout(
                LIGHTWALLETD_REQUEST_TIMEOUT,
                lightwalletd_url,
                "fetch mempool snapshot",
                async move {
                    let mut stream = client
                        .get_mempool_tx(GetMempoolTxRequest::default())
                        .await
                        .map_err(|error| {
                            AppError::Wallet(format!(
                        "failed to request mempool snapshot from {lightwalletd_url}: {error}"
                    ))
                        })?
                        .into_inner();

                    let mut txids = Vec::new();
                    while let Some(transaction) = stream.message().await.map_err(|error| {
                        AppError::Wallet(format!(
                            "failed to read mempool snapshot from {lightwalletd_url}: {error}"
                        ))
                    })? {
                        txids.push(transaction.txid);
                    }

                    Ok(txids)
                },
            )
        },
    )
    .await
}

pub async fn fetch_raw_transactions_by_txids(
    lightwalletd_url: &str,
    txids: &[Vec<u8>],
) -> Result<Vec<RawTransaction>, AppError> {
    if txids.is_empty() {
        return Ok(Vec::new());
    }

    let mut transactions = Vec::with_capacity(txids.len());
    for txid in txids {
        let txid = txid.clone();
        let raw_transaction = with_lightwalletd_retry(
            lightwalletd_url,
            "fetch mempool transaction",
            move |mut client| {
                let txid = txid.clone();
                async move {
                    let response = tokio::time::timeout(
                        LIGHTWALLETD_REQUEST_TIMEOUT,
                        client.get_transaction(TxFilter {
                            hash: txid.clone(),
                            ..Default::default()
                        }),
                    )
                    .await
                    .map_err(|_| {
                        AppError::Wallet(format!(
                            "fetch mempool transaction against {lightwalletd_url} timed out after {}s",
                            LIGHTWALLETD_REQUEST_TIMEOUT.as_secs()
                        ))
                    })?;
                    match response
                    {
                        Ok(response) => Ok(Some(response.into_inner())),
                        Err(status) if missing_mempool_transaction_is_benign(&status) => {
                            tracing::debug!(
                                txid = %hex::encode(&txid),
                                lightwalletd_url,
                                status_code = ?status.code(),
                                status_message = status.message(),
                                "mempool transaction disappeared before raw fetch; skipping"
                            );
                            Ok(None)
                        }
                        Err(status) => Err(AppError::Wallet(format!(
                            "failed to fetch mempool transaction from {lightwalletd_url}: {status}"
                        ))),
                    }
                }
            },
        )
        .await?;
        if let Some(raw_transaction) = raw_transaction {
            transactions.push(raw_transaction);
        }
    }

    Ok(transactions)
}

pub async fn fetch_compact_blocks_for_height_range(
    lightwalletd_url: &str,
    start_height: u32,
    end_height: u32,
) -> Result<Vec<CompactBlock>, AppError> {
    if start_height > end_height {
        return Ok(Vec::new());
    }

    with_lightwalletd_retry(
        lightwalletd_url,
        "fetch compact block range",
        move |mut client| async move {
            let request = BlockRange {
                start: Some(BlockId {
                    height: u64::from(start_height),
                    hash: vec![],
                }),
                end: Some(BlockId {
                    height: u64::from(end_height),
                    hash: vec![],
                }),
                pool_types: vec![],
            };

            let mut stream = client
                .get_block_range(request)
                .await
                .map_err(|error| {
                    AppError::Wallet(format!(
                        "failed to request compact blocks {start_height}..={end_height} from {lightwalletd_url}: {error}"
                    ))
                })?
                .into_inner();

            let mut blocks = Vec::new();
            while let Some(block) = stream.message().await.map_err(|error| {
                AppError::Wallet(format!(
                    "failed to read block stream for heights {start_height}..={end_height} from {lightwalletd_url}: {error}"
                ))
            })? {
                blocks.push(block);
            }

            blocks.sort_by_key(|block| block.height);
            Ok(blocks)
        },
    )
    .await
}

pub fn scan_incoming_compact_blocks(
    network_name: &str,
    encoded_uivk: &str,
    blocks: impl IntoIterator<Item = CompactBlock>,
) -> Result<Vec<IncomingPayment>, AppError> {
    let receipts = scan_incoming_receipts_from_compact_blocks(network_name, encoded_uivk, blocks)?;
    Ok(aggregate_receipts_by_transaction(&receipts))
}

/// First mainnet height of the 2022–2023 "sandblasting" spam window, during
/// which blocks were filled with transactions carrying very many shielded
/// outputs. Matches the window Nerdbank.Cryptocurrencies uses.
pub const MAINNET_SPAM_FILTER_START_HEIGHT: u32 = 1_710_000;
/// Last mainnet height (inclusive) of the spam window.
pub const MAINNET_SPAM_FILTER_END_HEIGHT: u32 = 2_050_000;
/// Inside the spam window, a transaction with more shielded outputs than this
/// (Sapling outputs + Orchard actions + Ironwood actions) is not trial-decrypted.
pub const SPAM_FILTER_OUTPUT_THRESHOLD: usize = 50;

fn compact_tx_shielded_outputs(
    tx: &zcash_client_backend::proto::compact_formats::CompactTx,
) -> usize {
    tx.outputs.len() + tx.actions.len() + tx.ironwood_actions.len()
}

/// Drops spam transactions from a mainnet compact block in the sandblasting
/// window so they are never trial-decrypted. Returns how many were dropped.
///
/// This service scans without note commitment trees or spend detection, so a
/// dropped transaction only means its outputs are not checked for payments.
/// A real payment hidden inside a transaction with more than
/// [`SPAM_FILTER_OUTPUT_THRESHOLD`] shielded outputs in that window would be
/// missed; that is the accepted tradeoff, and the window ended long ago.
fn apply_spam_filter(
    network: &zcash_protocol::consensus::Network,
    block: &mut CompactBlock,
) -> usize {
    if *network != zcash_protocol::consensus::Network::MainNetwork {
        return 0;
    }
    let in_window = u32::try_from(block.height)
        .map(|height| {
            (MAINNET_SPAM_FILTER_START_HEIGHT..=MAINNET_SPAM_FILTER_END_HEIGHT).contains(&height)
        })
        .unwrap_or(false);
    if !in_window {
        return 0;
    }
    let before = block.vtx.len();
    block
        .vtx
        .retain(|tx| compact_tx_shielded_outputs(tx) <= SPAM_FILTER_OUTPUT_THRESHOLD);
    before - block.vtx.len()
}

fn scan_one_compact_block<AccountId>(
    network: &zcash_protocol::consensus::Network,
    scanning_keys: &ScanningKeys<AccountId, (AccountId, Scope)>,
    mut block: CompactBlock,
) -> Result<(Vec<IncomingReceipt>, ScannedBlock<AccountId>), AppError>
where
    AccountId: Copy + Default + Eq + Hash + Send + Sync + subtle::ConditionallySelectable + 'static,
{
    let network = *network;
    apply_spam_filter(&network, &mut block);
    let mut receipts = Vec::new();
    let scanned_block = scan_block::<_, _, _, std::convert::Infallible>(
        &network,
        block,
        scanning_keys,
        &SpendIdentifiers::empty(),
        None,
    )
    .map_err(|error| AppError::Wallet(format!("failed to scan compact block: {error}")))?;

    let mined_height = u32::from(scanned_block.height());
    for tx in scanned_block.transactions() {
        let txid_hex = tx.txid().to_string();

        for output in tx.sapling_outputs() {
            receipts.push(IncomingReceipt {
                txid_hex: txid_hex.clone(),
                mined_height,
                is_mempool: false,
                pool: "sapling".into(),
                output_index: u16::try_from(output.index())
                    .map_err(|_| AppError::Wallet("sapling output index overflowed u16".into()))?,
                value_zat: output.note().value().inner(),
                receiver_fingerprint: receiver_fingerprint(
                    output.note().recipient().to_bytes().to_vec(),
                ),
            });
        }

        for output in tx.orchard_outputs() {
            let (note, pool) = output.note();
            receipts.push(IncomingReceipt {
                txid_hex: txid_hex.clone(),
                mined_height,
                is_mempool: false,
                pool: shielded_pool_name(*pool).into(),
                output_index: u16::try_from(output.index())
                    .map_err(|_| AppError::Wallet("orchard output index overflowed u16".into()))?,
                value_zat: note.value().inner(),
                receiver_fingerprint: receiver_fingerprint(
                    note.recipient().to_raw_address_bytes().to_vec(),
                ),
            });
        }

        for output in tx.ironwood_outputs() {
            let (note, pool) = output.note();
            receipts.push(IncomingReceipt {
                txid_hex: txid_hex.clone(),
                mined_height,
                is_mempool: false,
                pool: shielded_pool_name(*pool).into(),
                output_index: u16::try_from(output.index())
                    .map_err(|_| AppError::Wallet("ironwood output index overflowed u16".into()))?,
                value_zat: note.value().inner(),
                receiver_fingerprint: receiver_fingerprint(
                    note.recipient().to_raw_address_bytes().to_vec(),
                ),
            });
        }
    }

    Ok((receipts, scanned_block))
}

fn scan_compact_blocks_with_scanning_keys<AccountId>(
    network_name: &str,
    scanning_keys: &ScanningKeys<AccountId, (AccountId, Scope)>,
    blocks: impl IntoIterator<Item = CompactBlock>,
) -> Result<ScannedCompactBlockBatch<AccountId>, AppError>
where
    AccountId: Copy + Default + Eq + Hash + Send + Sync + subtle::ConditionallySelectable + 'static,
{
    scan_compact_blocks_in_pool(network_name, scanning_keys, blocks, None)
}

/// Scans compact blocks, in parallel on `pool` when one is given. Blocks are
/// scanned independently (no tree state or spend tracking carries between
/// them), and results are collected in block order and then sorted, so the
/// output is identical to a serial scan.
fn scan_compact_blocks_in_pool<AccountId>(
    network_name: &str,
    scanning_keys: &ScanningKeys<AccountId, (AccountId, Scope)>,
    blocks: impl IntoIterator<Item = CompactBlock>,
    pool: Option<&rayon::ThreadPool>,
) -> Result<ScannedCompactBlockBatch<AccountId>, AppError>
where
    AccountId: Copy + Default + Eq + Hash + Send + Sync + subtle::ConditionallySelectable + 'static,
{
    use rayon::prelude::*;

    let network = consensus_network(network_name)?;
    let blocks = blocks.into_iter().collect::<Vec<_>>();
    let per_block = match pool {
        Some(pool) if pool.current_num_threads() > 1 && blocks.len() > 1 => pool.install(|| {
            blocks
                .into_par_iter()
                .map(|block| scan_one_compact_block(&network, scanning_keys, block))
                .collect::<Result<Vec<_>, _>>()
        })?,
        _ => blocks
            .into_iter()
            .map(|block| scan_one_compact_block(&network, scanning_keys, block))
            .collect::<Result<Vec<_>, _>>()?,
    };

    let mut receipts = Vec::new();
    let mut scanned_blocks = Vec::with_capacity(per_block.len());
    for (block_receipts, scanned_block) in per_block {
        receipts.extend(block_receipts);
        scanned_blocks.push(scanned_block);
    }

    receipts.sort_by(|left, right| {
        left.mined_height
            .cmp(&right.mined_height)
            .then_with(|| left.txid_hex.cmp(&right.txid_hex))
            .then_with(|| left.pool.cmp(&right.pool))
            .then_with(|| left.output_index.cmp(&right.output_index))
    });

    Ok(ScannedCompactBlockBatch {
        receipts,
        scanned_blocks,
    })
}

pub fn scan_incoming_receipts_from_compact_blocks(
    network_name: &str,
    encoded_uivk: &str,
    blocks: impl IntoIterator<Item = CompactBlock>,
) -> Result<Vec<IncomingReceipt>, AppError> {
    let scanning_keys = scanning_keys_from_uivk(network_name, encoded_uivk)?;
    Ok(scan_compact_blocks_with_scanning_keys(network_name, &scanning_keys, blocks)?.receipts)
}

/// Like [`scan_compact_blocks_for_wallet`], but scans blocks in parallel on `pool`.
pub fn scan_compact_blocks_for_wallet_in_pool<AccountId>(
    network_name: &str,
    scanning_keys: &ScanningKeys<AccountId, (AccountId, Scope)>,
    blocks: impl IntoIterator<Item = CompactBlock>,
    pool: &rayon::ThreadPool,
) -> Result<ScannedCompactBlockBatch<AccountId>, AppError>
where
    AccountId: Copy + Default + Eq + Hash + Send + Sync + subtle::ConditionallySelectable + 'static,
{
    scan_compact_blocks_in_pool(network_name, scanning_keys, blocks, Some(pool))
}

pub fn scan_compact_blocks_for_wallet<AccountId>(
    network_name: &str,
    scanning_keys: &ScanningKeys<AccountId, (AccountId, Scope)>,
    blocks: impl IntoIterator<Item = CompactBlock>,
) -> Result<ScannedCompactBlockBatch<AccountId>, AppError>
where
    AccountId: Copy + Default + Eq + Hash + Send + Sync + subtle::ConditionallySelectable + 'static,
{
    scan_compact_blocks_with_scanning_keys(network_name, scanning_keys, blocks)
}

/// Parses raw mempool transactions under the consensus branch of the block
/// after `chain_tip_height`, the block they target (this matters at upgrade
/// boundaries such as NU7 activation). A transaction that fails to parse is
/// logged and skipped, so it cannot hide other mempool payments; block
/// scanning still finds it once mined.
fn parse_mempool_transactions(
    network: &zcash_protocol::consensus::Network,
    chain_tip_height: BlockHeight,
    transactions: impl IntoIterator<Item = RawTransaction>,
) -> Vec<Transaction> {
    let branch_id = BranchId::for_height(network, chain_tip_height + 1);
    transactions
        .into_iter()
        .filter_map(|raw_transaction| {
            match Transaction::read(&raw_transaction.data[..], branch_id) {
                Ok(transaction) => Some(transaction),
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        "skipping mempool transaction that failed to parse"
                    );
                    None
                }
            }
        })
        .collect()
}

pub fn scan_incoming_mempool_receipts_from_raw_transactions(
    network_name: &str,
    encoded_uivk: &str,
    chain_tip_height: u32,
    transactions: impl IntoIterator<Item = RawTransaction>,
) -> Result<Vec<IncomingReceipt>, AppError> {
    let network = consensus_network(network_name)?;
    let uivk = UnifiedIncomingViewingKey::decode(&network, encoded_uivk)
        .map_err(|error| AppError::Wallet(error.to_string()))?;
    let chain_tip_height = BlockHeight::from_u32(chain_tip_height);
    let mut receipts = Vec::new();

    // ZIP-212 has been universally enforced on mainnet and testnet since 2021.
    // Mempool scanning operates at the current chain tip, which is always past
    // the ZIP-212 activation period.
    let zip212_enforcement = sapling::note_encryption::Zip212Enforcement::On;
    let sapling_domain = sapling::note_encryption::SaplingDomain::new(zip212_enforcement);
    let sapling_pivk = uivk.sapling().as_ref().map(|ivk| ivk.prepare());
    let orchard_pivk = uivk.orchard().as_ref().map(|ivk| ivk.prepare());

    for transaction in parse_mempool_transactions(&network, chain_tip_height, transactions) {
        let txid_hex = transaction.txid().to_string();

        if let (Some(bundle), Some(pivk)) = (transaction.sapling_bundle(), sapling_pivk.as_ref()) {
            for (index, output) in bundle.shielded_outputs().iter().enumerate() {
                if let Some((note, _, _)) =
                    zcash_note_encryption::try_note_decryption(&sapling_domain, pivk, output)
                {
                    receipts.push(IncomingReceipt {
                        txid_hex: txid_hex.clone(),
                        mined_height: 0,
                        is_mempool: true,
                        pool: "sapling".into(),
                        output_index: u16::try_from(index).map_err(|_| {
                            AppError::Wallet("sapling mempool output index overflowed u16".into())
                        })?,
                        value_zat: note.value().inner(),
                        receiver_fingerprint: receiver_fingerprint(
                            note.recipient().to_bytes().to_vec(),
                        ),
                    });
                }
            }
        }

        if let (Some(bundle), Some(pivk)) = (transaction.orchard_bundle(), orchard_pivk.as_ref()) {
            for (index, action) in bundle.actions().iter().enumerate() {
                let domain = orchard::note_encryption::OrchardDomain::for_action(action);
                if let Some((note, _, _)) =
                    zcash_note_encryption::try_note_decryption(&domain, pivk, action)
                {
                    receipts.push(IncomingReceipt {
                        txid_hex: txid_hex.clone(),
                        mined_height: 0,
                        is_mempool: true,
                        pool: "orchard".into(),
                        output_index: u16::try_from(index).map_err(|_| {
                            AppError::Wallet("orchard mempool output index overflowed u16".into())
                        })?,
                        value_zat: note.value().inner(),
                        receiver_fingerprint: receiver_fingerprint(
                            note.recipient().to_raw_address_bytes().to_vec(),
                        ),
                    });
                }
            }
        }

        if let (Some(bundle), Some(pivk)) = (transaction.ironwood_bundle(), orchard_pivk.as_ref()) {
            for (index, action) in bundle.actions().iter().enumerate() {
                let domain = orchard::note_encryption::IronwoodDomain::for_action(action);
                if let Some((note, _, _)) =
                    zcash_note_encryption::try_note_decryption(&domain, pivk, action)
                {
                    receipts.push(IncomingReceipt {
                        txid_hex: txid_hex.clone(),
                        mined_height: 0,
                        is_mempool: true,
                        pool: "ironwood".into(),
                        output_index: u16::try_from(index).map_err(|_| {
                            AppError::Wallet("ironwood mempool output index overflowed u16".into())
                        })?,
                        value_zat: note.value().inner(),
                        receiver_fingerprint: receiver_fingerprint(
                            note.recipient().to_raw_address_bytes().to_vec(),
                        ),
                    });
                }
            }
        }
    }

    receipts.sort_by(|left, right| {
        left.mined_height
            .cmp(&right.mined_height)
            .then_with(|| left.txid_hex.cmp(&right.txid_hex))
            .then_with(|| left.pool.cmp(&right.pool))
            .then_with(|| left.output_index.cmp(&right.output_index))
    });
    Ok(receipts)
}

pub async fn scan_incoming_payments_for_heights(
    lightwalletd_url: &str,
    network_name: &str,
    encoded_uivk: &str,
    heights: &[u32],
) -> Result<Vec<IncomingPayment>, AppError> {
    let blocks = fetch_compact_blocks_for_heights(lightwalletd_url, heights).await?;
    scan_incoming_compact_blocks(network_name, encoded_uivk, blocks)
}

pub async fn scan_incoming_receipts_for_heights(
    lightwalletd_url: &str,
    network_name: &str,
    encoded_uivk: &str,
    heights: &[u32],
) -> Result<Vec<IncomingReceipt>, AppError> {
    let blocks = fetch_compact_blocks_for_heights(lightwalletd_url, heights).await?;
    scan_incoming_receipts_from_compact_blocks(network_name, encoded_uivk, blocks)
}

pub async fn scan_incoming_receipts_for_range(
    lightwalletd_url: &str,
    network_name: &str,
    encoded_uivk: &str,
    start_height: u32,
    end_height: u32,
) -> Result<Vec<IncomingReceipt>, AppError> {
    scan_incoming_receipts_for_range_with(
        network_name,
        encoded_uivk,
        start_height,
        end_height,
        |start_height, end_height| {
            fetch_compact_blocks_for_height_range(lightwalletd_url, start_height, end_height)
        },
    )
    .await
}

async fn scan_incoming_receipts_for_range_with<FetchBlocks, FetchBlocksFuture>(
    network_name: &str,
    encoded_uivk: &str,
    start_height: u32,
    end_height: u32,
    fetch_blocks: FetchBlocks,
) -> Result<Vec<IncomingReceipt>, AppError>
where
    FetchBlocks: FnOnce(u32, u32) -> FetchBlocksFuture,
    FetchBlocksFuture: Future<Output = Result<Vec<CompactBlock>, AppError>>,
{
    let blocks = fetch_blocks(start_height, end_height).await?;
    scan_incoming_receipts_from_compact_blocks(network_name, encoded_uivk, blocks)
}

fn aggregate_receipts_by_transaction(receipts: &[IncomingReceipt]) -> Vec<IncomingPayment> {
    let mut grouped = BTreeMap::<(u32, String), IncomingPayment>::new();
    for receipt in receipts {
        let entry = grouped
            .entry((receipt.mined_height, receipt.txid_hex.clone()))
            .or_insert_with(|| IncomingPayment {
                txid_hex: receipt.txid_hex.clone(),
                mined_height: receipt.mined_height,
                sapling_received_zat: 0,
                orchard_received_zat: 0,
                ironwood_received_zat: 0,
                transaction_received_zat: 0,
            });

        match receipt.pool.as_str() {
            "sapling" => entry.sapling_received_zat += receipt.value_zat,
            "orchard" => entry.orchard_received_zat += receipt.value_zat,
            "ironwood" => entry.ironwood_received_zat += receipt.value_zat,
            _ => {}
        }
        entry.transaction_received_zat += receipt.value_zat;
    }

    grouped.into_values().collect()
}

fn shielded_pool_name(pool: orchard::ValuePool) -> &'static str {
    match pool {
        orchard::ValuePool::Orchard => "orchard",
        orchard::ValuePool::Ironwood => "ironwood",
    }
}

fn receiver_fingerprint(bytes: Vec<u8>) -> Vec<u8> {
    let mut state: u64 = 0xcbf29ce484222325;
    for byte in bytes {
        state ^= u64::from(byte);
        state = state.wrapping_mul(0x100000001b3);
    }
    state.to_be_bytes().to_vec()
}

#[cfg(test)]
mod tests {
    use super::{
        apply_spam_filter, is_retryable_lightwalletd_error, parse_mempool_transactions,
        scan_compact_blocks_for_wallet, scan_compact_blocks_for_wallet_in_pool,
        with_request_timeout, IncomingReceipt, ScannedCompactBlockBatch,
        MAINNET_SPAM_FILTER_END_HEIGHT, MAINNET_SPAM_FILTER_START_HEIGHT,
        SPAM_FILTER_OUTPUT_THRESHOLD,
    };
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use std::time::Duration;
    use zcash_primitives::transaction::Transaction;
    use zcash_protocol::consensus::{BlockHeight, BranchId};

    use tempfile::tempdir;
    use tonic::Status;
    use zcash_client_backend::proto::{
        compact_formats::{ChainMetadata, CompactBlock, CompactOrchardAction, CompactTx},
        service::{RawTransaction, TreeState},
    };
    use zcash_keys::keys::UnifiedIncomingViewingKey;
    use zcash_note_encryption::Domain;

    use crate::{
        config::Config,
        db::{AppDb, NewAddressReceiver, NewIssuedAddress},
        error::AppError,
        receipt_ingest::persist_scanned_receipts,
        zcash::WalletView,
    };

    use super::{
        missing_mempool_transaction_is_benign, receiver_fingerprint,
        scan_incoming_mempool_receipts_from_raw_transactions, scan_incoming_payments_for_heights,
        scan_incoming_receipts_for_range_with, scan_incoming_receipts_from_compact_blocks,
        tree_state_to_chain_state, wait_for_block_mempool_stream_with,
    };

    const TESTNET_LIGHTWALLETD_URL_ENV: &str = "ZCASH_TESTNET_LIGHTWALLETD_URL";
    const DEFAULT_TESTNET_LIGHTWALLETD_URL: &str = "https://testnet.lightwalletd.com:9067";
    const TESTNET_UFVK_NO_TRANSPARENT: &str = "uviewtest1tcygrtut692vqlx9nlyknx0fqq59am5vhaf97gxncqnfn87qrgey68777tumstc2lcp4r9yxd3fknkpmxtgw8awhcg40cw00ahvtaeqmpfqvjz6e3v234zsfvdvt6dm8dpzxv970wkdv2jrfm3t2m9cde9ry8mrxr286ns4yqwmcx3k4netqqhgldthnhzhlpg0lk00eruy4tf3fx3k9xn7fywppj8wyzjjc3dcrqe6kxnc6zxpfly9e2uk3k7jyy3n70zpj5zfheedzz0sw2pp96rvy9xt2dw94nplfx0usrwtshrmf5xwq84qcq459kvks5g28gvkxrjpujgc9gkjt5np5m4afruk0z8zlyd65hfqqu9pg3u9lkk26r7ad4l59yy3tn2xlmad42a6kee8l92ddj7tgf4fhv4x9thx7kf28jc6gvf3xr3lhtegd8ly590595g6dfh3w7nalmt8zx6yestgfqu9uvg8gkwkwmuc4u5jsecqu";
    const MAINNET_UIVK_NO_TRANSPARENT: &str = "uivk1020vq9j5zeqxh303sxa0zv2hn9wm9fev8x0p8yqxdwyzde9r4c90fcglc63usj0ycl2scy8zxuhtser0qrq356xfy8x3vyuxu7f6gas75svl9v9m3ctuazsu0ar8e8crtx7x6zgh4kw8xm3q4rlkpm9er2wefxhhf9pn547gpuz9vw27gsdp6c03nwlrxgzhr2g6xek0x8l5avrx9ue9lf032tr7kmhqf3nfdxg7ldfgx6yf09g";

    fn testnet_uivk() -> String {
        use zcash_keys::keys::UnifiedFullViewingKey;
        let network = super::consensus_network("testnet").unwrap();
        let ufvk = UnifiedFullViewingKey::decode(&network, TESTNET_UFVK_NO_TRANSPARENT).unwrap();
        ufvk.to_unified_incoming_viewing_key()
            .encode(&network)
            .expect("test UIVK encodes")
    }

    const TESTNET_VECTORS: &[(u32, &str, u64)] = &[
        (
            2502953,
            "df091cf84867ad0d5a07080ae981f9532c49466747aedd49240bec56ddadb1dc",
            12_722_688,
        ),
        (
            2502969,
            "2954f524217259cc42f9201290d7dc2bd4cea1da546741d9c0deddb42e01fb91",
            1_000_000_000,
        ),
        (
            2599919,
            "5df42435266727be5dbdbc1f40eef2dd30ec7618800f3b0c43f690aa0db978e9",
            40_000_000,
        ),
        (
            2605100,
            "6619dd52f86c1f2bf8e9cacaba25a62a0d939072eb7409389b780547165716b6",
            100_000_000,
        ),
        (
            2605107,
            "4bc2672439150c543325d460925cebace0779e132b6e7b9825027acbc78ad542",
            50_000_000,
        ),
        (
            2608989,
            "c85172ee1a4bf056b7210f67d94a87ef6b558bea3d9bf862d224e18535247204",
            20_000_000,
        ),
        (
            2609617,
            "a5caca5b44196a802da9b72a49ce9ac93de4e3ac2e14ba07db336ce005046863",
            35_000_000,
        ),
        (
            2613021,
            "3ca9437d7999687f2941d5b094e9429f6b6c306c0b0daffce1b7977dc3436f23",
            100_000_000,
        ),
        (
            2613094,
            "73af225dcd31e4f152c63f1b0a92365774dce768cbe3e3889365ced0dc1a37b8",
            50_000_000,
        ),
    ];

    #[tokio::test]
    #[ignore = "hits public testnet lightwalletd"]
    async fn live_testnet_compact_blocks_are_nonempty() {
        let lightwalletd_url = std::env::var(TESTNET_LIGHTWALLETD_URL_ENV)
            .unwrap_or_else(|_| DEFAULT_TESTNET_LIGHTWALLETD_URL.to_string());
        let heights = TESTNET_VECTORS
            .iter()
            .map(|(height, _, _)| *height)
            .collect::<Vec<_>>();

        let blocks = super::fetch_compact_blocks_for_heights(&lightwalletd_url, &heights)
            .await
            .unwrap();

        assert_eq!(
            blocks.len(),
            heights.len(),
            "expected one block per requested height"
        );
    }

    #[tokio::test]
    #[ignore = "hits public testnet lightwalletd"]
    async fn live_testnet_vectors_are_detected_with_expected_amounts() {
        let lightwalletd_url = std::env::var(TESTNET_LIGHTWALLETD_URL_ENV)
            .unwrap_or_else(|_| DEFAULT_TESTNET_LIGHTWALLETD_URL.to_string());
        let heights = TESTNET_VECTORS
            .iter()
            .map(|(height, _, _)| *height)
            .collect::<Vec<_>>();

        let observations = scan_incoming_payments_for_heights(
            &lightwalletd_url,
            "testnet",
            &testnet_uivk(),
            &heights,
        )
        .await
        .unwrap();

        for (height, txid_hex, transaction_received_zat) in TESTNET_VECTORS {
            let observation = observations
                .iter()
                .find(|observation| observation.txid_hex == *txid_hex)
                .unwrap_or_else(|| panic!("missing observation for txid {txid_hex}"));

            assert_eq!(observation.mined_height, *height);
            assert_eq!(
                observation.transaction_received_zat,
                *transaction_received_zat
            );
            assert!(
                observation.sapling_received_zat > 0
                    || observation.orchard_received_zat > 0
                    || observation.ironwood_received_zat > 0
            );
        }
    }

    fn ironwood_compact_block_fixture(
        encoded_uivk: &str,
        value_zat: u64,
    ) -> (CompactBlock, Vec<u8>, [u8; 32]) {
        let network = super::consensus_network("mainnet").unwrap();
        let uivk = UnifiedIncomingViewingKey::decode(&network, encoded_uivk).unwrap();
        let orchard_ivk = uivk
            .orchard()
            .as_ref()
            .expect("UIVK must contain an Orchard key");
        let recipient = orchard_ivk.address_at(0u32);

        let nf_old: orchard::note::Nullifier =
            Option::from(orchard::note::Nullifier::from_bytes(&[1u8; 32]))
                .expect("test nullifier is a valid Pallas base");
        let rho: orchard::note::Rho =
            Option::from(orchard::note::Rho::from_bytes(&nf_old.to_bytes()))
                .expect("rho matches the revealed nullifier");
        let rseed: orchard::note::RandomSeed = (0u8..=255)
            .find_map(|byte| Option::from(orchard::note::RandomSeed::from_bytes([byte; 32], &rho)))
            .expect("at least one test rseed is valid");
        let note: orchard::Note = Option::from(orchard::Note::from_parts(
            recipient,
            orchard::value::NoteValue::from_raw(value_zat),
            rho,
            rseed,
            orchard::note::NoteVersion::V3,
        ))
        .expect("test Ironwood note is valid");

        let encryptor =
            orchard::note_encryption::IronwoodNoteEncryption::new(None, note, [0u8; 512]);
        let cmx = orchard::note::ExtractedNoteCommitment::from(note.commitment());
        let ephemeral_key = orchard::note_encryption::IronwoodDomain::epk_bytes(encryptor.epk());
        let enc_ciphertext = encryptor.encrypt_note_plaintext();

        let action = CompactOrchardAction {
            nullifier: nf_old.to_bytes().to_vec(),
            cmx: cmx.to_bytes().to_vec(),
            ephemeral_key: ephemeral_key.0.to_vec(),
            ciphertext: enc_ciphertext.as_ref()[..52].to_vec(),
        };

        let txid = [0x11u8; 32];
        let compact_tx = CompactTx {
            index: 0,
            txid: txid.to_vec(),
            ironwood_actions: vec![action.clone()],
            // A V3 ciphertext in the Orchard slot must not decrypt under OrchardDomain.
            actions: vec![action],
            ..Default::default()
        };

        let block = CompactBlock {
            height: 1,
            hash: vec![0x22; 32],
            prev_hash: vec![0; 32],
            vtx: vec![compact_tx],
            chain_metadata: Some(ChainMetadata {
                sapling_commitment_tree_size: 0,
                orchard_commitment_tree_size: 1,
                ironwood_commitment_tree_size: 1,
            }),
            ..Default::default()
        };

        (
            block,
            receiver_fingerprint(recipient.to_raw_address_bytes().to_vec()),
            txid,
        )
    }

    fn scanner_test_config(temp: &std::path::Path) -> Config {
        Config {
            listen_addr: "127.0.0.1:0".into(),
            network: "mainnet".into(),
            startup_uivk: Some(MAINNET_UIVK_NO_TRANSPARENT.into()),
            lightwalletd_url: None,
            birthday_height: Some(1),
            wallet_db_path: temp.join("wallet.db"),
            app_db_path: temp.join("app.db"),
            log_dir: temp.join("logs"),
            catch_up_threshold_blocks: 1,
            catch_up_batch_size: 100,
            scan_parallelism: 2,
            sync_poll_interval_seconds: 5,
            webhook_url: None,
            webhook_secret: None,
            webhook_poll_interval_seconds: 2,
            webhook_retry_delay_seconds: 30,
            webhook_retry_max_delay_seconds: 300,
            webhook_max_attempts: 8,
            webhook_report_confirmations: 0,
            finality_confirmations: 100,
            public_base_url: None,
            dev_simulated_payments: false,
            required_confirmations: None,
            return_url_allowed_origins: Vec::new(),
        }
    }

    /// The Ironwood payment fixture at `height`, padded with copies of its
    /// action so the transaction has `actions` shielded outputs.
    fn padded_payment_block(height: u64, actions: usize) -> CompactBlock {
        let (mut block, _, _) = ironwood_compact_block_fixture(MAINNET_UIVK_NO_TRANSPARENT, 1_000);
        block.height = height;
        let tx = &mut block.vtx[0];
        let action = tx.ironwood_actions[0].clone();
        tx.actions.clear();
        tx.ironwood_actions = vec![action; actions];
        let metadata = block.chain_metadata.as_mut().unwrap();
        metadata.orchard_commitment_tree_size = 0;
        metadata.ironwood_commitment_tree_size = u32::try_from(actions).unwrap();
        block
    }

    fn mainnet_receipts(blocks: Vec<CompactBlock>) -> Vec<IncomingReceipt> {
        scan_incoming_receipts_from_compact_blocks("mainnet", MAINNET_UIVK_NO_TRANSPARENT, blocks)
            .unwrap()
    }

    #[test]
    fn spam_filter_skips_high_output_transactions_in_the_mainnet_window() {
        let inside = u64::from(MAINNET_SPAM_FILTER_START_HEIGHT) + 100_000;
        let over = SPAM_FILTER_OUTPUT_THRESHOLD + 1;
        assert!(mainnet_receipts(vec![padded_payment_block(inside, over)]).is_empty());
        assert!(mainnet_receipts(vec![padded_payment_block(
            u64::from(MAINNET_SPAM_FILTER_START_HEIGHT),
            over
        )])
        .is_empty());
        assert!(mainnet_receipts(vec![padded_payment_block(
            u64::from(MAINNET_SPAM_FILTER_END_HEIGHT),
            over
        )])
        .is_empty());
    }

    #[test]
    fn spam_filter_keeps_transactions_at_the_threshold_and_outside_the_window() {
        let inside = u64::from(MAINNET_SPAM_FILTER_START_HEIGHT) + 100_000;
        let at_threshold = mainnet_receipts(vec![padded_payment_block(
            inside,
            SPAM_FILTER_OUTPUT_THRESHOLD,
        )]);
        assert_eq!(at_threshold.len(), SPAM_FILTER_OUTPUT_THRESHOLD);

        let over = SPAM_FILTER_OUTPUT_THRESHOLD + 1;
        for height in [
            u64::from(MAINNET_SPAM_FILTER_START_HEIGHT) - 1,
            u64::from(MAINNET_SPAM_FILTER_END_HEIGHT) + 1,
        ] {
            assert_eq!(
                mainnet_receipts(vec![padded_payment_block(height, over)]).len(),
                over
            );
        }
    }

    #[test]
    fn spam_filter_never_applies_off_mainnet() {
        let mut block = padded_payment_block(
            u64::from(MAINNET_SPAM_FILTER_START_HEIGHT) + 100_000,
            SPAM_FILTER_OUTPUT_THRESHOLD + 1,
        );
        let removed =
            apply_spam_filter(&zcash_protocol::consensus::Network::TestNetwork, &mut block);
        assert_eq!(removed, 0);
        assert_eq!(block.vtx.len(), 1);
    }

    #[test]
    fn parallel_scan_matches_serial_scan() {
        let blocks = (1..=12u64)
            .map(|height| padded_payment_block(height, usize::try_from(height % 3 + 1).unwrap()))
            .collect::<Vec<_>>();
        let scanning_keys =
            crate::zcash::scanning_keys_from_uivk("mainnet", MAINNET_UIVK_NO_TRANSPARENT).unwrap();
        let serial =
            scan_compact_blocks_for_wallet("mainnet", &scanning_keys, blocks.clone()).unwrap();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let parallel =
            scan_compact_blocks_for_wallet_in_pool("mainnet", &scanning_keys, blocks, &pool)
                .unwrap();

        assert!(!serial.receipts.is_empty());
        assert_eq!(parallel.receipts, serial.receipts);
        let heights = |batch: &ScannedCompactBlockBatch<_>| {
            batch
                .scanned_blocks
                .iter()
                .map(|block| u32::from(block.height()))
                .collect::<Vec<_>>()
        };
        assert_eq!(heights(&parallel), heights(&serial));
        assert_eq!(heights(&parallel), (1..=12).collect::<Vec<_>>());
    }

    #[test]
    fn compact_block_scan_decrypts_ironwood_output_and_attributes_it() {
        const VALUE_ZAT: u64 = 123_456;
        let (block, expected_fingerprint, txid) =
            ironwood_compact_block_fixture(MAINNET_UIVK_NO_TRANSPARENT, VALUE_ZAT);

        let receipts = scan_incoming_receipts_from_compact_blocks(
            "mainnet",
            MAINNET_UIVK_NO_TRANSPARENT,
            [block],
        )
        .unwrap();

        assert_eq!(
            receipts.len(),
            1,
            "V3 ciphertext must decrypt only as Ironwood"
        );
        let receipt = &receipts[0];
        assert_eq!(receipt.pool, "ironwood");
        assert_eq!(receipt.value_zat, VALUE_ZAT);
        assert_eq!(receipt.output_index, 0);
        assert_eq!(receipt.mined_height, 1);
        assert!(!receipt.is_mempool);
        assert_eq!(receipt.receiver_fingerprint, expected_fingerprint);
        assert_eq!(
            receipt.txid_hex,
            zcash_primitives::transaction::TxId::from_bytes(txid).to_string()
        );

        // OrchardDomain must reject the same V3 ciphertext, so no orchard receipt is produced.
        assert!(receipts.iter().all(|item| item.pool == "ironwood"));

        let temp = tempdir().unwrap();
        let app_db = AppDb::open(temp.path().join("app.db")).unwrap();
        app_db
            .ensure_service_metadata(&scanner_test_config(temp.path()))
            .unwrap();
        let wallet = WalletView::decode("mainnet", MAINNET_UIVK_NO_TRANSPARENT).unwrap();
        let derived = wallet.derive_address_after(None).unwrap();
        let record = app_db
            .insert_issued_address(NewIssuedAddress {
                unified_address: &derived.encoded,
                address_source: "fresh",
                diversifier_index_be: Some(&derived.diversifier_index_be),
                diversifier_bytes: None,
                request_label: None,
                request_memo: None,
                request_message: None,
                requested_amount: None,
            })
            .unwrap();
        app_db
            .insert_address_receivers(
                record.address_id,
                &[NewAddressReceiver {
                    pool: "ironwood",
                    receiver_encoding: "ironwood-test",
                    receiver_fingerprint: &expected_fingerprint,
                }],
            )
            .unwrap();

        let affected = persist_scanned_receipts(&app_db, &receipts, 1, 0, 100).unwrap();
        assert_eq!(affected, vec![record.address_id]);
    }

    #[test]
    fn mempool_scan_returns_no_receipts_for_empty_input() {
        let receipts = scan_incoming_mempool_receipts_from_raw_transactions(
            "mainnet",
            MAINNET_UIVK_NO_TRANSPARENT,
            1,
            Vec::<RawTransaction>::new(),
        )
        .unwrap();

        assert!(receipts.is_empty());
    }

    #[test]
    fn missing_mempool_transaction_status_is_treated_as_benign() {
        let status = Status::unknown(
            "GetTransaction: getrawtransaction deadbeef failed: -5: No such mempool or main chain transaction",
        );

        assert!(missing_mempool_transaction_is_benign(&status));
    }

    #[test]
    fn unrelated_get_transaction_status_is_not_treated_as_benign() {
        let status = Status::internal("backend unavailable");

        assert!(!missing_mempool_transaction_is_benign(&status));
    }

    #[tokio::test]
    async fn mempool_wait_returns_immediately_when_tip_already_advanced() {
        let stream_waited = Arc::new(AtomicBool::new(false));
        let stream_waited_clone = Arc::clone(&stream_waited);

        wait_for_block_mempool_stream_with(
            100,
            Duration::from_secs(15),
            || async { Ok(101) },
            move || async move {
                stream_waited_clone.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .await
        .unwrap();

        assert!(!stream_waited.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn mempool_wait_uses_stream_when_tip_has_not_advanced() {
        let stream_waited = Arc::new(AtomicBool::new(false));
        let stream_waited_clone = Arc::clone(&stream_waited);

        wait_for_block_mempool_stream_with(
            100,
            Duration::from_secs(15),
            || async { Ok(100) },
            move || async move {
                stream_waited_clone.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .await
        .unwrap();

        assert!(stream_waited.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn mempool_wait_returns_when_tip_advances_while_stream_is_stalled() {
        let polls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let polls_clone = Arc::clone(&polls);

        let result = tokio::time::timeout(
            Duration::from_secs(120),
            wait_for_block_mempool_stream_with(
                100,
                Duration::from_secs(15),
                move || {
                    let polls = Arc::clone(&polls_clone);
                    async move {
                        // Tip is unchanged on the first two checks, then advances.
                        let n = polls.fetch_add(1, Ordering::SeqCst);
                        Ok(if n < 2 { 100 } else { 101 })
                    }
                },
                // A stream on a dead connection never yields.
                std::future::pending::<Result<(), AppError>>,
            ),
        )
        .await;

        assert!(result.expect("tip polling must end the wait").is_ok());
        assert_eq!(polls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn mempool_wait_observes_stream_close_while_tip_check_is_stalled() {
        let tip_checks = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let tip_checks_clone = Arc::clone(&tip_checks);

        let result = tokio::time::timeout(
            Duration::from_secs(60),
            wait_for_block_mempool_stream_with(
                100,
                Duration::from_secs(15),
                move || {
                    let tip_checks = Arc::clone(&tip_checks_clone);
                    async move {
                        // The first check answers; later ones hang forever.
                        if tip_checks.fetch_add(1, Ordering::SeqCst) == 0 {
                            Ok(100)
                        } else {
                            std::future::pending::<Result<u32, AppError>>().await
                        }
                    }
                },
                // The stream closes (a block was mined) after the tip check stalls.
                || async {
                    tokio::time::sleep(Duration::from_secs(20)).await;
                    Ok(())
                },
            ),
        )
        .await;

        assert!(result.expect("stream close must end the wait").is_ok());
        assert_eq!(tip_checks.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn request_timeout_turns_a_hung_call_into_a_retryable_error() {
        let error = with_request_timeout(
            Duration::from_secs(30),
            "https://example.invalid:443",
            "fetch latest block",
            std::future::pending::<Result<(), AppError>>(),
        )
        .await
        .unwrap_err();

        assert!(is_retryable_lightwalletd_error(&error));
        assert!(error.to_string().contains("timed out after 30s"));
    }

    /// A v6 transaction mined on testnet at height 4,559,069, after NU7
    /// activation (consensus branch id 0x77190AD9).
    const NU7_TESTNET_TX_HEX: &str = include_str!("testdata/nu7_testnet_tx.hex");
    const NU7_TESTNET_TXID: &str =
        "b18ffcf9dd324b2a1f7bd77ab8cd43d318130757965bb8aa1fb7e56684e701d4";

    #[test]
    fn nu7_transaction_parses_with_the_nu7_branch() {
        let data = hex::decode(NU7_TESTNET_TX_HEX.trim()).unwrap();
        let branch_id = BranchId::for_height(
            &zcash_protocol::consensus::Network::TestNetwork,
            BlockHeight::from_u32(4_559_069),
        );
        assert_eq!(u32::from(branch_id), 0x7719_0AD9);

        let transaction = Transaction::read(&data[..], branch_id).unwrap();
        assert_eq!(transaction.txid().to_string(), NU7_TESTNET_TXID);
    }

    /// A v6 Ironwood transaction mined on mainnet at height 3,722,532, after NU8
    /// activation (consensus branch id 0x42E13092).
    const NU8_MAINNET_TX_HEX: &str = include_str!("testdata/nu8_mainnet_tx.hex");
    const NU8_MAINNET_TXID: &str =
        "ed9e573828f2d5ef471c2cb075d76b8f74e504b3ff43bcb3d341ce4794a1392e";

    #[test]
    fn mempool_parser_accepts_nu8_transactions_at_the_tip() {
        let transactions = parse_mempool_transactions(
            &zcash_protocol::consensus::Network::MainNetwork,
            BlockHeight::from_u32(3_722_531),
            [RawTransaction {
                data: hex::decode(NU8_MAINNET_TX_HEX.trim()).unwrap(),
                height: 0,
            }],
        );

        assert_eq!(transactions.len(), 1);
        assert_eq!(transactions[0].txid().to_string(), NU8_MAINNET_TXID);
    }

    #[test]
    fn mempool_scan_accepts_nu7_transactions_at_the_tip() {
        let data = hex::decode(NU7_TESTNET_TX_HEX.trim()).unwrap();
        let receipts = scan_incoming_mempool_receipts_from_raw_transactions(
            "testnet",
            &testnet_uivk(),
            4_559_068,
            [RawTransaction { data, height: 0 }],
        )
        .unwrap();

        // The fixture pays a different wallet; the point is that it parses.
        assert!(receipts.is_empty());
    }

    #[test]
    fn mempool_parse_keeps_valid_transactions_after_a_parse_failure() {
        let malformed = || RawTransaction {
            data: vec![0xde, 0xad, 0xbe, 0xef],
            height: 0,
        };
        let nu7 = RawTransaction {
            data: hex::decode(NU7_TESTNET_TX_HEX.trim()).unwrap(),
            height: 0,
        };

        let parsed = super::parse_mempool_transactions(
            &zcash_protocol::consensus::Network::TestNetwork,
            BlockHeight::from_u32(4_559_068),
            [malformed(), nu7, malformed()],
        );

        let txids = parsed
            .iter()
            .map(|transaction| transaction.txid().to_string())
            .collect::<Vec<_>>();
        assert_eq!(txids, vec![NU7_TESTNET_TXID.to_string()]);
    }

    #[test]
    fn mempool_scan_skips_unparseable_transactions() {
        let receipts = scan_incoming_mempool_receipts_from_raw_transactions(
            "testnet",
            &testnet_uivk(),
            4_559_068,
            [RawTransaction {
                data: vec![0xde, 0xad, 0xbe, 0xef],
                height: 0,
            }],
        )
        .unwrap();

        assert!(receipts.is_empty());
    }

    #[test]
    fn malformed_tree_state_is_reported_cleanly() {
        let error = tree_state_to_chain_state(&TreeState {
            network: "test".into(),
            height: 123,
            hash: "not-a-valid-hash".into(),
            time: 0,
            sapling_tree: "zz".into(),
            orchard_tree: "zz".into(),
            ironwood_tree: "zz".into(),
        })
        .unwrap_err();

        assert!(error
            .to_string()
            .contains("failed to convert tree state at height 123 into chain state"));
    }

    #[tokio::test]
    async fn range_scan_propagates_compact_block_fetch_failures() {
        let error = scan_incoming_receipts_for_range_with(
            "mainnet",
            MAINNET_UIVK_NO_TRANSPARENT,
            10,
            12,
            |_, _| async {
                Err(AppError::Wallet(
                    "failed to request compact blocks 10..=12: fake upstream failure".into(),
                ))
            },
        )
        .await
        .unwrap_err();

        assert!(error
            .to_string()
            .contains("failed to request compact blocks 10..=12: fake upstream failure"));
    }

    #[tokio::test]
    async fn range_scan_accepts_empty_compact_block_batches() {
        let receipts = scan_incoming_receipts_for_range_with(
            "mainnet",
            MAINNET_UIVK_NO_TRANSPARENT,
            10,
            12,
            |_, _| async {
                Ok(Vec::<
                    zcash_client_backend::proto::compact_formats::CompactBlock,
                >::new())
            },
        )
        .await
        .unwrap();

        assert!(receipts.is_empty());
    }
}
