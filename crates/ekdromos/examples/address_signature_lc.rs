//! Sign a message for an Orchard address with a light client, with both authorities, and verify
//! from the text forms.
//!
//! ```sh
//! cargo run --release -p ekdromos --example address_signature_lc
//! ```

use std::num::NonZeroU32;

use ekdromos::address_signature::{
    ReceiveAuthoritySignature, SpendAuthoritySignature, orchard_receiver, verify_receive_authority,
    verify_spend_authority,
};
use ekdromos::config::{Birthday, ChainType, DEFAULT_INDEXER_URI, WalletConfig};
use ekdromos::lightclient::store::MemoryStore;
use ekdromos::lightclient::{Encryption, LightClient};
use ekdromos::wallet::WalletSettings;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let chain_type = ChainType::Mainnet;
    let client = LightClient::create(
        MemoryStore::default(),
        chain_type,
        DEFAULT_INDEXER_URI.parse()?,
        WalletConfig::NewSeed {
            no_of_accounts: NonZeroU32::MIN,
            birthday: Birthday::Height(419_200),
            wallet_settings: WalletSettings::default(),
        },
        Encryption::None,
    )
    .await?;
    let unified_addresses = client.unified_addresses().await;
    let encoded = unified_addresses
        .values()
        .next()
        .ok_or("no address")?
        .encode(&chain_type);
    let message = b"I control this address";

    let address = orchard_receiver(chain_type, &encoded)?;

    let spend = client.sign_spend_authority(&address, message).await?;
    let spend: SpendAuthoritySignature = spend.to_string().parse()?;
    verify_spend_authority(chain_type, &address, message, &spend)?;
    println!("{spend}");

    let receive = client.sign_receive_authority(&address, message).await?;
    let receive: ReceiveAuthoritySignature = receive.to_string().parse()?;
    verify_receive_authority(chain_type, &address, message, &receive)?;
    println!("{receive}");

    Ok(())
}
