use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use lampo_pos::Register;
use tokio::sync::Notify;

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let dir = PathBuf::from(args.next().context("missing private directory")?);
    let action = args
        .next()
        .context("expected init, order, listen, pending or ack")?;
    let seed: [u8; 32] = std::fs::read(dir.join("device.seed"))?
        .try_into()
        .map_err(|_| anyhow!("expected a 32-byte device.seed"))?;
    let peer = std::fs::read_to_string(dir.join("merchant.pub"))?
        .trim()
        .parse()?;
    let template = std::fs::read_to_string(dir.join("template"))?
        .trim()
        .parse()
        .map_err(|_| anyhow!("invalid template"))?;
    let mut reg = Register::open(&dir, &seed, peer, template, action == "init")?;
    match action.as_str() {
        "init" => (),
        "order" => println!(
            "{}",
            reg.checkout(
                args.next().context("checkout number")?.parse()?,
                500,
                "Espresso".into()
            )?
        ),
        "listen" => {
            let changed = Arc::new(Notify::new());
            let addr = args.next().context("merchant address")?.parse()?;
            let mut task = tokio::spawn(reg.listen(addr, changed.clone()));
            loop {
                tokio::select! {
                    result=&mut task=>return result?,
                    _=changed.notified()=>println!("Register updated. Check pending receipts."),
                }
            }
        }
        "pending" => {
            for receipt in reg.pending()? {
                println!("{receipt:?}");
            }
        }
        "ack" => reg.acknowledge(args.next().context("receipt ID")?)?,
        _ => anyhow::bail!("unknown action"),
    }
    Ok(())
}
