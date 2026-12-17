use super::*;
use bitcoin::secp256k1::{Keypair, Secp256k1};
use lightning::blinded_path::message::{BlindedMessagePath, MessageContext};
use lightning::offers::offer::OfferBuilder;
use lightning::offers::payment_notification::UnsignedPaymentNotification;
use lightning::offers::payment_token::payment_token_hash;
use lightning::types::payment::PaymentPreimage;

struct Merchant(Notify);
impl PosNotificationMessageHandler for Merchant {
    fn handle_payment_notification(
        &self,
        _: PaymentNotification,
        _: PosNotificationContext,
        _: Option<Responder>,
    ) -> Option<(PosNotificationMessage, ResponseInstruction)> {
        None
    }
    fn handle_notification_ack(&self, ack: NotificationAck, ctx: PosNotificationContext) {
        assert_eq!(ack.payment_hash, PaymentPreimage([3; 32]).into());
        assert!(
            matches!(ctx,PosNotificationContext::ReplyPath{payment_hash} if payment_hash==ack.payment_hash)
        );
        self.0.notify_one();
    }
    fn handle_notification_nack(&self, _: NotificationNack, _: PosNotificationContext) {
        panic!("unexpected NACK")
    }
    fn handle_payment_proof(&self, _: PaymentProof, _: PosNotificationContext) {}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tcp_notification_ack_and_shutdown() {
    use lightning::blinded_path::EmptyNodeIdLookUp;
    use lightning::ln::peer_handler::{
        ErroringMessageHandler, IgnoringMessageHandler, MessageHandler, PeerManager,
    };
    use lightning::onion_message::messenger::{DefaultMessageRouter, Destination, OnionMessenger};
    use lightning::routing::gossip::NetworkGraph;
    use lightning::sign::EntropySource;
    use tokio::time::{timeout, Duration};
    let dir = tempfile::tempdir().unwrap();
    let mut reg = open(dir.path(), true).unwrap();
    let offer: Offer = reg
        .checkout(1, 500, "coffee".into())
        .unwrap()
        .parse()
        .unwrap();
    let terminal = reg.keys.get_node_id(Recipient::Node).unwrap();
    let Input::Notification(msg, _, _) = message(&reg, 0, 3, 500000) else {
        panic!()
    };
    let keys = merchant();
    let handler = Arc::new(Merchant(Notify::new()));
    let graph = Arc::new(NetworkGraph::new(Network::Regtest, Log));
    let messenger = Arc::new(OnionMessenger::new(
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
    ));
    let manager = Arc::new(PeerManager::new(
        MessageHandler {
            chan_handler: ErroringMessageHandler::new(),
            route_handler: IgnoringMessageHandler {},
            onion_message_handler: messenger.clone(),
            custom_message_handler: IgnoringMessageHandler {},
            send_only_message_handler: IgnoringMessageHandler {},
        },
        123,
        &keys.get_secure_random_bytes(),
        Log,
        keys.clone(),
    ));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = socket.local_addr().unwrap();
    let updated = Arc::new(Notify::new());
    let task = tokio::spawn(reg.listen(addr, updated.clone()));
    timeout(Duration::from_secs(8), async {
        let (stream, _) = socket.accept().await.unwrap();
        let closed = tokio::spawn(lightning_net_tokio::setup_inbound(
            manager.clone(),
            stream.into_std().unwrap(),
        ));
        while manager.peer_by_node_id(&terminal).is_none() {
            tokio::task::yield_now().await;
        }
        let context = MessageContext::PosNotification(PosNotificationContext::ReplyPath {
            payment_hash: msg.payment_hash(),
        });
        let reply_path = BlindedMessagePath::one_hop(
            keys.get_node_id(Recipient::Node).unwrap(),
            keys.get_receive_auth_key(),
            context,
            false,
            &*keys,
            &Secp256k1::new(),
        );
        let destination = Destination::BlindedPath(offer.notification_paths()[0].clone());
        messenger
            .send_onion_message(
                PosNotificationMessage::PaymentNotification(*msg),
                MessageSendInstructions::WithSpecifiedReplyPath {
                    destination,
                    reply_path,
                },
            )
            .unwrap();
        manager.process_events();
        updated.notified().await;
        handler.0.notified().await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let reg = open(dir.path(), false).unwrap();
        assert_eq!(reg.pending().unwrap().len(), 1);
        // Reconnect with the same identity without waiting for remote EOF first.
        let restarted = tokio::spawn(reg.listen(addr, updated));
        let (stream, _) = socket.accept().await.unwrap();
        let reconnected = tokio::spawn(lightning_net_tokio::setup_inbound(
            manager.clone(),
            stream.into_std().unwrap(),
        ));
        closed.await.unwrap();
        while manager.peer_by_node_id(&terminal).is_none() {
            tokio::task::yield_now().await;
        }
        restarted.abort();
        assert!(restarted.await.unwrap_err().is_cancelled());
        reconnected.await.unwrap();
    })
    .await
    .unwrap();
}

fn merchant() -> Keys {
    Arc::new(KeysManager::new(&[9; 32], 123, 4, false, Log))
}

fn issuer() -> Keypair {
    Keypair::from_seckey_slice(&Secp256k1::new(), &[11; 32]).unwrap()
}

fn template() -> Offer {
    let keys = merchant();
    let id = keys.get_node_id(Recipient::Node).unwrap();
    let path = BlindedMessagePath::one_hop(
        id,
        keys.get_receive_auth_key(),
        MessageContext::Custom(vec![]),
        false,
        &*keys,
        &Secp256k1::new(),
    );
    OfferBuilder::new(issuer().public_key())
        .chain(Network::Regtest)
        .path(path)
        .supports_payment_notifications()
        .build()
        .unwrap()
}

fn open(dir: &Path, init: bool) -> Result<Register> {
    let offer = template();
    Register::open(
        dir,
        &[7; 32],
        merchant().get_node_id(Recipient::Node).unwrap(),
        offer,
        init,
    )
}

fn message(reg: &Register, index: usize, byte: u8, amount: u64) -> Input {
    signed_message(reg, index, byte, amount, &issuer())
}

fn signed_message(reg: &Register, index: usize, byte: u8, amount: u64, signer: &Keypair) -> Input {
    let id = reg.offers[index].0;
    let token = reg.terminal.order(&id).unwrap().payment_token;
    let secp = Secp256k1::new();
    let keys = merchant();
    let preimage = PaymentPreimage([byte; 32]);
    let msg = UnsignedPaymentNotification::new(
        &*keys,
        payment_token_hash(&token),
        preimage.into(),
        preimage,
        amount,
    )
    .sign_with_keys(signer, &secp);
    Input::Notification(
        Box::new(msg),
        PosNotificationContext::NotificationPath { order_id: id.0 },
        None,
    )
}

#[test]
fn orders_keep_template_issuer_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let mut reg = open(dir.path(), true).unwrap();
    let expected = reg.template.issuer_signing_pubkey().unwrap();
    assert_ne!(expected, reg.merchant);
    let first: Offer = reg
        .checkout(1, 500, "coffee".into())
        .unwrap()
        .parse()
        .unwrap();
    drop(reg);
    let mut reg = open(dir.path(), false).unwrap();
    let second: Offer = reg.checkout(2, 300, "tea".into()).unwrap().parse().unwrap();
    for order in [&first, &second] {
        assert_eq!(order.issuer_signing_pubkey(), Some(expected));
    }
    let peer = Keypair::from_secret_key(&Secp256k1::new(), &merchant().get_node_secret_key());
    let wrong = signed_message(&reg, 0, 1, 500000, &peer);
    assert!(!reg.process(wrong).unwrap().1);
    assert!(reg.pending().unwrap().is_empty());
    assert!(reg.process(message(&reg, 0, 1, 500000)).unwrap().1);
    assert_eq!(reg.pending().unwrap().len(), 1);
}

#[test]
fn recovery_and_replay() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = open(dir.path(), true).unwrap();
    assert!(open(dir.path(), false).is_err());
    let offer = r.checkout(1, 500, "coffee".into()).unwrap();
    drop(r);
    let mut r = open(dir.path(), false).unwrap();
    assert_eq!(offer, r.checkout(1, 500, "coffee".into()).unwrap());
    assert!(r.checkout(1, 501, "coffee".into()).is_err());
    r.process(message(&r, 0, 1, 499999)).unwrap();
    assert!(r.pending().unwrap().is_empty());
    r.process(message(&r, 0, 2, 500000)).unwrap();
    let paid = r.pending().unwrap();
    assert_eq!(paid.len(), 1);
    assert!(!paid[0].additional);
    drop(r);
    let mut r = open(dir.path(), false).unwrap();
    assert!(r.checkout(1, 500, "coffee".into()).is_err());
    r.process(message(&r, 0, 2, 500000)).unwrap();
    assert_eq!(r.pending().unwrap(), paid);
    r.acknowledge(paid[0].id.clone()).unwrap();
    drop(r);
    let mut r = open(dir.path(), false).unwrap();
    assert!(r.pending().unwrap().is_empty());
    r.process(message(&r, 0, 3, 500000)).unwrap();
    let extra = r.pending().unwrap();
    assert_eq!(extra.len(), 1);
    assert!(extra[0].additional);
}

#[test]
fn abrupt_exit_preserves_one_unseen_sale() {
    const CHILD_DIR: &str = "LAMPO_POS_EXIT_TEST_DIR";
    if let Some(dir) = std::env::var_os(CHILD_DIR) {
        let mut reg = open(Path::new(&dir), true).unwrap();
        reg.checkout(1, 500, "espresso".into()).unwrap();
        assert!(reg.process(message(&reg, 0, 7, 500000)).unwrap().1);
        // Skip all destructors, including the register and directory lock.
        std::process::exit(73);
    }
    let dir = tempfile::tempdir().unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "tests::abrupt_exit_preserves_one_unseen_sale"])
        .env(CHILD_DIR, dir.path())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(73));
    let mut reg = open(dir.path(), false).unwrap();
    let receipts = reg.pending().unwrap();
    assert_eq!(receipts.len(), 1);
    assert!(!reg.process(message(&reg, 0, 7, 500000)).unwrap().1);
    assert_eq!(reg.pending().unwrap(), receipts);
}

#[test]
fn wrong_device_and_corrupt_snapshot_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let reg = open(dir.path(), true).unwrap();
    let peer = reg.merchant;
    drop(reg);
    assert!(Register::open(dir.path(), &[8; 32], peer, template(), false).is_err());
    let path = dir.path().join("register");
    let mut buf = std::fs::read(&path).unwrap();
    *buf.last_mut().unwrap() ^= 1;
    std::fs::write(&path, &buf).unwrap();
    assert!(open(dir.path(), false).is_err());
    assert!(open(dir.path(), true).is_err());
    assert_eq!(std::fs::read(path).unwrap(), buf);
}

#[test]
fn failed_commit_poisons_writer() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = open(dir.path(), true).unwrap();
    r.checkout(1, 1, "tea".into()).unwrap();
    r.dir = dir.path().join("missing");
    assert!(r.process(message(&r, 0, 1, 1000)).is_err());
    assert!(r.pending().is_err());
    assert!(r.process(message(&r, 0, 1, 1000)).is_err());
    drop(r);
    let mut r = open(dir.path(), false).unwrap();
    assert!(r.pending().unwrap().is_empty());
    r.process(message(&r, 0, 1, 1000)).unwrap();
    assert_eq!(r.pending().unwrap().len(), 1);
}

#[test]
fn ack_only_after_commit() {
    use lightning::util::ser::BigSize;
    let dir = tempfile::tempdir().unwrap();
    let mut reg = open(dir.path(), true).unwrap();
    reg.checkout(1, 500, "coffee".into()).unwrap();
    let notify = |reg: &Register| {
        // Responder has a private constructor; encode its reply-path TLV as on the wire.
        let path = reg.template.paths()[0].encode();
        let mut record = BigSize(0).encode();
        BigSize(path.len() as u64).write(&mut record).unwrap();
        record.extend(path);
        let mut bytes = BigSize(record.len() as u64).encode();
        bytes.extend(record);
        let responder = Responder::read(&mut bytes.as_slice()).unwrap();
        let Input::Notification(msg, ctx, _) = message(reg, 0, 9, 500000) else {
            panic!()
        };
        Input::Notification(msg, ctx, Some(responder))
    };
    reg.dir = dir.path().join("missing");
    assert!(reg.process(notify(&reg)).is_err());
    assert!(reg.process(notify(&reg)).is_err());
    drop(reg);
    for first in [true, false] {
        let mut reg = open(dir.path(), false).unwrap();
        let (reply, changed) = reg.process(notify(&reg)).unwrap();
        assert_eq!(changed, first);
        assert!(matches!(
            reply,
            Some((
                PosNotificationMessage::NotificationAck(_),
                MessageSendInstructions::ForReply { .. }
            ))
        ));
        drop(reg);
        assert_eq!(open(dir.path(), false).unwrap().pending().unwrap().len(), 1);
    }
}
