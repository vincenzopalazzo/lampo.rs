# Regtest espresso terminal

This isolated workspace uses the provisional wire format in [LDK #98](https://github.com/vincenzopalazzo/rust-lightning/pull/98). It cannot accept mainnet templates. Use a merchant with that protocol; the normal Lampo workspace uses a different LDK revision.

Run `cargo test --locked` here to exercise signed notifications over local TCP without a wallet or Bitcoin RPC. The test merchant signs a fixture; this does not demonstrate an actual Lightning payment.

Provision a private local directory (`0700`) outside the repo. Store a fresh 32-byte random binary `device.seed` there, plus the merchant's authenticated peer public key in `merchant.pub` (hex) and its regtest template offer in `template` (text). Never use wallet keys. Protect the directory: the register includes preimages and assumes trusted storage. Its checksum detects accidental corruption, not malicious rollback.

Authenticate the template during provisioning. LDK reads `offer_issuer_id` from it to seal orders and verify signed notifications. Reuse the same template across orders and restarts: creating a fresh template in this LDK revision generates a new issuer key. `merchant.pub` identifies the Lightning peer for the connection and notification path. It can differ from the issuer key.

```sh
cargo run --locked --example espresso -- "$DIR" init
cargo run --locked --example espresso -- "$DIR" order 1
cargo run --locked --example espresso -- "$DIR" listen 127.0.0.1:9735
# Stop the listener before opening the register from another process.
cargo run --locked --example espresso -- "$DIR" pending
cargo run --locked --example espresso -- "$DIR" ack "$RECEIPT_ID"
```

Show the offer from `order` only once the merchant is reachable. Reuse the checkout number on retry. Do not interpret a timeout or a register update as a sale. Check `pending` on startup and after stopping. Fulfill once per checkout, using the receipt ID for deduplication. An additional payment requires manual review. `ack` marks a cashier receipt handled; the network ACK is released separately after the register is synced. If delivery fails or the device loses its state, reconcile with the merchant before requesting another payment. Never initialize over a lost register.

Small-volume experiment only: every commit rewrites the full register. There is no pruning, migration or rollback protection.
