//! Module for configuration and construction of [`crate::wallet::LightWallet`].

use std::{collections::BTreeMap, num::NonZeroU32};

use bip0039::English;
use http::uri::InvalidUri;

use zcash_protocol::consensus::{BlockHeight, NetworkUpgrade, Parameters};

pub use bip0039::Mnemonic;
pub use ekdromos_common::chain::{ChainType, InvalidChainType, LocalNetwork, REGTEST_NETWORK};
pub use ekdromos_common::keys::OutgoingKeys;
pub use zcash_keys::keys::{
    OutgoingViewingKey, UnifiedFullViewingKey, UnifiedIncomingViewingKey, UnifiedSpendingKey,
};

use crate::wallet::{
    WalletBase, WalletSettings,
    error::{KeyError, WalletError},
    keys::unified::UnifiedKeyStore,
};

pub const DEFAULT_INDEXER_URI: &str = "https://zec.rocks:443";
pub const DEFAULT_INDEXER_URI_TESTNET: &str = "https://testnet.zec.rocks";

/// The first block that can hold activity of a wallet. Sync starts there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Birthday {
    /// 100 blocks below the chain tip of the indexer, for keys that have no history. Only
    /// [`crate::lightclient::LightClient::create`] can resolve it.
    ChainTip,
    Height(u32),
    /// The earliest birthday. Sync scans the whole shielded chain.
    SaplingActivation,
}

/// Configuration data for the construction of a [`crate::wallet::LightWallet`].
#[derive(Clone)]
pub enum WalletConfig {
    /// Generate a wallet with a new seed for a number of accounts.
    NewSeed {
        no_of_accounts: NonZeroU32,
        birthday: Birthday,
        wallet_settings: WalletSettings,
    },
    /// Generate a wallet from a mnemonic phrase for a number of accounts.
    MnemonicPhrase {
        mnemonic: Mnemonic,
        no_of_accounts: NonZeroU32,
        birthday: Birthday,
        wallet_settings: WalletSettings,
    },
    /// Generate a wallet from a unified full viewing key.
    Ufvk {
        ufvk: UnifiedFullViewingKey,
        birthday: Birthday,
        wallet_settings: WalletSettings,
    },
    Uivk {
        uivk: UnifiedIncomingViewingKey,
        birthday: Birthday,
        wallet_settings: WalletSettings,
    },
    Ovk {
        ovks: OutgoingKeys,
        birthday: Birthday,
        wallet_settings: WalletSettings,
    },
    /// Generate a wallet from a unified spending key.
    Usk {
        usk: UnifiedSpendingKey,
        birthday: Birthday,
        wallet_settings: WalletSettings,
    },
}

impl std::fmt::Debug for WalletConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WalletConfig::NewSeed {
                no_of_accounts,
                birthday,
                wallet_settings,
            } => f
                .debug_struct("NewSeed")
                .field("no_of_accounts", no_of_accounts)
                .field("birthday", birthday)
                .field("wallet_settings", wallet_settings)
                .finish(),
            WalletConfig::MnemonicPhrase {
                mnemonic: _,
                no_of_accounts,
                birthday,
                wallet_settings,
            } => f
                .debug_struct("MnemonicPhrase")
                .field("mnemonic", &"...")
                .field("no_of_accounts", no_of_accounts)
                .field("birthday", birthday)
                .field("wallet_settings", wallet_settings)
                .finish(),
            WalletConfig::Ufvk {
                ufvk,
                birthday,
                wallet_settings,
            } => f
                .debug_struct("Ufvk")
                .field("ufvk", ufvk)
                .field("birthday", birthday)
                .field("wallet_settings", wallet_settings)
                .finish(),
            WalletConfig::Uivk {
                uivk,
                birthday,
                wallet_settings,
            } => f
                .debug_struct("Uivk")
                .field("uivk", uivk)
                .field("birthday", birthday)
                .field("wallet_settings", wallet_settings)
                .finish(),
            WalletConfig::Ovk {
                ovks,
                birthday,
                wallet_settings,
            } => f
                .debug_struct("Ovk")
                .field("ovks", ovks)
                .field("birthday", birthday)
                .field("wallet_settings", wallet_settings)
                .finish(),
            WalletConfig::Usk {
                usk,
                birthday,
                wallet_settings,
            } => f
                .debug_struct("Usk")
                .field("usk", usk)
                .field("birthday", birthday)
                .field("wallet_settings", wallet_settings)
                .finish(),
        }
    }
}

impl Birthday {
    #[allow(clippy::result_large_err)]
    fn height(self, chain_type: ChainType) -> Result<BlockHeight, WalletError> {
        match self {
            Birthday::ChainTip => Err(WalletError::ChainTipUnknown),
            Birthday::Height(height) => Ok(BlockHeight::from_u32(height)),
            Birthday::SaplingActivation => Ok(chain_type
                .activation_height(NetworkUpgrade::Sapling)
                .expect("should have some sapling activation height")),
        }
    }
}

impl WalletConfig {
    pub(crate) fn birthday_mut(&mut self) -> &mut Birthday {
        match self {
            WalletConfig::NewSeed { birthday, .. }
            | WalletConfig::MnemonicPhrase { birthday, .. }
            | WalletConfig::Ufvk { birthday, .. }
            | WalletConfig::Uivk { birthday, .. }
            | WalletConfig::Ovk { birthday, .. }
            | WalletConfig::Usk { birthday, .. } => birthday,
        }
    }

    /// Resolves the wallet config into the base data needed to construct the wallet.
    ///
    /// `NewSeed` generates the wallet base data from a new 24-word mnemonic.
    #[allow(clippy::result_large_err)]
    pub(crate) fn resolve(self, chain_type: ChainType) -> Result<WalletBase, WalletError> {
        match self {
            WalletConfig::NewSeed {
                no_of_accounts,
                birthday,
                wallet_settings,
            } => WalletConfig::MnemonicPhrase {
                mnemonic: Mnemonic::<English>::generate(bip0039::Count::Words24),
                no_of_accounts,
                birthday,
                wallet_settings,
            }
            .resolve(chain_type),
            WalletConfig::MnemonicPhrase {
                mnemonic,
                no_of_accounts,
                birthday,
                wallet_settings,
            } => {
                let no_of_accounts = u32::from(no_of_accounts);
                let unified_key_store = (0..no_of_accounts)
                    .map(|account_index| {
                        let account_id = zip32::AccountId::try_from(account_index)?;
                        Ok((
                            account_id,
                            UnifiedKeyStore::new_from_mnemonic(chain_type, &mnemonic, account_id)?,
                        ))
                    })
                    .collect::<Result<BTreeMap<_, _>, KeyError>>()?;
                Ok(WalletBase {
                    unified_key_store,
                    mnemonic: Some(mnemonic),
                    birthday: birthday.height(chain_type)?,
                    wallet_settings,
                    encryption: None,
                })
            }
            WalletConfig::Ufvk {
                ufvk,
                birthday,
                wallet_settings,
            } => {
                let mut unified_key_store = BTreeMap::new();
                unified_key_store.insert(
                    zip32::AccountId::ZERO,
                    UnifiedKeyStore::View(Box::new(ufvk)),
                );
                Ok(WalletBase {
                    unified_key_store,
                    mnemonic: None,
                    birthday: birthday.height(chain_type)?,
                    wallet_settings,
                    encryption: None,
                })
            }
            WalletConfig::Uivk {
                uivk,
                birthday,
                wallet_settings,
            } => {
                let mut unified_key_store = BTreeMap::new();
                unified_key_store.insert(
                    zip32::AccountId::ZERO,
                    UnifiedKeyStore::Incoming(Box::new(uivk)),
                );
                Ok(WalletBase {
                    unified_key_store,
                    mnemonic: None,
                    birthday: birthday.height(chain_type)?,
                    wallet_settings,
                    encryption: None,
                })
            }
            WalletConfig::Ovk {
                ovks,
                birthday,
                wallet_settings,
            } => {
                let mut unified_key_store = BTreeMap::new();
                unified_key_store.insert(zip32::AccountId::ZERO, UnifiedKeyStore::Outgoing(ovks));
                Ok(WalletBase {
                    unified_key_store,
                    mnemonic: None,
                    birthday: birthday.height(chain_type)?,
                    wallet_settings,
                    encryption: None,
                })
            }
            WalletConfig::Usk {
                usk,
                birthday,
                wallet_settings,
            } => {
                let mut unified_key_store = BTreeMap::new();
                unified_key_store.insert(
                    zip32::AccountId::ZERO,
                    UnifiedKeyStore::Spend(Box::new(usk)),
                );
                Ok(WalletBase {
                    unified_key_store,
                    mnemonic: None,
                    birthday: birthday.height(chain_type)?,
                    wallet_settings,
                    encryption: None,
                })
            }
        }
    }
}

/// Constructs a http::Uri from a `server` string. If `server` is `None` use the `DEFAULT_INDEXER_URI`.
/// If the provided string is missing the http prefix, a prefix of `http://` will be added.
/// If the provided string is missing a port, a port of `:9067` will be added.
pub fn construct_lightwalletd_uri(server: Option<String>) -> Result<http::Uri, InvalidUri> {
    match server {
        Some(s) => {
            if s.is_empty() {
                return Ok(http::Uri::default());
            } else {
                let mut s = if s.starts_with("http") {
                    s
                } else {
                    "http://".to_string() + &s
                };
                let uri: http::Uri = s.parse()?;
                if uri.port().is_none() {
                    s += ":9067";
                }
                s
            }
        }
        None => DEFAULT_INDEXER_URI.to_string(),
    }
    .parse()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_hides_mnemonic() {
        let mnemonic = Mnemonic::<English>::generate(bip0039::Count::Words24);
        let phrase = mnemonic.phrase().to_string();
        let wallet_config = WalletConfig::MnemonicPhrase {
            mnemonic,
            no_of_accounts: NonZeroU32::MIN,
            birthday: Birthday::Height(1),
            wallet_settings: WalletSettings::default(),
        };

        assert!(!format!("{wallet_config:?}").contains(&phrase));
    }
}
