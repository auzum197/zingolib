//! Copied and modified from LRZ due to thread safety limitations and missing OVK

use std::collections::HashMap;

use incrementalmerkletree::Position;
use orchard::{
    keys::{FullViewingKey, IncomingViewingKey},
    note_encryption::{IronwoodDomain, OrchardDomain},
};
use sapling_crypto::{
    self as sapling, NullifierDerivingKey,
    note_encryption::{PreparedIncomingViewingKey, SaplingDomain},
};
use zcash_keys::keys::{OutgoingViewingKey, UnifiedFullViewingKey, UnifiedIncomingViewingKey};
use zcash_note_encryption::Domain;
use zip32::Scope;

pub mod transparent;

use crate::engine::KeyIdOps as _;

pub(crate) use ekdromos_common::engine::encode_orchard_receiver;
pub use ekdromos_common::keys::{AddressIndex, KeyId, decode_address, decode_unified_address};

/// A key that can be used to perform trial decryption and nullifier
/// computation for a `CompactSaplingOutput` or `CompactOrchardAction`.
pub trait ScanningKeyOps<D: Domain, Nf> {
    /// Prepare the key for use in batch trial decryption.
    fn prepare(&self) -> D::IncomingViewingKey;

    /// Returns the account identifier for this key. An account identifier corresponds
    /// to at most a single unified spending key's worth of spend authority, such that
    /// both received notes and change spendable by that spending authority will be
    /// interpreted as belonging to that account.
    fn account_id(&self) -> &zip32::AccountId;

    /// Returns the [`zip32::Scope`] for which this key was derived, if known.
    fn key_scope(&self) -> Option<Scope>;

    /// Produces the nullifier for the specified note and witness, if possible.
    ///
    /// IVK-based implementations of this trait cannot successfully derive
    /// nullifiers, in which this function will always return `None`.
    fn nf(&self, note: &D::Note, note_position: Position) -> Option<Nf>;
}
impl<D: Domain, Nf, K: ScanningKeyOps<D, Nf>> ScanningKeyOps<D, Nf> for &K {
    fn prepare(&self) -> D::IncomingViewingKey {
        (*self).prepare()
    }

    fn account_id(&self) -> &zip32::AccountId {
        (*self).account_id()
    }

    fn key_scope(&self) -> Option<Scope> {
        (*self).key_scope()
    }

    fn nf(&self, note: &D::Note, note_position: Position) -> Option<Nf> {
        (*self).nf(note, note_position)
    }
}

#[derive(Debug, Clone)]
pub enum ViewingKey {
    Full(UnifiedFullViewingKey),
    Incoming(UnifiedIncomingViewingKey),
    Outgoing(OutgoingKeys),
}

#[derive(Debug, Clone)]
pub struct OutgoingKeys {
    pub external: Vec<OutgoingViewingKey>,
    pub internal: Vec<OutgoingViewingKey>,
}

impl ViewingKey {
    pub(crate) fn orchard_fvk(&self) -> Option<&FullViewingKey> {
        match self {
            Self::Full(ufvk) => ufvk.orchard(),
            Self::Incoming(_) | Self::Outgoing(_) => None,
        }
    }

    pub(crate) fn orchard_external_ivk(&self) -> Option<IncomingViewingKey> {
        match self {
            Self::Full(ufvk) => ufvk.orchard().map(|fvk| fvk.to_ivk(Scope::External)),
            Self::Incoming(uivk) => uivk.orchard().clone(),
            Self::Outgoing(_) => None,
        }
    }

    pub(crate) fn sapling_external_ivk(&self) -> Option<sapling::zip32::IncomingViewingKey> {
        match self {
            Self::Full(ufvk) => ufvk.sapling().map(|dfvk| dfvk.to_external_ivk()),
            Self::Incoming(uivk) => uivk.sapling().clone(),
            Self::Outgoing(_) => None,
        }
    }
}

pub(crate) struct ScanningKey<Ivk, Nk> {
    key_id: KeyId,
    ivk: Ivk,
    nk: Option<Nk>,
}

impl ScanningKeyOps<SaplingDomain, sapling::Nullifier>
    for ScanningKey<PreparedIncomingViewingKey, NullifierDerivingKey>
{
    fn prepare(&self) -> PreparedIncomingViewingKey {
        self.ivk.clone()
    }

    fn nf(&self, note: &sapling::Note, position: Position) -> Option<sapling::Nullifier> {
        self.nk.as_ref().map(|key| note.nf(key, position.into()))
    }

    fn account_id(&self) -> &zip32::AccountId {
        &self.key_id.account_id
    }

    fn key_scope(&self) -> Option<Scope> {
        Some(self.key_id.scope)
    }
}

impl ScanningKeyOps<OrchardDomain, orchard::note::Nullifier>
    for ScanningKey<IncomingViewingKey, FullViewingKey>
{
    fn prepare(&self) -> orchard::keys::PreparedIncomingViewingKey {
        orchard::keys::PreparedIncomingViewingKey::new(&self.ivk)
    }

    fn nf(
        &self,
        note: &orchard::note::Note,
        _position: Position,
    ) -> Option<orchard::note::Nullifier> {
        self.nk.as_ref().map(|key| note.nullifier(key))
    }

    fn account_id(&self) -> &zip32::AccountId {
        &self.key_id.account_id
    }

    fn key_scope(&self) -> Option<Scope> {
        Some(self.key_id.scope)
    }
}

impl ScanningKeyOps<IronwoodDomain, orchard::note::Nullifier>
    for ScanningKey<IncomingViewingKey, FullViewingKey>
{
    fn prepare(&self) -> orchard::keys::PreparedIncomingViewingKey {
        orchard::keys::PreparedIncomingViewingKey::new(&self.ivk)
    }

    fn nf(
        &self,
        note: &orchard::note::Note,
        _position: Position,
    ) -> Option<orchard::note::Nullifier> {
        self.nk.as_ref().map(|key| note.nullifier(key))
    }

    fn account_id(&self) -> &zip32::AccountId {
        &self.key_id.account_id
    }

    fn key_scope(&self) -> Option<Scope> {
        Some(self.key_id.scope)
    }
}

/// A set of keys to be used in scanning for decryptable transaction outputs.
pub(crate) struct ScanningKeys {
    pub(crate) sapling:
        HashMap<KeyId, ScanningKey<PreparedIncomingViewingKey, NullifierDerivingKey>>,
    pub(crate) orchard: HashMap<KeyId, ScanningKey<IncomingViewingKey, FullViewingKey>>,
    /// Ironwood scans with the same key material as Orchard, held separately
    /// so the ironwood batch runner has its own key set.
    pub(crate) ironwood: HashMap<KeyId, ScanningKey<IncomingViewingKey, FullViewingKey>>,
}

impl ScanningKeys {
    /// Constructs a [`ScanningKeys`] from an iterator of [`ViewingKey`]s,
    /// along with the account identifiers corresponding to those keys.
    pub(crate) fn from_viewing_keys(
        viewing_keys: impl IntoIterator<Item = (zip32::AccountId, ViewingKey)>,
    ) -> Self {
        #![allow(clippy::type_complexity)]

        let mut sapling: HashMap<
            KeyId,
            ScanningKey<PreparedIncomingViewingKey, NullifierDerivingKey>,
        > = HashMap::new();
        let mut orchard: HashMap<KeyId, ScanningKey<IncomingViewingKey, FullViewingKey>> =
            HashMap::new();
        let mut ironwood: HashMap<KeyId, ScanningKey<IncomingViewingKey, FullViewingKey>> =
            HashMap::new();

        for (account_id, viewing_key) in viewing_keys {
            match viewing_key {
                ViewingKey::Full(ufvk) => {
                    if let Some(dfvk) = ufvk.sapling() {
                        for scope in [Scope::External, Scope::Internal] {
                            let key_id = KeyId::from_parts(account_id, scope);
                            sapling.insert(
                                key_id,
                                ScanningKey {
                                    key_id,
                                    ivk: PreparedIncomingViewingKey::new(&dfvk.to_ivk(scope)),
                                    nk: Some(dfvk.to_nk(scope)),
                                },
                            );
                        }
                    }

                    if let Some(fvk) = ufvk.orchard() {
                        for scope in [Scope::External, Scope::Internal] {
                            let key_id = KeyId::from_parts(account_id, scope);
                            orchard.insert(
                                key_id,
                                ScanningKey {
                                    key_id,
                                    ivk: fvk.to_ivk(scope),
                                    nk: Some(fvk.clone()),
                                },
                            );
                            ironwood.insert(
                                key_id,
                                ScanningKey {
                                    key_id,
                                    ivk: fvk.to_ivk(scope),
                                    nk: Some(fvk.clone()),
                                },
                            );
                        }
                    }
                }
                ViewingKey::Incoming(uivk) => {
                    let key_id = KeyId::from_parts(account_id, Scope::External);
                    if let Some(ivk) = uivk.sapling() {
                        sapling.insert(
                            key_id,
                            ScanningKey {
                                key_id,
                                ivk: ivk.prepare(),
                                nk: None,
                            },
                        );
                    }

                    if let Some(ivk) = uivk.orchard() {
                        orchard.insert(
                            key_id,
                            ScanningKey {
                                key_id,
                                ivk: ivk.clone(),
                                nk: None,
                            },
                        );
                        ironwood.insert(
                            key_id,
                            ScanningKey {
                                key_id,
                                ivk: ivk.clone(),
                                nk: None,
                            },
                        );
                    }
                }
                ViewingKey::Outgoing(_) => todo!(),
            }
        }

        Self {
            sapling,
            orchard,
            ironwood,
        }
    }
}
