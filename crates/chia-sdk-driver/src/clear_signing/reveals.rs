use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
};

use chia_protocol::{Bytes32, Coin, CoinSpend};
use chia_puzzle_types::singleton::SingletonArgs;
use chia_sdk_types::{announcement_id, tree_hash_ptr};
use clvm_traits::{FromClvm, ToClvm, match_quote};
use clvm_utils::{ToTreeHash, TreeHash};
use clvmr::{Allocator, NodePtr};
use indexmap::{IndexMap, IndexSet};

#[cfg(feature = "chip-0052")]
use crate::PartialOfferInfo;
use crate::{
    AssetInfo, BagAsset, ClawbackV2, ClearSigningLimits, CostBudget, DriverError,
    P2ConditionsOrSingleton, P2ConditionsOrSingletonVersion, Puzzle, RequestedPayments, STEP_COST,
    SecureTheBag, SettlementReveal, Spend, VAULT_AMOUNT, VaultVersion,
};

/// The current custody hash and coin of the vault being signed for, which are revealed with
/// [`Reveals::reveal_signing_vault`].
///
/// These are untrusted until they're checked by [`parse_vault_transaction`](crate::parse_vault_transaction), which
/// returns them as a [`SigningVault`](crate::SigningVault).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RevealedSigningVault {
    /// The vault's current custody hash (the singleton's inner puzzle hash).
    pub custody_hash: Bytes32,
    /// The vault's current coin, if it's known.
    pub coin: Option<Coin>,
}

/// A p2 puzzle that can't be identified from its puzzle hash alone, revealed so that it can be parsed.
#[derive(Debug, Clone, Copy)]
pub enum RevealedP2Puzzle {
    /// A clawback, revealed with [`Reveals::reveal_clawback`].
    Clawback(ClawbackV2),
    /// A p2 conditions or singleton puzzle, revealed with [`Reveals::reveal_p2_conditions_or_singleton`] or
    /// [`Reveals::reveal_p2_conditions_or_singleton_fixed_path`].
    P2ConditionsOrSingleton {
        /// The puzzle.
        p2: P2ConditionsOrSingleton,
        /// The version of the fixed path, if it was revealed with
        /// [`Reveals::reveal_p2_conditions_or_singleton_fixed_path`]. Otherwise, only the fixed path's hash is known.
        fixed_path_version: Option<P2ConditionsOrSingletonVersion>,
    },
    /// The p2 puzzle of a partial offer coin, revealed with [`Reveals::reveal_partial_offer`].
    #[cfg(feature = "chip-0052")]
    PartialOffer(PartialOfferInfo),
}

/// A revealed coin spend, whose puzzle has been checked to match the coin's puzzle hash.
#[derive(Debug, Clone, Copy)]
pub struct RevealedCoinSpend {
    /// The coin being spent.
    pub coin: Coin,
    /// The puzzle reveal.
    pub puzzle: Puzzle,
    /// The solution.
    pub solution: NodePtr,
}

/// The recovery path that a controlled vault's delegated spend is authorized through, if it isn't authorized through
/// its custody path. The controlling vault signs the delegated puzzle hash wrapped in the recovery path's delegated
/// puzzle wrappers, as calculated by [`vault_recovery_delegated_puzzle_hash`](crate::vault_recovery_delegated_puzzle_hash).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlledVaultRecovery {
    /// The hash of the left side of the controlled vault's 1-of-2 custody, which recovery must keep.
    pub left_side_subtree_hash: Bytes32,
    /// The timelock that the recovery path requires the right side of the new custody to be restricted by, which
    /// delays completing the recovery.
    pub recovery_timelock: u64,
    /// The version of the controlled vault's puzzle, which determines the recovery path's restrictions.
    pub version: VaultVersion,
}

impl ControlledVaultRecovery {
    /// Creates the recovery path details.
    pub fn new(
        left_side_subtree_hash: Bytes32,
        recovery_timelock: u64,
        version: VaultVersion,
    ) -> Self {
        Self {
            left_side_subtree_hash,
            recovery_timelock,
            version,
        }
    }
}

/// The spend of a vault whose custody includes another vault (as a singleton member), which is authorized by a message
/// from the vault that controls it.
#[derive(Debug, Clone, Copy)]
pub struct RevealedControlledVault {
    /// The controlled vault's coin, which is sent the message. If the message is sent to its puzzle hash, which is the
    /// case for a fast-forwardable singleton member, the spend can be fast-forwarded onto a newer coin of the vault.
    pub coin: Coin,
    /// The controlled vault's launcher id.
    pub launcher_id: Bytes32,
    /// The controlled vault's current custody hash, which the coin's puzzle hash commits to.
    pub custody_hash: Bytes32,
    /// The delegated spend of the controlled vault, whose delegated puzzle hash is the content of the message.
    pub delegated_spend: Spend,
    /// Set if the delegated spend is authorized through the controlled vault's recovery path.
    pub recovery: Option<ControlledVaultRecovery>,
}

/// Information about a transaction that is revealed to [`parse_vault_transaction`](crate::parse_vault_transaction).
///
/// This typically comes from whoever built the transaction, so it isn't trusted. Coin spends are only accepted
/// if their puzzle matches the coin's puzzle hash, and revealed p2 puzzles and bags are looked up by their tree hash,
/// so they can only be used for coins whose puzzle hash they actually match. Controlled vaults are checked against
/// their coin's puzzle hash. Revealing too little makes parsing fail or leaves things out of the summary, but can't
/// make it report something false.
///
/// The exception is [`reveal_signing_vault`](Self::reveal_signing_vault), whose custody hash and coin can't be checked
/// against anything but the launcher id. They're only guaranteed if the message that's signed is calculated from the
/// returned [`SigningVault`](crate::SigningVault).
///
/// By default, vault nonce 0 is revealed, so the vault's first p2 puzzle hash is known.
///
/// The [`ClearSigningLimits`] bound how much can be revealed, and how much work parsing can do. They're the defaults
/// unless the reveals are created with [`with_limits`](Self::with_limits) or
/// [`from_coin_spends_with_limits`](Self::from_coin_spends_with_limits). The cost budget is kept here, so that every
/// puzzle run while parsing draws from the same one.
#[derive(Debug, Clone)]
pub struct Reveals {
    coin_spends: IndexMap<Bytes32, RevealedCoinSpend>,
    #[cfg(feature = "clear-signing-core")]
    solutions: HashMap<Bytes32, chia_protocol::Program>,
    p2_puzzles: HashMap<TreeHash, RevealedP2Puzzle>,
    bags: HashMap<(Bytes32, BagAsset), Arc<SecureTheBag>>,
    #[cfg(feature = "wallet-clear-signing")]
    pub(super) option_backings: HashMap<Bytes32, crate::OptionBacking>,
    requested_payments: RequestedPayments,
    pub(super) metadata_singleton_announcements: IndexSet<Bytes32>,
    asset_info: AssetInfo,
    nft_owners: HashMap<Bytes32, IndexSet<Option<Bytes32>>>,
    vault_nonces: BTreeSet<usize>,
    controlled_vaults: IndexMap<Bytes32, RevealedControlledVault>,
    controlled_vault_puzzle_hashes: HashMap<Bytes32, IndexSet<Bytes32>>,
    signing_vault: Option<RevealedSigningVault>,
    limits: ClearSigningLimits,
    reveal_count: usize,
    reveal_bytes: usize,
    budget: CostBudget,
}

impl Default for Reveals {
    fn default() -> Self {
        Self::with_limits(ClearSigningLimits::default())
    }
}

impl Reveals {
    /// Creates empty reveals with the given limits. Vault nonce 0 is revealed, like with [`Reveals::default`].
    pub fn with_limits(limits: ClearSigningLimits) -> Self {
        let mut vault_nonces = BTreeSet::new();

        vault_nonces.insert(0);

        Self {
            coin_spends: IndexMap::new(),
            #[cfg(feature = "clear-signing-core")]
            solutions: HashMap::new(),
            p2_puzzles: HashMap::new(),
            bags: HashMap::new(),
            #[cfg(feature = "wallet-clear-signing")]
            option_backings: HashMap::new(),
            requested_payments: RequestedPayments::default(),
            metadata_singleton_announcements: IndexSet::new(),
            asset_info: AssetInfo::default(),
            nft_owners: HashMap::new(),
            vault_nonces,
            controlled_vaults: IndexMap::new(),
            controlled_vault_puzzle_hashes: HashMap::new(),
            signing_vault: None,
            limits,
            reveal_count: 0,
            reveal_bytes: 0,
            budget: CostBudget::new(limits.max_cost),
        }
    }

    /// Reveals every coin spend with [`Reveals::reveal_coin_spend`], for example the coin spends of a spend
    /// bundle.
    pub fn from_coin_spends(
        allocator: &mut Allocator,
        coin_spends: &[CoinSpend],
    ) -> Result<Self, DriverError> {
        Self::from_coin_spends_with_limits(allocator, coin_spends, ClearSigningLimits::default())
    }

    /// Reveals every coin spend like [`from_coin_spends`](Self::from_coin_spends), with the given limits rather than
    /// the defaults.
    pub fn from_coin_spends_with_limits(
        allocator: &mut Allocator,
        coin_spends: &[CoinSpend],
        limits: ClearSigningLimits,
    ) -> Result<Self, DriverError> {
        let mut reveals = Self::with_limits(limits);

        for coin_spend in coin_spends {
            reveals.reveal_coin_spend(allocator, coin_spend)?;
        }

        Ok(reveals)
    }

    /// Reveals a coin spend, or returns [`DriverError::WrongPuzzleHash`] if its puzzle doesn't match the coin.
    ///
    /// All coins that are sent messages from the vault being signed for in the transaction, or from a vault that it
    /// controls, must be revealed. That includes controlled vaults, which must also be revealed with
    /// [`reveal_controlled_vault`](Self::reveal_controlled_vault). The coin spend is used to determine both the
    /// conditions that the spends output, and the type of asset being sent.
    ///
    /// In some cases, it's insufficient to only reveal the coin spend. For example, if it's a clawback coin,
    /// you must reveal the clawback itself as well. Otherwise, there's no way to verify if the coin won't
    /// consume the message while doing something other than the delegated puzzle's conditions you expect.
    ///
    /// This also records requested payments (i.e., coin spends with a parent coin id of 32 zeros), which are
    /// used to determine what would be paid to us if the announcement from the settlement puzzle were to be
    /// asserted. Note that requested payments are ignored if they aren't asserted. These must be settlement
    /// payments of XCH, a CAT, an NFT, an option contract, or a metadata singleton, or [`DriverError::UnsupportedRequestedAsset`] is
    /// returned.
    ///
    /// Returns [`DriverError::TooManyReveals`] or [`DriverError::RevealsTooLarge`] if revealing the coin spend would
    /// go over the [`ClearSigningLimits`], before it's deserialized.
    pub fn reveal_coin_spend(
        &mut self,
        allocator: &mut Allocator,
        coin_spend: &CoinSpend,
    ) -> Result<(), DriverError> {
        let size = coin_spend
            .puzzle_reveal
            .len()
            .saturating_add(coin_spend.solution.len());

        let reveal_bytes = self.reveal_bytes.saturating_add(size);

        if reveal_bytes > self.limits.max_reveal_bytes {
            return Err(DriverError::RevealsTooLarge);
        }

        self.count_reveal()?;
        self.reveal_bytes = reveal_bytes;

        let puzzle = coin_spend.puzzle_reveal.to_clvm(allocator)?;
        let puzzle = Puzzle::parse(allocator, puzzle);
        let solution = coin_spend.solution.to_clvm(allocator)?;

        // If the coin spend's puzzle doesn't match the coin's puzzle hash, we should return an error.
        // This prevents spoofing what will happen as a result of the coin spend being included in the transaction.
        if coin_spend.coin.puzzle_hash != puzzle.curried_puzzle_hash().into() {
            return Err(DriverError::WrongPuzzleHash);
        }

        if coin_spend.coin.parent_coin_info == Bytes32::default() {
            self.record_settlement_payment(allocator, puzzle, solution)?;
        } else {
            // Do not let reveal order choose between two solutions for the same coin.
            // Retain the bounded wire encoding to avoid walking a shared CLVM tree.
            #[cfg(feature = "clear-signing-core")]
            {
                let previous = self
                    .solutions
                    .entry(coin_spend.coin.coin_id())
                    .or_insert_with(|| coin_spend.solution.clone());
                if *previous != coin_spend.solution {
                    return Err(DriverError::Custom(
                        "conflicting solutions for the same coin".into(),
                    ));
                }
            }
            self.coin_spends.insert(
                coin_spend.coin.coin_id(),
                RevealedCoinSpend {
                    coin: coin_spend.coin,
                    puzzle,
                    solution,
                },
            );
        }

        Ok(())
    }

    /// Reveals settlement payment spends, which are used to determine what would be paid to us if
    /// the announcement from the settlement puzzle were to be asserted. Note that requested payments
    /// are ignored if they aren't asserted.
    ///
    /// The current owner of a requested NFT is recorded too, since the settlement coin's puzzle hash (and therefore
    /// the announcement of its payments) commits to it.
    ///
    /// This counts as a reveal towards [`ClearSigningLimits::max_reveals`], and walking the solution is charged to the
    /// cost budget, since it may stand for a much larger tree.
    pub fn reveal_settlement_payment(
        &mut self,
        allocator: &mut Allocator,
        outer_puzzle: Puzzle,
        inner_settlement_solution: NodePtr,
    ) -> Result<(), DriverError> {
        self.count_reveal()?;
        self.budget
            .charge_tree(allocator, inner_settlement_solution)?;
        self.record_settlement_payment(allocator, outer_puzzle, inner_settlement_solution)
    }

    /// Records the payments of a settlement spend, whose solution comes from a coin spend that was deserialized from
    /// bytes, so it doesn't need to be counted or charged again.
    pub(crate) fn record_settlement_payment(
        &mut self,
        allocator: &mut Allocator,
        outer_puzzle: Puzzle,
        inner_settlement_solution: NodePtr,
    ) -> Result<(), DriverError> {
        match self.requested_payments.parse_settlement(
            allocator,
            &mut self.asset_info,
            outer_puzzle,
            inner_settlement_solution,
        )? {
            SettlementReveal::Nft(launcher_id, current_owner) => {
                self.nft_owners
                    .entry(launcher_id)
                    .or_default()
                    .insert(current_owner);
            }
            SettlementReveal::MetadataSingleton => {
                self.record_metadata_singleton_announcements(
                    allocator,
                    outer_puzzle.curried_puzzle_hash().into(),
                    inner_settlement_solution,
                )?;
            }
            SettlementReveal::Other => {}
        }

        Ok(())
    }

    // Settlement commits to the entire notarized payment, including trailing
    // arguments that aren't preserved by the typed payment decoder.
    pub(super) fn record_metadata_singleton_announcements(
        &mut self,
        allocator: &Allocator,
        puzzle_hash: Bytes32,
        solution: NodePtr,
    ) -> Result<(), DriverError> {
        for raw in Vec::<NodePtr>::from_clvm(allocator, solution)? {
            self.metadata_singleton_announcements
                .insert(announcement_id(puzzle_hash, tree_hash_ptr(allocator, raw)));
        }
        Ok(())
    }

    /// Reveals a clawback, so that we can look it up by p2 puzzle hash.
    pub fn reveal_clawback(&mut self, clawback: ClawbackV2) {
        self.p2_puzzles
            .insert(clawback.tree_hash(), RevealedP2Puzzle::Clawback(clawback));
    }

    /// Reveals a p2 conditions or singleton puzzle, so that we can look it up by p2 puzzle hash.
    ///
    /// Only the hash of its fixed path is known this way, which could be any puzzle. A spend of the coin's singleton
    /// path then isn't bound to the vault's message, since the fixed path could receive the same message while
    /// outputting other conditions. Reveal the fixed path with
    /// [`reveal_p2_conditions_or_singleton_fixed_path`](Self::reveal_p2_conditions_or_singleton_fixed_path) instead
    /// when its conditions hash is known. A fixed path that was already revealed stays revealed.
    pub fn reveal_p2_conditions_or_singleton(&mut self, p2: P2ConditionsOrSingleton) {
        self.p2_puzzles.entry(p2.tree_hash()).or_insert(
            RevealedP2Puzzle::P2ConditionsOrSingleton {
                p2,
                fixed_path_version: None,
            },
        );
    }

    /// Reveals a p2 conditions or singleton puzzle along with the tree hash of the conditions that its fixed path
    /// outputs (the list itself, not quoted), from which the fixed path's [`P2ConditionsOrSingletonVersion`] is found.
    /// Returns [`DriverError::WrongP2ConditionsOrSingletonFixedPath`] if the fixed path doesn't output them in either
    /// version.
    ///
    /// The conditions are quoted here rather than taking a quoted conditions hash, since a
    /// [`FixedPuzzleMember`](chia_sdk_types::puzzles::FixedPuzzleMember) only fixes the hash of its delegated puzzle.
    /// If that puzzle weren't known to be a quote, it could output whatever its solution says.
    ///
    /// A spend of the coin's singleton path is only bound to the vault's message if the fixed path is the
    /// [`FixedPuzzleMember`](P2ConditionsOrSingletonVersion::FixedPuzzleMember) version. That fixed path can only output
    /// its quoted conditions, which can't receive the message, since the message commits to the coin id and therefore to
    /// the fixed path. A [`Legacy`](P2ConditionsOrSingletonVersion::Legacy) fixed path also runs a delegated puzzle that
    /// anyone can choose, so it can receive the message while outputting other conditions.
    pub fn reveal_p2_conditions_or_singleton_fixed_path(
        &mut self,
        p2: P2ConditionsOrSingleton,
        conditions_hash: Bytes32,
    ) -> Result<(), DriverError> {
        let version = p2
            .match_conditions_hash(conditions_hash.into())
            .ok_or(DriverError::WrongP2ConditionsOrSingletonFixedPath)?;

        self.p2_puzzles.insert(
            p2.tree_hash(),
            RevealedP2Puzzle::P2ConditionsOrSingleton {
                p2,
                fixed_path_version: Some(version),
            },
        );

        Ok(())
    }

    /// Reveals the terms of a partial offer, so that a coin with its p2 puzzle hash can be recognized as one.
    ///
    /// The p2 puzzle hash commits to every term, so the terms are only used for coins whose p2 puzzle hash they
    /// produce. A coin with the p2 puzzle hash must also have the full puzzle hash that the terms produce for the
    /// offered asset (including its CAT and revocation layers), or parsing the transaction returns
    /// [`DriverError::WrongPartialOfferPuzzleHash`] when the coin is linked to the vault.
    ///
    /// Once revealed, a coin that a verified spend creates with the p2 puzzle hash is reported as
    /// [`TransferType::PartialOffer`](crate::TransferType::PartialOffer), and a spend of a partial offer coin with its
    /// maker path is parsed as the maker's custody (see
    /// [`VerifiedSpend::partial_offer`](crate::VerifiedSpend::partial_offer)).
    #[cfg(feature = "chip-0052")]
    pub fn reveal_partial_offer(&mut self, info: PartialOfferInfo) {
        self.p2_puzzles.insert(
            info.p2_puzzle_hash().into(),
            RevealedP2Puzzle::PartialOffer(info),
        );
    }

    /// Reveals a Secure the Bag, so that a coin created with its root hash and total amount is shown as the bag's
    /// payments rather than as a payment to an unknown puzzle hash.
    ///
    /// The bag is looked up by the p2 puzzle hash that the created coin's parent outputs (the puzzle hash inside of
    /// the CAT layer for CATs), along with the asset of the coin, so a bag revealed for one asset doesn't match a
    /// coin of another. A bag whose root is a payment rather than a node isn't bagged, so it's ignored and the
    /// payment is shown on its own.
    pub fn reveal_bag(&mut self, bag: impl Into<Arc<SecureTheBag>>) {
        let bag = bag.into();

        if bag.node(bag.root_hash()).is_none() {
            return;
        }

        self.bags.insert((bag.root_hash(), bag.asset()), bag);
    }

    /// Adds a vault nonce to the set of vault nonces to derive p2 puzzle hashes for. They're the nonces of the vault
    /// whose transaction is parsed, which is the vault at the end of the
    /// [`authorization_path`](crate::VaultTransaction::authorization_path) if the vault being signed for authorizes the
    /// spend of a controlled vault.
    pub fn reveal_vault_nonce(&mut self, nonce: usize) {
        self.vault_nonces.insert(nonce);
    }

    /// Reveals the current custody hash of the vault being signed for, and optionally its coin. They're checked against
    /// the vault's launcher id when the transaction is parsed, and returned in
    /// [`VaultTransaction::signing_vault`](crate::VaultTransaction::signing_vault).
    ///
    /// Clear signing can't look them up, so they're only verified by the signature: a key member signs the delegated
    /// puzzle hash with the vault's puzzle hash ([`calculate_vault_puzzle_message`](crate::calculate_vault_puzzle_message))
    /// or coin id ([`calculate_vault_coin_message`](crate::calculate_vault_coin_message)), which commit to the custody
    /// hash. So the message that's signed must be calculated from the returned
    /// [`SigningVault`](crate::SigningVault), rather than from anything else in the request. Then if the custody hash or
    /// coin is wrong, the signature can't be used to spend the vault.
    ///
    /// With the custody hash, the vault being signed for must be recreated with it if it authorizes the spend of a
    /// controlled vault, or signs messages. With the coin, its amount is also checked to be [`VAULT_AMOUNT`].
    pub fn reveal_signing_vault(&mut self, custody_hash: Bytes32, coin: Option<Coin>) {
        self.signing_vault = Some(RevealedSigningVault { custody_hash, coin });
    }

    /// Reveals the spend of a vault that's controlled by another vault in the transaction, which must be revealed if
    /// the vault being signed for (or another controlled vault) sends it a message. The controlled vault is then added
    /// to the [`authorization_path`](crate::VaultTransaction::authorization_path). Its coin spend must also be revealed with
    /// [`reveal_coin_spend`](Self::reveal_coin_spend), so that its puzzle can be checked to be a vault.
    ///
    /// The coin's puzzle hash must be the singleton puzzle hash for the launcher id and custody hash. Since the coin
    /// id commits to it, and the transaction can only be valid if the coin exists, the custody hash is the vault's
    /// current one without looking it up. Whether the custody is controlled by the vault that sends it the message
    /// isn't checked, so see [`VaultTransaction::authorization_path`](crate::VaultTransaction::authorization_path).
    ///
    /// If the controlled vault's singleton member is fast-forwardable, its message is sent to the puzzle hash rather
    /// than the coin id, so the spend can be fast-forwarded onto a newer coin of the vault. The custody hash is still
    /// the vault's in that case, since the coin must have the same puzzle hash. The coin's amount must be
    /// [`VAULT_AMOUNT`], like every vault's.
    ///
    /// This counts as a reveal towards [`ClearSigningLimits::max_reveals`], and walking its delegated puzzle is charged
    /// to the cost budget when the transaction is parsed.
    pub fn reveal_controlled_vault(
        &mut self,
        controlled_vault: RevealedControlledVault,
    ) -> Result<(), DriverError> {
        let puzzle_hash: Bytes32 = SingletonArgs::curry_tree_hash(
            controlled_vault.launcher_id,
            controlled_vault.custody_hash.into(),
        )
        .into();

        if controlled_vault.coin.puzzle_hash != puzzle_hash {
            return Err(DriverError::WrongControlledVaultPuzzleHash);
        }

        if controlled_vault.coin.amount != VAULT_AMOUNT {
            return Err(DriverError::InvalidVaultAmount);
        }

        self.count_reveal()?;

        let coin_id = controlled_vault.coin.coin_id();

        self.controlled_vault_puzzle_hashes
            .entry(controlled_vault.coin.puzzle_hash)
            .or_default()
            .insert(coin_id);
        self.controlled_vaults.insert(coin_id, controlled_vault);

        Ok(())
    }

    /// The limits on what can be revealed, and on how much work parsing can do.
    pub fn limits(&self) -> ClearSigningLimits {
        self.limits
    }

    #[cfg(feature = "wallet-clear-signing")]
    pub(super) fn has_revealed_spends(&self) -> bool {
        self.reveal_count != 0
    }

    /// The cost budget that every puzzle run while parsing draws from.
    pub(crate) fn budget_mut(&mut self) -> &mut CostBudget {
        &mut self.budget
    }

    /// Charges the budget for walking the delegated puzzle of the vault being signed for, and of every revealed
    /// controlled vault. They don't come from bytes, so they can share nodes and stand for much larger trees. Their
    /// solutions are never hashed or parsed, so they aren't walked.
    pub(crate) fn charge_delegated_puzzles(
        &mut self,
        allocator: &Allocator,
        delegated_puzzle: NodePtr,
    ) -> Result<(), DriverError> {
        let delegated_puzzles = std::iter::once(delegated_puzzle).chain(
            self.controlled_vaults
                .values()
                .map(|controlled_vault| controlled_vault.delegated_spend.puzzle),
        );

        for delegated_puzzle in delegated_puzzles {
            self.budget.charge_tree(allocator, delegated_puzzle)?;

            // The conditions of a delegated puzzle are parsed as well, once the tree is known not to be too large.
            if let Ok((_, conditions)) =
                <match_quote!(NodePtr)>::from_clvm(allocator, delegated_puzzle)
            {
                self.budget.charge_conditions(allocator, conditions)?;
            }
        }

        Ok(())
    }

    /// Takes the budget out of the reveals, so that it can be charged while they're borrowed. It must be put back with
    /// [`Reveals::restore_budget`]; until then, the reveals have no budget left.
    pub(crate) fn take_budget(&mut self) -> CostBudget {
        std::mem::replace(&mut self.budget, CostBudget::new(0))
    }

    /// Puts back the budget taken with [`Reveals::take_budget`].
    pub(crate) fn restore_budget(&mut self, budget: CostBudget) {
        self.budget = budget;
    }

    /// Charges the budget for matching the requested payments with
    /// [`parse_asserted_requested_payments`](crate::parse_asserted_requested_payments), which hashes each revealed
    /// notarized payment and computes an announcement id for it, or for an NFT's, one for each owner that a settlement
    /// spend of the NFT was revealed with. Small notarized payments are cheap to reveal, so this isn't bounded by the
    /// size of the reveals alone.
    pub(crate) fn charge_requested_payments(&mut self) -> Result<(), DriverError> {
        let requested_payments = &self.requested_payments;
        let mut steps = requested_payments.xch.len() as u64;

        for payments in requested_payments
            .cats
            .values()
            .chain(requested_payments.options.values())
        {
            steps = steps.saturating_add(payments.len() as u64);
        }

        for (launcher_id, payments) in &requested_payments.nfts {
            let owners = self.nft_owners.get(launcher_id).map_or(0, IndexSet::len);
            steps = steps.saturating_add((owners as u64 + 1).saturating_mul(payments.len() as u64));
        }

        self.budget.charge(STEP_COST.saturating_mul(steps))
    }

    /// Supplies an existing option’s underlying coin and terms. For XCH both CAT
    /// fields must be absent. The ordinary verifier checks the commitments, but
    /// the caller must check that the backing is still unspent and unexpired.
    #[cfg(feature = "wallet-clear-signing")]
    pub fn reveal_option_backing(
        &mut self,
        terms: crate::OptionUnderlying,
        coin: Coin,
        asset_id: Option<Bytes32>,
        hidden_puzzle_hash: Option<Bytes32>,
    ) -> Result<(), DriverError> {
        self.check_reveal_limit()?;
        let backing = crate::OptionBacking {
            terms,
            coin,
            asset_id,
            hidden_puzzle_hash,
            minted: false,
        };
        let previous = self
            .option_backings
            .entry(terms.launcher_id)
            .or_insert(backing);
        if *previous != backing {
            return Err(DriverError::Custom(
                "conflicting backing for the same option".into(),
            ));
        }
        Ok(())
    }

    fn check_reveal_limit(&self) -> Result<(), DriverError> {
        let count = self.reveal_count;
        #[cfg(feature = "wallet-clear-signing")]
        let count = count.saturating_add(self.option_backings.len());
        if count >= self.limits.max_reveals {
            return Err(DriverError::TooManyReveals);
        }

        Ok(())
    }

    /// Counts a reveal, or returns [`DriverError::TooManyReveals`] if there are already as many as the limit allows.
    fn count_reveal(&mut self) -> Result<(), DriverError> {
        self.check_reveal_limit()?;
        self.reveal_count += 1;

        Ok(())
    }

    /// The notarized payments of every revealed settlement spend, whether or not they're asserted.
    pub fn requested_payments(&self) -> &RequestedPayments {
        &self.requested_payments
    }

    /// The CAT, NFT, and option details learned from the revealed settlement spends.
    pub fn asset_info(&self) -> &AssetInfo {
        &self.asset_info
    }

    /// The current owners (`None` for no owner) that the revealed settlement spends of the NFT with the launcher id
    /// have, in the order they were revealed.
    pub(crate) fn nft_owners(&self, launcher_id: Bytes32) -> impl Iterator<Item = Option<Bytes32>> {
        self.nft_owners
            .get(&launcher_id)
            .into_iter()
            .flatten()
            .copied()
    }

    /// The revealed coin spends, in the order they were revealed. Settlement payment reveals aren't included.
    pub fn coin_spends(&self) -> impl Iterator<Item = &RevealedCoinSpend> {
        self.coin_spends.values()
    }

    /// The revealed spend of the coin, if any.
    pub fn coin_spend(&self, coin_id: Bytes32) -> Option<&RevealedCoinSpend> {
        self.coin_spends.get(&coin_id)
    }

    /// The revealed p2 puzzle with the puzzle hash, if any.
    pub fn p2_puzzle(&self, puzzle_hash: TreeHash) -> Option<&RevealedP2Puzzle> {
        self.p2_puzzles.get(&puzzle_hash)
    }

    /// The revealed bag with the root hash and asset, if any.
    pub fn bag(&self, root_hash: Bytes32, asset: BagAsset) -> Option<&SecureTheBag> {
        self.bags.get(&(root_hash, asset)).map(AsRef::as_ref)
    }

    /// Like [`Reveals::bag`], but shares the bag, so that the reveals can be borrowed mutably while it's in use.
    pub(crate) fn shared_bag(
        &self,
        root_hash: Bytes32,
        asset: BagAsset,
    ) -> Option<Arc<SecureTheBag>> {
        self.bags.get(&(root_hash, asset)).cloned()
    }

    /// The custody hash and coin revealed for the vault being signed for, if any. These haven't been checked yet.
    pub fn signing_vault(&self) -> Option<RevealedSigningVault> {
        self.signing_vault
    }

    /// The revealed vault nonces, in ascending order.
    pub fn vault_nonces(&self) -> impl Iterator<Item = usize> {
        self.vault_nonces.iter().copied()
    }

    /// The revealed controlled vault whose coin has the id, if any.
    pub fn controlled_vault(&self, coin_id: Bytes32) -> Option<&RevealedControlledVault> {
        self.controlled_vaults.get(&coin_id)
    }

    /// Finds the controlled vault that a message to a puzzle hash is sent to. Since any coin with the puzzle hash could
    /// receive the message, more than one revealed controlled vault with the puzzle hash is an error.
    pub fn controlled_vault_by_puzzle_hash(
        &self,
        puzzle_hash: Bytes32,
    ) -> Result<Option<&RevealedControlledVault>, DriverError> {
        let Some(coin_ids) = self.controlled_vault_puzzle_hashes.get(&puzzle_hash) else {
            return Ok(None);
        };

        if coin_ids.len() > 1 {
            return Err(DriverError::DuplicateControlledVault);
        }

        Ok(coin_ids
            .first()
            .and_then(|coin_id| self.controlled_vaults.get(coin_id)))
    }
}
