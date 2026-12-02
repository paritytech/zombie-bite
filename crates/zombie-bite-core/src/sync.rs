#![allow(dead_code)]
// TODO: don't allow dead_code

use std::{
    io::{self, Cursor, Write},
    path::PathBuf,
    time::Duration,
};

use crate::config::{get_state_pruning_config, Parachain, Relaychain};
use crate::utils::{get_random_port, spec_chain_id, WESTEND_SPEC_ID};

use reqwest::Url;
use tracing::{debug, error, info, trace, warn};
use zombienet_orchestrator::metrics::{Metrics, MetricsHelper};
use zombienet_provider::{types::SpawnNodeOptions, DynNamespace, DynNode};
use zombienet_support::net::wait_ws_ready;

const PASEO_ASSET_HUB_SPEC_URL: &str =
    "https://paseo-r2.zondax.ch/chain-specs/paseo-asset-hub.json";

#[allow(clippy::too_many_arguments)]
/// Epoch length (in slots) the sync node is told about. The public networks'
/// are known; a custom relay's is read from its runtime (`Babe::EpochDuration`),
/// falling back to a testnet-sized epoch when it can't be.
async fn rc_epoch_duration(relaychain: &Relaychain) -> u64 {
    if !relaychain.is_custom() {
        return relaychain.epoch_duration();
    }
    let meta = crate::metadata::ChainMetadata::fetch(
        &relaychain.as_chain_string(),
        &relaychain.rpc_endpoint(),
        relaychain.at_block(),
    )
    .await;
    match meta.and_then(|m| m.constant_u64("Babe", "EpochDuration")) {
        Some(epoch) => {
            info!(
                "{}: epoch duration {epoch} (from Babe::EpochDuration)",
                relaychain.as_chain_string()
            );
            epoch
        }
        None => {
            let fallback = relaychain.epoch_duration();
            warn!(
                "{}: can't read Babe::EpochDuration, assuming {fallback}",
                relaychain.as_chain_string()
            );
            fallback
        }
    }
}

async fn is_westend(relaychain: &Relaychain) -> bool {
    match relaychain.chain_spec() {
        Some(spec) => spec_chain_id(spec)
            .await
            .is_ok_and(|id| id == WESTEND_SPEC_ID),
        None => matches!(relaychain, Relaychain::Westend { .. }),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn sync_relay_only(
    ns: DynNamespace,
    cmd: impl AsRef<str>,
    relaychain: &Relaychain,
    para_heads_env: Vec<(String, String)>,
    overrides_path: PathBuf,
    info_path: impl AsRef<str>,
    maybe_target_header: Option<String>,
    database: &str,
) -> Result<(DynNode, String, String), ()> {
    debug!("paras: \n {:?}", para_heads_env);
    let sync_db_path = format!("{}/sync-db", ns.base_dir().to_string_lossy());

    let mut env = if std::env::var("ZOMBIE_DUMP").is_ok() {
        [
            para_heads_env,
            vec![("ZOMBIE_DUMP".to_string(), "1".to_string())],
        ]
        .concat()
    } else {
        para_heads_env
    };

    if let Some(target_header_path) = maybe_target_header {
        env.push(("ZOMBIE_TARGET_HEADER_PATH".into(), target_header_path));
    }

    let rc_overrides_path = overrides_path.to_string_lossy().to_string();
    env.push(("ZOMBIE_RC_OVERRIDES_PATH".to_string(), rc_overrides_path));
    env.push(("RUST_LOG".into(), "doppelganger=debug".into()));
    // Ask for state without a range proof. A chain whose staking lives on
    // Asset Hub cannot be synced with proofs at all: one storage map turns the
    // responder's 2 MiB value budget into a >15 MiB proof, the cursor stops,
    // and peers ban the node for re-requesting the same range - sync freezes
    // silently at ~37%. Safe for a bite: the state is forked and its authority
    // set rewritten, so a proof of what is about to be overwritten buys nothing.
    env.push(("ZOMBIE_WARP_SKIP_PROOF".into(), "1".into()));
    env.push(("ZOMBIE_INFO_PATH".into(), info_path.as_ref().into()));
    // A custom relay is passed as a chain-spec path; the public networks are
    // known to the node by name.
    let chain = relaychain.chain_arg();
    let chain = chain.as_str();
    env.push(("ZOMBIE_CHAIN".into(), chain.into()));

    env.push((
        "ZOMBIE_RC_EPOCH_DURATION".into(),
        rc_epoch_duration(relaychain).await.to_string(),
    ));

    // Westend's GRANDPA history has a forced authority change, so a warp proof
    // from genesis doesn't verify: doppelganger skips the justification checks.
    if is_westend(relaychain).await {
        env.push(("ZOMBIE_IS_WESTEND".into(), "1".into()));
    }

    trace!("env: {env:?}");

    let metrics_random_port = get_random_port().await;
    let opts = SpawnNodeOptions::new("sync-node", cmd.as_ref())
        .args(vec![
            "--chain",
            chain,
            "--sync",
            "warp",
            "-d",
            &sync_db_path,
            "--prometheus-port",
            &metrics_random_port.to_string(),
            "--no-hardware-benchmarks",
            // needed to not drop the pre-migration state
            "--state-pruning",
            get_state_pruning_config().as_str(),
            "--database",
            database,
        ])
        .env(env);

    info!("🔎 sync node opts: {:?}", opts);
    let sync_node = ns.spawn_node(&opts).await.unwrap();
    let metrics_url = format!("http://127.0.0.1:{metrics_random_port}/metrics");

    debug!("prometheus link http://127.0.0.1:{metrics_random_port}/metrics");
    info!("📓 sync node logs: {}", sync_node.log_cmd());

    wait_ws_ready(&metrics_url).await.unwrap();
    let url = reqwest::Url::try_from(metrics_url.as_str()).unwrap();
    wait_sync(url).await.unwrap();
    info!("✅ Synced (chain: {})", chain);
    // we should just paused
    Ok((sync_node, sync_db_path, relaychain.as_chain_string()))
}

#[allow(clippy::too_many_arguments)]
pub async fn sync_para(
    ns: DynNamespace,
    cmd: impl AsRef<str>,
    parachain: &Parachain,
    relaychain: &Relaychain,
    relaychain_endpoint: impl AsRef<str>,
    overrides_path: PathBuf,
    info_path: impl AsRef<str>,
    maybe_target_header: Option<String>,
    database: &str,
) -> Result<(DynNode, String, String, String), ()> {
    let chain = parachain.as_chain_string(&relaychain.as_chain_string());
    let para_id_str = parachain.id().to_string();
    let sync_db_path = format!(
        "{}/paras/{}/sync-db",
        ns.base_dir().to_string_lossy(),
        chain,
    );

    let para_head_path = format!(
        "{}/paras/{}/head.txt",
        ns.base_dir().to_string_lossy(),
        chain,
    );

    let rpc_random_port = get_random_port().await;
    let metrics_random_port = get_random_port().await;
    let mut env = if std::env::var("ZOMBIE_DUMP").is_ok() {
        vec![("ZOMBIE_DUMP", "1")]
    } else {
        vec![]
    };

    if let Some(target_header_path) = maybe_target_header.as_ref() {
        env.push(("ZOMBIE_TARGET_HEADER_PATH", target_header_path));
    }

    let para_overrides_path = overrides_path.to_string_lossy().to_string();
    env.push(("ZOMBIE_PARA_OVERRIDES_PATH", &para_overrides_path));
    env.push(("ZOMBIE_PARA_HEAD_PATH", &para_head_path));
    env.push(("RUST_LOG", "doppelganger=debug"));
    // See sync_relay_only: without this, chains with large flat storage maps
    // freeze silently mid state-sync.
    env.push(("ZOMBIE_WARP_SKIP_PROOF", "1"));
    env.push(("ZOMBIE_INFO_PATH", info_path.as_ref()));
    env.push(("ZOMBIE_PARA_ID", &para_id_str));

    trace!("env: {env:?}");

    // Custom parachains: use the provided chain spec file path directly
    let chain_arg_for_custom;
    let dest_for_paseo = format!("{}/asset-hub-paseo.json", ns.base_dir().to_string_lossy(),);
    let chain_arg = if let Some(spec_path) = parachain.chain_spec_path() {
        chain_arg_for_custom = spec_path.to_string();
        chain_arg_for_custom.as_str()
    } else if chain == "asset-hub-paseo" {
        // get chain spec from https://paseo-r2.zondax.ch/chain-specs/paseo-asset-hub.json
        let response = reqwest::get(PASEO_ASSET_HUB_SPEC_URL)
            .await
            .unwrap_or_else(|_| panic!("Create file {dest_for_paseo} should work"));
        let mut file = std::fs::File::create(&dest_for_paseo)
            .unwrap_or_else(|_| panic!("Create file {dest_for_paseo} should work"));
        let mut content = Cursor::new(response.bytes().await.expect("Create cursor should works."));
        std::io::copy(&mut content, &mut file).expect("Copy bytes should works.");
        dest_for_paseo.as_str()
    } else if let Some(chain_spec) = parachain.chain_spec() {
        chain_spec
    } else {
        chain.as_ref()
    };

    // The relay side of the para node is started with the relay's chain-spec
    // when it is a custom one (e.g. from a Trinity stack): a node only knows
    // the public networks by name.
    let relay_chain_arg = relaychain.chain_arg();

    let unique_node_name = format!("sync-node-para-{}", chain.replace("-", "_"));
    info!(
        "🔄 Starting sync for parachain: {} with unique node name: {}",
        chain, unique_node_name
    );

    let opts = SpawnNodeOptions::new(unique_node_name.as_str(), cmd.as_ref())
        .args(vec![
            "--chain",
            chain_arg,
            "--sync",
            "warp",
            "-d",
            &sync_db_path,
            "--rpc-port",
            &rpc_random_port.to_string(),
            "--prometheus-port",
            &metrics_random_port.to_string(),
            "--relay-chain-rpc-url",
            relaychain_endpoint.as_ref(),
            "--no-hardware-benchmarks",
            // needed to not drop the pre-migration state
            "--state-pruning",
            get_state_pruning_config().as_str(),
            "--database",
            database,
            "--",
            "--chain",
            relay_chain_arg.as_str(),
        ])
        .env(env);

    info!("🔎 sync para opts: {:?}", opts);
    let sync_node = ns.spawn_node(&opts).await.unwrap();
    let metrics_url = format!("http://127.0.0.1:{metrics_random_port}/metrics");

    debug!("prometheus link http://127.0.0.1:{metrics_random_port}/metrics");
    info!("📓 sync para logs: {}", sync_node.log_cmd());

    wait_ws_ready(&metrics_url).await.unwrap();
    let url = reqwest::Url::try_from(metrics_url.as_str()).unwrap();

    match wait_sync(url).await {
        Ok(_) => info!("✅ Synced (chain: {}), stopping node.", chain),
        Err(e) => {
            error!("❌ Sync failed for parachain {}: {}", chain, e);
            return Err(());
        }
    }
    // we should just paused
    // sync_node.destroy().await.unwrap();
    Ok((
        sync_node,
        sync_db_path,
        //chain.as_ref().to_string(),
        chain_arg.to_string(),
        para_head_path,
    ))
}

// TODO: FIX terminal output on multiple tasks
async fn wait_sync(url: impl Into<Url>) -> Result<(), anyhow::Error> {
    const TERMINAL_WIDTH: u32 = 80;
    let url = url.into();

    print!("Syncing");
    let mut q = TERMINAL_WIDTH;
    // remove the first message
    q -= 7;

    while is_syncing(url.clone()).await {
        if q == 0 {
            print!("\x1b[2K"); // Clear the whole line
            print!("\x1b[80D"); // Move to the start of the line
            print!("Syncing");
            io::stdout().flush().unwrap();
            q = TERMINAL_WIDTH - 7;
        }
        print!(".");
        io::stdout().flush().unwrap();
        q -= 1;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }

    // ensure new line
    println!();

    Ok(())
}

async fn is_syncing(url: Url) -> bool {
    let metric = Metrics::metric_with_url("substrate_sub_libp2p_is_major_syncing", url).await;
    if let Ok(m) = metric {
        m == 1_f64
    } else {
        // Error getting metric
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn westend_by_name_or_by_chain_spec() {
        let dir = std::env::temp_dir().join(format!("zb-is-westend-{}", std::process::id()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let spec = |id: &str| {
            let path = dir.join(format!("{id}.json"));
            std::fs::write(&path, format!(r#"{{"id": "{id}"}}"#)).unwrap();
            Relaychain::new_custom("stack", path.to_string_lossy(), "wss://rpc", None, None)
        };

        assert!(is_westend(&Relaychain::new("westend")).await);
        assert!(is_westend(&spec("westend2")).await);
        assert!(!is_westend(&spec("paseo")).await);
        assert!(!is_westend(&Relaychain::new("paseo")).await);

        tokio::fs::remove_dir_all(&dir).await.unwrap();
    }
}
