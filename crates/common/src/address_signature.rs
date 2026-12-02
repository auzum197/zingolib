//! Off-chain signatures that bind a message to an Orchard address.
//!
//! There are two schemes and they prove different claims. A spend-authority signature
//! proves control of the spend authority of the address. A receive-authority signature
//! proves knowledge of its incoming viewing key, which each party the key was shared with
//! also has. A verifier selects the claim it requires before it parses a signature, and
//! must not accept receive authority where it requires spend authority.
//!
//! Both schemes cover the Orchard receiver only. For a unified address a signature says
//! nothing about the other receivers, and an interface that shows a successful
//! verification must say so.
//!
//! The spend-authority circuit has had no independent audit.
//!
//! The signature types have a text encoding through [`std::fmt::Display`] and
//! [`std::str::FromStr`], and a raw encoding through `to_bytes` and `from_bytes`.

use std::sync::LazyLock;

use orchard::{
    address_signature::{CoinType, receive_authority, spend_authority},
    keys::{FullViewingKey, Scope, SpendAuthorizingKey, SpendingKey},
};
use rand::CryptoRng;

use crate::{
    chain::ChainType,
    keys::{UnifiedKeyStore, decode_address},
};

pub use orchard::address_signature::InvalidTextEncoding;
pub use receive_authority::Signature as ReceiveAuthoritySignature;
pub use spend_authority::AddressSignature as SpendAuthoritySignature;

static VERIFYING_KEY: LazyLock<spend_authority::VerifyingKey> =
    LazyLock::new(spend_authority::VerifyingKey::build);

static PROVING_KEY: LazyLock<spend_authority::ProvingKey> =
    LazyLock::new(spend_authority::ProvingKey::build);

/// The signature does not verify for the address, network and message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid address signature")]
pub struct InvalidSignature;

/// Why an encoded address has no Orchard receiver to sign for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ReceiverError {
    /// The text is not an address of the network.
    #[error("not an address of this network")]
    Decoding,
    /// The address has no Orchard receiver.
    #[error("the address has no Orchard receiver")]
    NoOrchardReceiver,
}

/// Why a signature could not be made.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SignError {
    /// The keys have no Orchard viewing key.
    #[error("no Orchard view capability")]
    NoViewCapability,
    /// The keys have no Orchard spending key.
    #[error("no Orchard spend capability")]
    NoSpendCapability,
    /// The address is not derived from the keys, in either scope.
    #[error("the address is not derived from the keys")]
    AddressNotFromKeys,
    /// The prover failed an internal check.
    #[error("proving failed")]
    ProvingFailed,
}

fn coin_type(chain_type: ChainType) -> CoinType {
    match chain_type {
        ChainType::Mainnet => CoinType::MAINNET,
        ChainType::Testnet | ChainType::Regtest(_) => CoinType::TESTNET,
    }
}

/// Returns the Orchard receiver of `encoded`, a unified address of `chain_type`.
pub fn orchard_receiver(
    chain_type: ChainType,
    encoded: &str,
) -> Result<orchard::Address, ReceiverError> {
    match decode_address(&chain_type, encoded).map_err(|_| ReceiverError::Decoding)? {
        zcash_keys::address::Address::Unified(address) => address
            .orchard()
            .copied()
            .ok_or(ReceiverError::NoOrchardReceiver),
        _ => Err(ReceiverError::NoOrchardReceiver),
    }
}

/// Verifies that `signature` binds `message` to `address` on `chain_type`.
///
/// Success proves control of the spend authority of the Orchard receiver. It does not
/// prove ownership of notes or funds.
pub fn verify_spend_authority(
    chain_type: ChainType,
    address: &orchard::Address,
    message: &[u8],
    signature: &SpendAuthoritySignature,
) -> Result<(), InvalidSignature> {
    signature
        .verify(&VERIFYING_KEY, address, coin_type(chain_type), message)
        .map_err(|_| InvalidSignature)
}

/// Verifies that `signature` binds `message` to `address` on `chain_type`.
///
/// Success proves that the signer holds the incoming viewing key of the Orchard
/// receiver. It does not prove control of the address or of funds.
pub fn verify_receive_authority(
    chain_type: ChainType,
    address: &orchard::Address,
    message: &[u8],
    signature: &ReceiveAuthoritySignature,
) -> Result<(), InvalidSignature> {
    signature
        .verify(address, coin_type(chain_type), message)
        .map_err(|_| InvalidSignature)
}

/// The Orchard keys of one account, bound to one of its addresses.
///
/// It holds a copy of the keys, so a wallet lock is not held while a proof is built.
pub struct AddressSigner {
    coin_type: CoinType,
    address: orchard::Address,
    scope: Scope,
    fvk: FullViewingKey,
    sk: Option<SpendingKey>,
}

impl AddressSigner {
    /// Binds `keys` to `address`, which they must derive in the external or the internal
    /// scope.
    pub fn new(
        chain_type: ChainType,
        keys: &UnifiedKeyStore,
        address: orchard::Address,
    ) -> Result<Self, SignError> {
        let fvk = FullViewingKey::try_from(keys).map_err(|_| SignError::NoViewCapability)?;
        let scope = fvk
            .scope_for_address(&address)
            .ok_or(SignError::AddressNotFromKeys)?;

        Ok(AddressSigner {
            coin_type: coin_type(chain_type),
            address,
            scope,
            fvk,
            sk: SpendingKey::try_from(keys).ok(),
        })
    }

    /// The address that signatures are for.
    pub fn address(&self) -> &orchard::Address {
        &self.address
    }

    /// True if the keys can sign with spend authority.
    pub fn has_spend_authority(&self) -> bool {
        self.sk.is_some()
    }

    /// Signs `message` with the incoming viewing key of the address.
    pub fn sign_receive_authority(
        &self,
        message: &[u8],
        rng: impl CryptoRng,
    ) -> Result<ReceiveAuthoritySignature, SignError> {
        ReceiveAuthoritySignature::sign(
            &self.fvk.to_ivk(self.scope),
            &self.address,
            self.coin_type,
            message,
            rng,
        )
        .map_err(|_| SignError::AddressNotFromKeys)
    }

    /// Signs `message` with the spend authorizing key of the address. This builds a
    /// Halo 2 proof, so it is slow and must not run on an async executor thread.
    pub fn sign_spend_authority(
        &self,
        message: &[u8],
        rng: impl CryptoRng,
    ) -> Result<SpendAuthoritySignature, SignError> {
        let sk = self.sk.as_ref().ok_or(SignError::NoSpendCapability)?;
        SpendAuthoritySignature::sign(
            &PROVING_KEY,
            &SpendAuthorizingKey::from(sk),
            &self.fvk,
            &self.address,
            self.coin_type,
            message,
            rng,
        )
        .map_err(|e| match e {
            spend_authority::Error::AddressNotFromKey => SignError::AddressNotFromKeys,
            _ => SignError::ProvingFailed,
        })
    }
}

#[cfg(test)]
mod tests {
    use zip32::{AccountId, Scope};

    use super::*;

    const MESSAGE: &[u8] = b"login 2026-12-02";

    fn spend_keys(seed: u8) -> UnifiedKeyStore {
        UnifiedKeyStore::new_from_seed(ChainType::Mainnet, &[seed; 64], AccountId::ZERO).unwrap()
    }

    fn view_keys(seed: u8) -> UnifiedKeyStore {
        let UnifiedKeyStore::Spend(usk) = spend_keys(seed) else {
            unreachable!()
        };
        UnifiedKeyStore::View(Box::new(usk.to_unified_full_viewing_key()))
    }

    fn address(keys: &UnifiedKeyStore, scope: Scope) -> orchard::Address {
        orchard::keys::FullViewingKey::try_from(keys)
            .unwrap()
            .address_at(0u32, scope)
    }

    #[test]
    fn verifying_key_is_version_1() {
        assert_eq!(
            hex::encode(VERIFYING_KEY.fingerprint()),
            "5f25cce49c55789cde843ebc8389b354a5c185ad84f4c4211929fc828aff4196"
        );
    }

    #[test]
    fn spend_authority() {
        let keys = spend_keys(1);
        for scope in [Scope::External, Scope::Internal] {
            let address = address(&keys, scope);
            let signer = AddressSigner::new(ChainType::Mainnet, &keys, address).unwrap();
            let signature = signer.sign_spend_authority(MESSAGE, rand::rng()).unwrap();

            let verify = |chain_type, address, message| {
                verify_spend_authority(chain_type, address, message, &signature)
            };
            assert_eq!(verify(ChainType::Mainnet, &address, MESSAGE), Ok(()));
            assert_eq!(
                verify(ChainType::Testnet, &address, MESSAGE),
                Err(InvalidSignature)
            );
            assert_eq!(
                verify(ChainType::Mainnet, &address, b"other"),
                Err(InvalidSignature)
            );
            let other = self::address(&spend_keys(2), scope);
            assert_eq!(
                verify(ChainType::Mainnet, &other, MESSAGE),
                Err(InvalidSignature)
            );

            let text = signature.to_string();
            let parsed: SpendAuthoritySignature = text.parse().unwrap();
            assert_eq!(
                verify_spend_authority(ChainType::Mainnet, &address, MESSAGE, &parsed),
                Ok(())
            );
            assert!(text.parse::<ReceiveAuthoritySignature>().is_err());
        }
    }

    #[test]
    fn receive_authority() {
        for keys in [spend_keys(1), view_keys(1)] {
            let address = address(&keys, Scope::External);
            let signer = AddressSigner::new(ChainType::Mainnet, &keys, address).unwrap();
            let signature = signer.sign_receive_authority(MESSAGE, rand::rng()).unwrap();

            let verify = |chain_type, address, message| {
                verify_receive_authority(chain_type, address, message, &signature)
            };
            assert_eq!(verify(ChainType::Mainnet, &address, MESSAGE), Ok(()));
            assert_eq!(
                verify(ChainType::Testnet, &address, MESSAGE),
                Err(InvalidSignature)
            );
            assert_eq!(
                verify(ChainType::Mainnet, &address, b"other"),
                Err(InvalidSignature)
            );

            let text = signature.to_string();
            assert_eq!(text.parse::<ReceiveAuthoritySignature>(), Ok(signature));
            assert!(text.parse::<SpendAuthoritySignature>().is_err());
        }
    }

    #[test]
    fn view_keys_cannot_sign_with_spend_authority() {
        let keys = view_keys(1);
        let signer =
            AddressSigner::new(ChainType::Mainnet, &keys, address(&keys, Scope::External)).unwrap();
        assert!(!signer.has_spend_authority());
        assert_eq!(
            signer.sign_spend_authority(MESSAGE, rand::rng()).err(),
            Some(SignError::NoSpendCapability)
        );
    }

    #[test]
    fn signer_rejects_keys_that_do_not_derive_the_address() {
        let address = address(&spend_keys(2), Scope::External);
        assert_eq!(
            AddressSigner::new(ChainType::Mainnet, &spend_keys(1), address).err(),
            Some(SignError::AddressNotFromKeys)
        );
        assert_eq!(
            AddressSigner::new(ChainType::Mainnet, &UnifiedKeyStore::Empty, address).err(),
            Some(SignError::NoViewCapability)
        );
    }

    #[test]
    fn orchard_receiver_of_encoded_address() {
        let keys = spend_keys(1);
        let unified = keys
            .generate_unified_address(0, crate::keys::ReceiverSelection::orchard_only())
            .unwrap();
        let encoded = unified.encode(&ChainType::Mainnet);
        assert_eq!(
            orchard_receiver(ChainType::Mainnet, &encoded),
            Ok(*unified.orchard().unwrap())
        );
        assert_eq!(
            orchard_receiver(ChainType::Testnet, &encoded),
            Err(ReceiverError::Decoding)
        );
    }
}
