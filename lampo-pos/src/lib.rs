//! Channel-free regtest terminal.
use std::fs::File;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, ensure, Result};
use bitcoin::constants::ChainHash;
use bitcoin::hashes::{sha256, Hash};
use bitcoin::secp256k1::PublicKey;
use bitcoin::Network;
use lightning::blinded_path::message::PosNotificationContext;
use lightning::offers::offer::Offer;
use lightning::offers::pos_terminal::{
    check_template, PosConfig, PosEvent, PosOrderId, PosTerminal,
};
use lightning::onion_message::messenger::{
    MessageSendInstructions, Responder, ResponseInstruction,
};
use lightning::onion_message::pos_notification::*;
use lightning::sign::{KeysManager, NodeSigner, Recipient};
use lightning::util::logger::{Logger, Record};
use lightning::util::ser::{Readable, ReadableArgs, Writeable};
use tempfile::NamedTempFile;
use tokio::sync::{mpsc, Notify};

mod peer;
#[cfg(test)]
mod tests;

struct Log;
impl Logger for Log {
    fn log(&self, _: Record) {}
}
type Keys = Arc<KeysManager<Log>>;
type Terminal = PosTerminal<Keys, Keys, Log>;
type Reply = (PosNotificationMessage, MessageSendInstructions);

enum Input {
    Notification(
        Box<PaymentNotification>,
        PosNotificationContext,
        Option<Responder>,
    ),
    Proof(PaymentProof, PosNotificationContext),
}

struct Handler {
    inbox: mpsc::Sender<Input>,
    replies: Mutex<Vec<Reply>>,
    wake: Notify,
}

impl PosNotificationMessageHandler for Handler {
    fn handle_payment_notification(
        &self,
        msg: PaymentNotification,
        ctx: PosNotificationContext,
        responder: Option<Responder>,
    ) -> Option<(PosNotificationMessage, ResponseInstruction)> {
        // Backpressure: never acknowledge a message we could not accept.
        if self
            .inbox
            .try_send(Input::Notification(Box::new(msg), ctx, responder))
            .is_err()
        {
            eprintln!("notification queue unavailable; reconcile with merchant");
        }
        None
    }
    fn handle_payment_proof(&self, msg: PaymentProof, ctx: PosNotificationContext) {
        if self.inbox.try_send(Input::Proof(msg, ctx)).is_err() {
            eprintln!("proof queue unavailable; reconcile with merchant");
        }
    }
    fn handle_notification_ack(&self, _: NotificationAck, _: PosNotificationContext) {}
    fn handle_notification_nack(&self, _: NotificationNack, _: PosNotificationContext) {}
    fn release_pending_messages(&self) -> Vec<Reply> {
        self.replies
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default()
    }
}

/// Single-writer store. A pending receipt is a recorded payment with no cashier acknowledgment.
pub struct Register {
    dir: PathBuf,
    lock: File,
    keys: Keys,
    merchant: PublicKey,
    template: Offer,
    terminal: Terminal,
    offers: Vec<(PosOrderId, String)>,
    seen: Vec<(PosOrderId, String)>,
    failed: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Receipt {
    pub id: String,
    pub checkout: usize,
    pub amount_msats: u64,
    pub additional: bool,
}

impl Register {
    /// Use a dedicated private directory and a fresh, persistent device seed.
    /// Pass `initialize` only during provisioning; never reset on read failure.
    pub fn open(
        dir: &Path,
        seed: &[u8; 32],
        merchant: PublicKey,
        template: Offer,
        initialize: bool,
    ) -> Result<Self> {
        let chain = ChainHash::using_genesis_block(Network::Regtest);
        check_template(&template, chain).map_err(|e| anyhow!("invalid template: {e:?}"))?;
        ensure!(
            !template.offer_features().requires_payment_notifications(),
            "notifications must be optional"
        );
        let dir = dir.canonicalize()?;
        let lock = File::open(&dir)?;
        lock.try_lock()?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
        let keys = Arc::new(KeysManager::new(
            seed,
            now.as_secs(),
            now.subsec_nanos(),
            false,
            Log,
        ));
        let config = PosConfig::new(chain, Some(merchant));
        let terminal = Terminal::new(keys.clone(), keys.clone(), Log, config.clone());
        let mut reg = Self {
            dir,
            lock,
            keys,
            merchant,
            template,
            terminal,
            offers: vec![],
            seen: vec![],
            failed: false,
        };
        let path = reg.dir.join("register");
        if initialize {
            ensure!(!path.try_exists()?, "register exists");
            reg.commit()?;
        } else {
            let data = std::fs::read(path)?;
            let (checksum, mut body) = data
                .split_at_checked(32)
                .ok_or_else(|| anyhow!("short register"))?;
            ensure!(
                sha256::Hash::hash(body).as_byte_array() == checksum,
                "corrupt register"
            );
            body = body
                .strip_prefix(reg.header()?.as_slice())
                .ok_or_else(|| anyhow!("wrong device, merchant, template or version"))?;
            let decode = |e| anyhow!("invalid register: {e:?}");
            reg.offers = Readable::read(&mut body).map_err(decode)?;
            reg.seen = Readable::read(&mut body).map_err(decode)?;
            reg.terminal =
                Terminal::read(&mut body, (reg.keys.clone(), reg.keys.clone(), Log, config))
                    .map_err(decode)?;
            ensure!(
                body.is_empty() && reg.offers.len() == reg.terminal.orders().len(),
                "inconsistent register"
            );
            reg.lock.sync_all()?;
        }
        Ok(reg)
    }

    fn header(&self) -> Result<Vec<u8>> {
        let device = self
            .keys
            .get_node_id(Recipient::Node)
            .map_err(|_| anyhow!("device key"))?;
        Ok(format!("lampo-pos:1:{device}:{}:{}\n", self.merchant, self.template).into_bytes())
    }

    fn commit(&mut self) -> Result<()> {
        self.failed = true;
        let mut body = self.header()?;
        self.offers.write(&mut body)?;
        self.seen.write(&mut body)?;
        self.terminal.write(&mut body)?;
        let mut tmp = NamedTempFile::new_in(&self.dir)?;
        tmp.write_all(sha256::Hash::hash(&body).as_byte_array())?;
        tmp.write_all(&body)?;
        tmp.as_file().sync_all()?;
        tmp.persist(self.dir.join("register"))?;
        self.lock.sync_all()?;
        self.failed = false;
        Ok(())
    }

    /// Checkout numbers start at one. Retrying the same unpaid checkout returns its original offer.
    pub fn checkout(&mut self, number: usize, sats: u64, description: String) -> Result<String> {
        ensure!(
            !self.failed && number > 0 && number <= self.offers.len() + 1,
            "invalid checkout or failed register"
        );
        let amount = sats
            .checked_mul(1000)
            .ok_or_else(|| anyhow!("amount overflow"))?;
        ensure!(!self.template.is_expired(), "expired template");
        if let Some((id, offer)) = self.offers.get(number - 1) {
            let order = self
                .terminal
                .order(id)
                .ok_or_else(|| anyhow!("missing order"))?;
            ensure!(
                order.payment.is_none()
                    && order.amount_msats == amount
                    && order.description == description,
                "paid or conflicting checkout"
            );
            return Ok(offer.clone());
        }
        let (id, offer) = self
            .terminal
            .create_order(&self.template, amount, description, None)
            .map_err(|e| anyhow!("order: {e:?}"))?;
        self.offers.push((id, offer.to_string()));
        self.commit()?;
        Ok(offer.to_string())
    }

    pub fn pending(&self) -> Result<Vec<Receipt>> {
        ensure!(!self.failed, "reopen register");
        let mut receipts = vec![];
        for (i, (order_id, _)) in self.offers.iter().enumerate() {
            let order = self
                .terminal
                .order(order_id)
                .ok_or_else(|| anyhow!("missing order"))?;
            for (n, payment) in order
                .payment
                .iter()
                .chain(&order.additional_payments)
                .enumerate()
            {
                let id = format!(
                    "{}:{}",
                    sha256::Hash::hash(&order_id.0),
                    payment.payment_hash
                );
                if !self.seen.iter().any(|(_, seen)| seen == &id) {
                    receipts.push(Receipt {
                        id,
                        checkout: i + 1,
                        amount_msats: payment.amount_msats,
                        additional: n != 0,
                    });
                }
            }
        }
        Ok(receipts)
    }

    pub fn acknowledge(&mut self, id: String) -> Result<()> {
        let receipt = self
            .pending()?
            .into_iter()
            .find(|r| r.id == id)
            .ok_or_else(|| anyhow!("unknown pending receipt"))?;
        self.seen.push((self.offers[receipt.checkout - 1].0, id));
        self.commit()
    }

    fn process(&mut self, input: Input) -> Result<(Option<Reply>, bool)> {
        ensure!(!self.failed, "reopen register");
        let reply = match input {
            Input::Notification(msg, ctx, r) => {
                self.terminal.handle_payment_notification(*msg, ctx, r)
            }
            Input::Proof(msg, ctx) => {
                self.terminal.handle_payment_proof(msg, ctx);
                None
            }
        };
        let mut changed = false;
        for event in self.terminal.get_and_clear_pending_events() {
            match event {
                PosEvent::OrderPaid { .. } | PosEvent::AdditionalPayment { .. } => changed = true,
                PosEvent::NotificationRefused {
                    payment_hash,
                    reason,
                    ..
                } => {
                    eprintln!("refused {payment_hash}: {reason:?}; reconcile with merchant");
                }
            }
        }
        if changed {
            self.commit()?;
        }
        Ok((reply.map(|(msg, r)| (msg, r.into_instructions())), changed))
    }

    /// Run on a multi-thread Tokio runtime. `changed` signals newly committed receipts.
    /// Cancel and await the listener before reopening the register.
    pub async fn listen(mut self, addr: SocketAddr, changed: Arc<Notify>) -> Result<()> {
        ensure!(!self.failed, "reopen register");
        ensure!(
            tokio::runtime::Handle::try_current()?.runtime_flavor()
                == tokio::runtime::RuntimeFlavor::MultiThread,
            "multi-thread runtime required"
        );
        let (tx, mut rx) = mpsc::channel(32);
        let handler = Arc::new(Handler {
            inbox: tx,
            replies: Mutex::default(),
            wake: Notify::new(),
        });
        let peer = tokio::spawn(peer::run(
            self.keys.clone(),
            self.merchant,
            addr,
            handler.clone(),
        ));
        let _stop = StopPeer(peer.abort_handle());
        tokio::pin!(peer);
        loop {
            let input = tokio::select! { r=&mut peer=>return r?, msg=rx.recv()=>msg.ok_or_else(||anyhow!("peer stopped"))? };
            // Keep the writer and its lock scoped to this task, including during cancellation.
            let (reply, updated) = tokio::task::block_in_place(|| self.process(input))?;
            if let Some(reply) = reply {
                let mut q = handler
                    .replies
                    .lock()
                    .map_err(|_| anyhow!("reply queue poisoned"))?;
                // Replies are best effort. A retry regenerates the ACK from committed state.
                if q.len() < 32 {
                    q.push(reply);
                } else {
                    drop(q);
                    eprintln!("reply queue full; merchant may retry");
                }
                handler.wake.notify_one();
            }
            if updated {
                changed.notify_one();
            }
        }
    }
}

struct StopPeer(tokio::task::AbortHandle);
impl Drop for StopPeer {
    fn drop(&mut self) {
        self.0.abort();
    }
}
