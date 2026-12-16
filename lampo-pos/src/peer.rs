use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{ensure, Result};
use bitcoin::{secp256k1::PublicKey, Network};
use lightning::blinded_path::EmptyNodeIdLookUp;
use lightning::ln::peer_handler::{
    ErroringMessageHandler, IgnoringMessageHandler, MessageHandler, PeerManager,
};
use lightning::onion_message::messenger::{DefaultMessageRouter, OnionMessenger};
use lightning::routing::gossip::NetworkGraph;
use lightning::sign::EntropySource;
use lightning_net_tokio::connect_outbound;

use crate::{Handler, Keys, Log};

struct Disconnect<F: Fn()>(F);
impl<F: Fn()> Drop for Disconnect<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

pub(super) async fn run(
    keys: Keys,
    merchant: PublicKey,
    addr: SocketAddr,
    handler: Arc<Handler>,
) -> Result<()> {
    let graph = Arc::new(NetworkGraph::new(Network::Regtest, Log));
    let messenger = OnionMessenger::new(
        keys.clone(),
        keys.clone(),
        Log,
        EmptyNodeIdLookUp {},
        DefaultMessageRouter::new(graph, keys.clone()),
        IgnoringMessageHandler {},
        IgnoringMessageHandler {},
        IgnoringMessageHandler {},
        handler.clone(),
        IgnoringMessageHandler {},
    );
    let manager = Arc::new(PeerManager::new(
        MessageHandler {
            chan_handler: ErroringMessageHandler::new(),
            route_handler: IgnoringMessageHandler {},
            onion_message_handler: messenger,
            custom_message_handler: IgnoringMessageHandler {},
            send_only_message_handler: IgnoringMessageHandler {},
        },
        SystemTime::now()
            .duration_since(UNIX_EPOCH)?
            .as_secs()
            .try_into()?,
        &keys.get_secure_random_bytes(),
        Log,
        keys,
    ));
    // The net-tokio connection task outlives its completion future.
    let _disconnect = Disconnect(|| manager.disconnect_all_peers());
    loop {
        if let Some(closed) = connect_outbound(manager.clone(), merchant, addr).await {
            tokio::pin!(closed);
            let mut timer = tokio::time::interval(Duration::from_secs(10));
            loop {
                tokio::select! {
                    _=&mut closed=>break,
                    _=handler.wake.notified()=>manager.process_events(),
                    _=timer.tick()=>{
                        manager.timer_tick_occurred();
                        if let Some(peer)=manager.peer_by_node_id(&merchant) {
                            ensure!(peer.init_features.supports_onion_messages(),"merchant cannot relay onion messages");
                        }
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}
