use super::super::tests::{credit, funded, payer, recipient, register, usdc, Pool};
use crate::chain::ChainId;
use crate::evm::EvmAddress;
use crate::hash::TxHash;
use crate::numeric::{BlockNumber, Nonce, Timestamp, TokenAmount};
use crate::pool::payout::{
    CkSettings, EvmWithdrawal, Flag, IcpSwapTerms, PayoutKind, PayoutResolution, PayoutSettings,
    PayoutStatus, PayoutTerms, PinnedOrder, Undo,
};
use crate::pool::{
    DepositKind, PoolAccount, PoolRail, PoolStep, PoolStepError, Registration, Shares,
};

fn staker() -> EvmAddress {
    "0x1111111111111111111111111111111111111111"
        .parse()
        .unwrap()
}

fn terms() -> PayoutTerms {
    PayoutTerms {
        dst_chain: ChainId::ARBITRUM,
        recipient: payer(),
        token_out: "0xaf88d065e77c8cC2239327C5EDb3A432268e5831"
            .parse()
            .unwrap(),
        min_out: TokenAmount::from(1_u8),
        deadline: Timestamp::from_nanos(1_800_000_000_000_000_000),
    }
}

/// `pool` with the payout settings and `base` of USDC staked on Base by `staker()`.
fn with_base(mut pool: Pool, base: TokenAmount, salt: u8, log: u64) -> Pool {
    if pool.ledger.settings.is_none() {
        pool.step(PoolStep::SettingsSet {
            settings: super::super::tests::settings(),
        })
        .unwrap();
    }
    if pool.ledger.lines().settings.is_none() {
        pool.step(PoolStep::PayoutSettingsSet {
            settings: PayoutSettings::default(),
        })
        .unwrap();
    }
    let terms = Registration {
        kind: DepositKind::Stake {
            owner: PoolAccount::Evm(staker()),
        },
        min_usdc: base,
        premium: TokenAmount::ZERO,
        move_fee: TokenAmount::ZERO,
        src_chain: ChainId::BASE,
        src_payer: payer(),
        rail: PoolRail::SameChain,
        expires_at: Timestamp::from_nanos(1_000),
        salt: [salt; 32],
        icp_fees: None,
        least_usdc: TokenAmount::ZERO,
    };
    let r#ref = register(&mut pool, terms);
    pool.step(PoolStep::Arrived {
        r#ref,
        credit: credit(log),
        amount: base,
        block: BlockNumber::new(10),
    })
    .unwrap();
    let shares = pool.ledger.mint_now(base).unwrap();
    pool.step(PoolStep::Minted {
        r#ref,
        owner: PoolAccount::Evm(staker()),
        shares,
    })
    .unwrap();
    pool
}

/// `pool` with `amount` of ckUSDC staked on ICP for `staker()`: shares worth more than the
/// Base pocket holds.
fn with_icp_for_staker(mut pool: Pool, amount: TokenAmount) -> Pool {
    let id = crate::hash::PoolOpId::new([0xef; 32]);
    let owner = PoolAccount::Evm(staker());
    pool.step(PoolStep::StakeStarted {
        id,
        owner,
        from: recipient(201),
        amount,
        created_at: Timestamp::from_nanos(1),
        move_fee: TokenAmount::ZERO,
    })
    .unwrap();
    let shares = pool.ledger.mint_now(amount).unwrap();
    pool.step(PoolStep::StakedIcp {
        id,
        owner,
        amount,
        move_fee: TokenAmount::ZERO,
        shares,
        block: 2,
    })
    .unwrap();
    pool
}

fn withdrawal(pool: &Pool, usdc_out: TokenAmount, nonce: u64) -> (PayoutKind, Undo) {
    let burned = Shares::burn_for(
        usdc_out,
        pool.ledger.total_assets(),
        pool.ledger.total_shares,
    )
    .unwrap();
    let kind = PayoutKind::Withdrawal(EvmWithdrawal {
        staker: staker(),
        usdc: usdc_out,
        max_shares: burned,
        move_fee: TokenAmount::from(1_000_u32),
        network_fee: TokenAmount::from(50_000_u32),
        nonce,
        burned,
    });
    let undo = Undo::Remint {
        owner: PoolAccount::Evm(staker()),
        shares: burned,
    };
    (kind, undo)
}

fn icp_swap(min_usdc: TokenAmount) -> (PayoutKind, Undo) {
    let swap = IcpSwapTerms {
        token_in: candid::Principal::from_slice(&[0x31; 10]),
        amount_in: min_usdc,
        from: recipient(5),
        min_usdc,
        premium: TokenAmount::from(10_000_u32),
        network_fee: TokenAmount::from(50_000_u32),
        refund_to: recipient(6),
        slippage_bps: None,
        planned: None,
    };
    (
        PayoutKind::IcpSwap(swap),
        Undo::Refund { to: swap.refund_to },
    )
}

fn open(pool: &mut Pool, kind: PayoutKind, undo: Undo) -> u64 {
    let id = pool.ledger.lines().next_id;
    pool.step(PoolStep::PayoutOpened {
        id,
        kind: Box::new(kind),
        terms: terms(),
        undo,
        plan: None,
        ck: Default::default(),
    })
    .unwrap();
    id
}

fn order(id: u8) -> PinnedOrder {
    PinnedOrder {
        order_id: [id; 32],
        order: vec![id; 4],
        gas_limit: 400_000,
        deadline_s: 1_800_000_000,
    }
}

fn signed(id: u64, order: PinnedOrder) -> PoolStep {
    PoolStep::PayoutSigned {
        id,
        order,
        chain_id: ChainId::BASE,
        nonce: Nonce::new(3),
        tx_hash: TxHash::new([0x77; 32]),
        raw_tx: vec![0x02, 0x03],
    }
}

fn status(pool: &Pool, id: u64) -> PayoutStatus {
    pool.payouts[&id].status.clone()
}

#[test]
fn payout_settings_are_refused_when_they_do_not_hold_together() {
    let mut pool = Pool::default();
    let good = PayoutSettings::default();
    for bad in [
        PayoutSettings {
            order_wait: std::time::Duration::ZERO,
            ..good
        },
        PayoutSettings {
            order_wait: std::time::Duration::from_secs(3_601),
            ..good
        },
        PayoutSettings {
            max_payout_gas: 20_999,
            ..good
        },
        PayoutSettings {
            max_payout_gas: 10_000_001,
            ..good
        },
    ] {
        assert!(matches!(
            pool.step(PoolStep::PayoutSettingsSet { settings: bad }),
            Err(PoolStepError::PayoutSettings(_))
        ));
    }
    pool.step(PoolStep::PayoutSettingsSet { settings: good })
        .unwrap();
    assert_eq!(pool.ledger.lines().settings, Some(good));
}

#[test]
fn a_withdrawal_moves_the_base_pocket_at_each_step() {
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x41, 1);
    let shares_before = pool.ledger.total_shares;
    let assets_before = pool.ledger.total_assets();
    let (kind, undo) = withdrawal(&pool, usdc(1_000), 7);
    let PayoutKind::Withdrawal(w) = kind else {
        unreachable!()
    };
    let id = open(&mut pool, kind, undo);
    // the burn and the nonce at the opening
    assert_eq!(
        pool.ledger.total_shares,
        shares_before.checked_sub(w.burned).unwrap()
    );
    assert!(pool.nonces.contains(&crate::pool::NonceUse {
        staker: staker(),
        nonce: 7
    }));
    let amount = w.payout_amount().unwrap();
    assert_eq!(amount, TokenAmount::from(1_000_000_000_u64 - 51_000));
    pool.step(PoolStep::PayoutAmountKnown {
        id,
        amount,
        received: None,
    })
    .unwrap();
    // the stakers lose exactly the withdrawal: its move fee and its network fee are
    // Swapic's, never back in the pool
    assert_eq!(
        pool.ledger.total_assets(),
        assets_before.checked_sub(usdc(1_000)).unwrap()
    );
    let fees = w.network_fee.checked_add(w.move_fee).unwrap();
    let base = pool.ledger.pockets.base;
    pool.step(PoolStep::PayoutWaiting { id }).unwrap();
    let hold = amount.checked_add(fees).unwrap();
    assert_eq!(hold, usdc(1_000));
    assert_eq!(
        pool.ledger.pockets.base.free,
        base.free.checked_sub(hold).unwrap()
    );
    assert_eq!(pool.ledger.pockets.base.reserved, hold);
    pool.step(signed(id, order(1))).unwrap();
    assert_eq!(status(&pool, id), PayoutStatus::Signed(0));
    assert_eq!(pool.ledger.pockets.base.reserved, fees);
    assert_eq!(pool.ledger.pockets.base.in_flight, amount);
    // signed once: a second signature is refused
    assert!(matches!(
        pool.step(signed(id, order(1))),
        Err(PoolStepError::PayoutNotFrom { .. })
    ));
    pool.step(PoolStep::PayoutPaid {
        id,
        tx_hash: TxHash::new([0x77; 32]),
        block: BlockNumber::new(20),
        intent: None,
        across: None,
    })
    .unwrap();
    assert_eq!(status(&pool, id), PayoutStatus::Paid);
    let base = pool.ledger.pockets.base;
    assert_eq!(base.reserved, TokenAmount::ZERO);
    assert_eq!(base.in_flight, TokenAmount::ZERO);
    assert_eq!(pool.ledger.lines().fees_base, fees);
    assert_eq!(pool.ledger.owed, TokenAmount::ZERO);
    assert!(pool.ledger.lines().open.is_empty());
    // the fees stay at the Base address, outside the stakers' assets
    assert_eq!(
        pool.ledger.base_held(),
        base.free.checked_add(fees).unwrap()
    );
    // never undone once paid
    assert!(pool
        .step(PoolStep::PayoutUndone {
            id,
            why: "late".to_string(),
            block: None,
        })
        .is_err());
}

#[test]
fn a_withdrawal_is_refused_on_a_used_nonce_a_small_burn_or_a_burn_above_its_cap() {
    let mut pool = with_base(Pool::default(), usdc(5_000), 0x42, 1);
    let (kind, undo) = withdrawal(&pool, usdc(1_000), 7);
    open(&mut pool, kind, undo);
    let (kind, undo) = withdrawal(&pool, usdc(1_000), 7);
    let id = pool.ledger.lines().next_id;
    let step = |kind, undo| PoolStep::PayoutOpened {
        id,
        kind: Box::new(kind),
        terms: terms(),
        undo,
        plan: None,
        ck: Default::default(),
    };
    assert_eq!(
        pool.step(step(kind, undo)),
        Err(PoolStepError::NonceUsed(7))
    );
    let (kind, undo) = withdrawal(&pool, usdc(1_000), 8);
    let PayoutKind::Withdrawal(w) = kind else {
        unreachable!()
    };
    let small = Shares::new(w.burned.get() - 1);
    let short = PayoutKind::Withdrawal(EvmWithdrawal { burned: small, ..w });
    let short_undo = Undo::Remint {
        owner: PoolAccount::Evm(staker()),
        shares: small,
    };
    assert!(matches!(
        pool.step(step(short, short_undo)),
        Err(PoolStepError::BurnTooSmall { .. })
    ));
    let capped = PayoutKind::Withdrawal(EvmWithdrawal {
        max_shares: small,
        ..w
    });
    assert!(matches!(
        pool.step(step(capped, undo)),
        Err(PoolStepError::Terms(_))
    ));
    // an undo that is not the burn's own is refused
    let wrong = Undo::Remint {
        owner: PoolAccount::Evm(staker()),
        shares: Shares::new(1),
    };
    assert_eq!(pool.step(step(kind, wrong)), Err(PoolStepError::Mismatch));
    // the id is the next one, and only it
    assert_eq!(
        pool.step(PoolStep::PayoutOpened {
            id: id + 1,
            kind: Box::new(kind),
            terms: terms(),
            undo,
            plan: None,
            ck: Default::default(),
        }),
        Err(PoolStepError::PayoutId { expected: id })
    );
}

#[test]
fn payouts_wait_first_in_first_out_and_the_queue_outranks_a_new_one() {
    let pool = with_base(Pool::default(), usdc(2_000), 0x43, 1);
    let mut pool = with_icp_for_staker(pool, usdc(3_000));
    let known = |pool: &mut Pool, usdc_out: u64, nonce: u64| {
        let (kind, undo) = withdrawal(pool, usdc(usdc_out), nonce);
        let PayoutKind::Withdrawal(w) = kind else {
            unreachable!()
        };
        let id = open(pool, kind, undo);
        pool.step(PoolStep::PayoutAmountKnown {
            id,
            amount: w.payout_amount().unwrap(),
            received: None,
        })
        .unwrap();
        id
    };
    let first = known(&mut pool, 1_500, 1);
    pool.step(PoolStep::PayoutWaiting { id: first }).unwrap();
    // the pocket holds about 500 more: a 400 payout could wait, but not ahead of a queued one
    let second = known(&mut pool, 600, 2);
    assert!(matches!(
        pool.step(PoolStep::PayoutWaiting { id: second }),
        Err(PoolStepError::BaseShort { .. })
    ));
    pool.step(PoolStep::PayoutQueued { id: second }).unwrap();
    let third = known(&mut pool, 100, 3);
    assert!(matches!(
        pool.step(PoolStep::PayoutWaiting { id: third }),
        Err(PoolStepError::BaseShort { .. })
    ));
    pool.step(PoolStep::PayoutQueued { id: third }).unwrap();
    assert_eq!(pool.ledger.lines().queue_len, 2);
    // the third may not leave ahead of the second, though the pocket covers it
    assert!(matches!(
        pool.step(PoolStep::PayoutWaiting { id: third }),
        Err(PoolStepError::Terms(_))
    ));
    // the head is not covered yet
    assert!(matches!(
        pool.step(PoolStep::PayoutWaiting { id: second }),
        Err(PoolStepError::BaseShort { .. })
    ));
    // the pocket refills: the head leaves first, then the next
    pool = with_base(pool, usdc(1_000), 0x44, 2);
    pool.step(PoolStep::PayoutWaiting { id: second }).unwrap();
    pool.step(PoolStep::PayoutWaiting { id: third }).unwrap();
    let lines = pool.ledger.lines();
    assert_eq!(lines.queue_len, 0);
    assert_eq!(lines.queued, TokenAmount::ZERO);
    assert!(pool.queue.is_empty());
    assert_eq!(status(&pool, third), PayoutStatus::Waiting);
}

#[test]
fn an_icp_swap_holds_its_ckusdc_until_paid_and_its_premium_is_the_pools() {
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x45, 1);
    let assets = pool.ledger.total_assets();
    let (kind, undo) = icp_swap(usdc(100));
    let id = open(&mut pool, kind, undo);
    let amount = TokenAmount::from(100_000_000_u64 - 60_000);
    // the amount must be what the ckUSDC less the premium and the fee is
    assert!(matches!(
        pool.step(PoolStep::PayoutAmountKnown {
            id,
            amount: TokenAmount::from(100_000_000_u64 - 50_000),
            received: Some(usdc(100)),
        }),
        Err(PoolStepError::Terms(_))
    ));
    pool.step(PoolStep::PayoutAmountKnown {
        id,
        amount,
        received: Some(usdc(100)),
    })
    .unwrap();
    let icp = pool.ledger.pockets.icp;
    assert_eq!(icp.reserved, TokenAmount::from(100_000_000_u64 - 50_000));
    assert_eq!(pool.ledger.lines().fees_icp, TokenAmount::from(50_000_u32));
    assert_eq!(pool.ledger.owed, amount);
    // the premium is the stakers' from now
    assert_eq!(
        pool.ledger.total_assets(),
        assets.checked_add(TokenAmount::from(10_000_u32)).unwrap()
    );
    // the ICP check expects the fee too
    assert_eq!(
        pool.ledger.icp_held(),
        icp.free
            .checked_add(icp.reserved)
            .unwrap()
            .checked_add(TokenAmount::from(50_000_u32))
            .unwrap()
    );
    pool.step(PoolStep::PayoutWaiting { id }).unwrap();
    pool.step(signed(id, order(3))).unwrap();
    pool.step(PoolStep::PayoutPaid {
        id,
        tx_hash: TxHash::new([0x77; 32]),
        block: BlockNumber::new(30),
        intent: Some([0x99; 32]),
        across: None,
    })
    .unwrap();
    pool.step(PoolStep::PayoutDelivered {
        id,
        block: BlockNumber::new(31),
    })
    .unwrap();
    // the ckUSDC is the pool's free money now; the USDC left Base
    assert_eq!(pool.ledger.pockets.icp.reserved, TokenAmount::ZERO);
    assert_eq!(
        pool.ledger.pockets.icp.free,
        icp.free
            .checked_add(TokenAmount::from(100_000_000_u64 - 50_000))
            .unwrap()
    );
    assert_eq!(pool.ledger.owed, TokenAmount::ZERO);
    assert_eq!(
        pool.ledger.total_assets(),
        assets.checked_add(TokenAmount::from(10_000_u32)).unwrap()
    );
    assert_eq!(pool.payouts[&id].intent, Some([0x99; 32]));
}

#[test]
fn an_undo_is_exact() {
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x46, 1);
    let before = pool.ledger.clone();
    let staker_shares = pool.shares_of_evm(staker());
    // an ICP swap undone while it waits: every line back
    let (kind, undo) = icp_swap(usdc(100));
    let id = open(&mut pool, kind, undo);
    pool.step(PoolStep::PayoutAmountKnown {
        id,
        amount: TokenAmount::from(100_000_000_u64 - 60_000),
        received: Some(usdc(100)),
    })
    .unwrap();
    pool.step(PoolStep::PayoutWaiting { id }).unwrap();
    pool.step(PoolStep::PayoutUndoing {
        id,
        why: "past its deadline".to_string(),
    })
    .unwrap();
    // nothing is signed for it once its undo began
    assert!(pool.step(signed(id, order(4))).is_err());
    pool.step(PoolStep::PayoutUndone {
        id,
        why: "past its deadline".to_string(),
        block: Some(77),
    })
    .unwrap();
    assert_eq!(pool.ledger.pockets, before.pockets);
    assert_eq!(pool.ledger.owed, before.owed);
    assert_eq!(pool.ledger.total_assets(), before.total_assets());
    assert_eq!(pool.ledger.lines().fees_icp, TokenAmount::ZERO);
    assert_eq!(pool.payouts[&id].icp_block, Some(77));
    // a withdrawal undone from the queue: exactly its shares back, the price as it was
    let (kind, undo) = withdrawal(&pool, usdc(4_900), 9);
    let PayoutKind::Withdrawal(w) = kind else {
        unreachable!()
    };
    let id = open(&mut pool, kind, undo);
    pool.step(PoolStep::PayoutAmountKnown {
        id,
        amount: w.payout_amount().unwrap(),
        received: None,
    })
    .unwrap();
    let other = pool.ledger.lines();
    assert_eq!(other.queue_len, 0);
    // 4,900 less its fees is covered by the 5,000: it would wait; queue it by hand
    pool.step(PoolStep::PayoutQueued { id }).unwrap();
    pool.step(PoolStep::PayoutUndone {
        id,
        why: "past its deadline".to_string(),
        block: None,
    })
    .unwrap();
    assert_eq!(pool.ledger.pockets, before.pockets);
    assert_eq!(pool.ledger.owed, before.owed);
    assert_eq!(pool.ledger.total_shares, before.total_shares);
    assert_eq!(pool.ledger.total_assets(), before.total_assets());
    assert_eq!(pool.shares_of_evm(staker()), staker_shares);
    assert_eq!(pool.ledger.lines().queue_len, 0);
    assert!(pool.queue.is_empty());
}

#[test]
fn a_payout_known_and_unpaid_prices_a_stake_on_assets_less_owed() {
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x47, 1);
    let (kind, undo) = withdrawal(&pool, usdc(1_000), 1);
    let PayoutKind::Withdrawal(w) = kind else {
        unreachable!()
    };
    let id = open(&mut pool, kind, undo);
    pool.step(PoolStep::PayoutAmountKnown {
        id,
        amount: w.payout_amount().unwrap(),
        received: None,
    })
    .unwrap();
    pool.step(PoolStep::PayoutWaiting { id }).unwrap();
    let assets = pool
        .ledger
        .pockets
        .assets()
        .checked_sub(pool.ledger.owed)
        .unwrap();
    assert_eq!(pool.ledger.total_assets(), assets);
    // a stake in between mints at exactly that price
    let shares = pool.ledger.total_shares;
    let expected = Shares::mint_for(usdc(500), assets, shares).unwrap();
    pool = with_base(pool, usdc(500), 0x48, 2);
    assert_eq!(
        pool.ledger.total_shares,
        shares.checked_add(expected).unwrap()
    );
    // and a withdrawal in between burns at it
    let least = Shares::burn_for(
        usdc(10),
        pool.ledger.total_assets(),
        pool.ledger.total_shares,
    )
    .unwrap();
    let (kind, _) = withdrawal(&pool, usdc(10), 2);
    let PayoutKind::Withdrawal(w) = kind else {
        unreachable!()
    };
    assert_eq!(w.burned, least);
}

#[test]
fn a_step_out_of_order_is_refused() {
    let mut pool = with_base(Pool::default(), usdc(5_000), 0x49, 1);
    let (kind, undo) = icp_swap(usdc(100));
    let id = open(&mut pool, kind, undo);
    // nothing waits or is queued before its amount is known
    assert!(pool.step(PoolStep::PayoutWaiting { id }).is_err());
    assert!(pool.step(PoolStep::PayoutQueued { id }).is_err());
    assert!(pool.step(signed(id, order(5))).is_err());
    assert!(pool
        .step(PoolStep::PayoutPaid {
            id,
            tx_hash: TxHash::new([0; 32]),
            block: BlockNumber::new(1),
            intent: None,
            across: None,
        })
        .is_err());
    // a withdrawal's amount is never an ICP swap's
    assert_eq!(
        pool.step(PoolStep::PayoutAmountKnown {
            id,
            amount: usdc(1),
            received: None,
        }),
        Err(PoolStepError::Mismatch)
    );
    // an unknown payout
    assert_eq!(
        pool.step(PoolStep::PayoutWaiting { id: 99 }),
        Err(PoolStepError::UnknownPayout(99))
    );
}

impl Pool {
    fn shares_of_evm(&self, address: EvmAddress) -> Shares {
        use crate::pool::PoolLookup;
        self.shares_of(&PoolAccount::Evm(address).key())
    }
}

/// A stake's move fee is held to the least a controller set for a Base to ICP move, and to
/// nothing while it is zero, the default.
#[test]
fn a_stakes_move_fee_meets_the_least_the_controller_set() {
    use crate::pool::check_arrival;
    let mut pool = with_base(Pool::default(), usdc(10), 0x4a, 1);
    let terms = |move_fee: u64| Registration {
        kind: DepositKind::Stake {
            owner: PoolAccount::Evm(staker()),
        },
        min_usdc: usdc(100),
        premium: TokenAmount::ZERO,
        move_fee: TokenAmount::from(move_fee),
        src_chain: ChainId::ARBITRUM,
        src_payer: payer(),
        rail: PoolRail::Cctp,
        expires_at: Timestamp::from_nanos(1_000),
        salt: [0x4b; 32],
        icp_fees: None,
        least_usdc: TokenAmount::ZERO,
    };
    assert_eq!(check_arrival(&pool.ledger, &terms(0)), Ok(()));
    let settings = pool.ledger.settings.as_mut().unwrap();
    settings.least_move_fee.base_to_icp = TokenAmount::from(1_500_000_u64);
    settings.least_move_fee.icp_to_base = TokenAmount::from(9_000_000_u64);
    assert!(matches!(
        check_arrival(&pool.ledger, &terms(1_499_999)),
        Err(crate::pool::RegisterRefusal::NotAllowed(why)) if why.contains("1500000")
    ));
    assert_eq!(check_arrival(&pool.ledger, &terms(1_500_000)), Ok(()));
}

/// The review's double release (2026-10-23, `PayoutPaid`): an ICP swap whose ckUSDC went
/// free to the pool once never frees it again, so a payout paid a second time (as one reopened
/// by an Eco refund was) adds nothing to the free ckUSDC.
#[test]
fn a_paid_payout_releases_its_ckusdc_once() {
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x4d, 1);
    let (kind, undo) = icp_swap(usdc(100));
    let id = open(&mut pool, kind, undo);
    pool.step(PoolStep::PayoutAmountKnown {
        id,
        amount: TokenAmount::from(100_000_000_u64 - 60_000),
        received: Some(usdc(100)),
    })
    .unwrap();
    pool.step(PoolStep::PayoutWaiting { id }).unwrap();
    pool.step(signed(id, order(7))).unwrap();
    // as a payout paid once stands: its ckUSDC free already
    let hold = pool.payouts[&id].icp_hold();
    let icp = &mut pool.ledger.pockets.icp;
    icp.reserved = icp.reserved.checked_sub(hold).unwrap();
    icp.free = icp.free.checked_add(hold).unwrap();
    pool.payouts.get_mut(&id).unwrap().icp_released = crate::pool::payout::Flag(true);
    let icp = pool.ledger.pockets.icp;
    pool.step(PoolStep::PayoutPaid {
        id,
        tx_hash: TxHash::new([0x77; 32]),
        block: BlockNumber::new(31),
        intent: None,
        across: None,
    })
    .unwrap();
    assert_eq!(pool.ledger.pockets.icp, icp);
    assert!(pool.payouts[&id].icp_released.0);
    // nor once its Eco intent is read filled
    let mut payout = pool.payouts[&id].clone();
    payout.status = PayoutStatus::Delivering;
    pool.payouts.insert(id, payout);
    pool.ledger.pockets.base.in_flight = pool.payouts[&id].amount.unwrap();
    pool.step(PoolStep::PayoutDelivered {
        id,
        block: BlockNumber::new(32),
    })
    .unwrap();
    assert_eq!(pool.ledger.pockets.icp, icp);
}

fn paid(id: u64, intent: Option<[u8; 32]>) -> PoolStep {
    PoolStep::PayoutPaid {
        id,
        tx_hash: TxHash::new([0x77; 32]),
        block: BlockNumber::new(30),
        intent,
        across: None,
    }
}

/// Item 6 of the final review fixes: a payout is signed once. A revert never brings it back
/// to waiting for a signature, its pinned order included.
#[test]
fn a_payout_is_signed_once() {
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x4e, 1);
    let (kind, undo) = icp_swap(usdc(100));
    let id = open(&mut pool, kind, undo);
    pool.step(PoolStep::PayoutAmountKnown {
        id,
        amount: TokenAmount::from(100_000_000_u64 - 60_000),
        received: Some(usdc(100)),
    })
    .unwrap();
    pool.step(PoolStep::PayoutWaiting { id }).unwrap();
    pool.step(signed(id, order(8))).unwrap();
    pool.step(PoolStep::PayoutReverted { id, block: None })
        .unwrap();
    assert_eq!(status(&pool, id), PayoutStatus::Reverted);
    for order in [order(8), order(9)] {
        assert!(matches!(
            pool.step(signed(id, order)),
            Err(PoolStepError::PayoutNotFrom { .. })
        ));
    }
    // nor does it wait for an order again
    assert!(pool.step(PoolStep::PayoutWaiting { id }).is_err());
    assert!(pool.step(PoolStep::PayoutRelisted { id }).is_err());
}

/// A reverted ICP swap is undone once: its refund begins, its USDC goes back to the Base
/// pocket's free line, its ckUSDC leaves with the refund, and every line ends where it was.
#[test]
fn a_reverted_icp_swap_is_undone_once_and_every_line_returns() {
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x4f, 1);
    let before = pool.ledger.clone();
    let (kind, undo) = icp_swap(usdc(100));
    let id = open(&mut pool, kind, undo);
    pool.step(PoolStep::PayoutAmountKnown {
        id,
        amount: TokenAmount::from(100_000_000_u64 - 60_000),
        received: Some(usdc(100)),
    })
    .unwrap();
    pool.step(PoolStep::PayoutWaiting { id }).unwrap();
    pool.step(signed(id, order(10))).unwrap();
    pool.step(PoolStep::PayoutReverted { id, block: None })
        .unwrap();
    let why = || "its transaction reverted".to_string();
    pool.step(PoolStep::PayoutUndoing { id, why: why() })
        .unwrap();
    pool.step(PoolStep::PayoutUndone {
        id,
        why: why(),
        block: Some(12),
    })
    .unwrap();
    assert_eq!(status(&pool, id), PayoutStatus::Undone(why()));
    assert_eq!(pool.ledger.pockets, before.pockets);
    assert_eq!(pool.ledger.owed, before.owed);
    assert_eq!(pool.ledger.total_assets(), before.total_assets());
    assert_eq!(pool.ledger.lines().fees_icp, TokenAmount::ZERO);
    assert!(pool.ledger.lines().open.is_empty());
    // undone once: nothing more
    assert!(pool
        .step(PoolStep::PayoutUndoing { id, why: why() })
        .is_err());
    assert!(pool
        .step(PoolStep::PayoutUndone {
            id,
            why: why(),
            block: Some(13),
        })
        .is_err());
    assert!(pool.step(paid(id, None)).is_err());
}

/// A reverted withdrawal mints back exactly the shares it burned, once.
#[test]
fn a_reverted_withdrawal_is_reminted_once() {
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x50, 1);
    let before = pool.ledger.clone();
    let shares = pool.shares_of_evm(staker());
    let (kind, undo) = withdrawal(&pool, usdc(1_000), 11);
    let PayoutKind::Withdrawal(w) = kind else {
        unreachable!()
    };
    let id = open(&mut pool, kind, undo);
    pool.step(PoolStep::PayoutAmountKnown {
        id,
        amount: w.payout_amount().unwrap(),
        received: None,
    })
    .unwrap();
    pool.step(PoolStep::PayoutWaiting { id }).unwrap();
    pool.step(signed(id, order(11))).unwrap();
    pool.step(PoolStep::PayoutReverted { id, block: None })
        .unwrap();
    let undone = || PoolStep::PayoutUndone {
        id,
        why: "its transaction reverted".to_string(),
        block: None,
    };
    pool.step(undone()).unwrap();
    assert_eq!(pool.ledger.pockets, before.pockets);
    assert_eq!(pool.ledger.owed, before.owed);
    assert_eq!(pool.ledger.total_shares, before.total_shares);
    assert_eq!(pool.shares_of_evm(staker()), shares);
    assert!(pool.step(undone()).is_err());
}

/// `pool` with an ICP swap of 100 ckUSDC (or a withdrawal of 1,000 USDC) paid on Base into an
/// Eco intent: its id.
fn delivering(pool: &mut Pool, withdrawing: bool) -> u64 {
    let (kind, undo, amount, received) = if withdrawing {
        let (kind, undo) = withdrawal(pool, usdc(1_000), 21);
        let PayoutKind::Withdrawal(w) = kind else {
            unreachable!()
        };
        (kind, undo, w.payout_amount().unwrap(), None)
    } else {
        let (kind, undo) = icp_swap(usdc(100));
        (
            kind,
            undo,
            TokenAmount::from(100_000_000_u64 - 60_000),
            Some(usdc(100)),
        )
    };
    let id = open(pool, kind, undo);
    pool.step(PoolStep::PayoutAmountKnown {
        id,
        amount,
        received,
    })
    .unwrap();
    pool.step(PoolStep::PayoutWaiting { id }).unwrap();
    pool.step(signed(id, order(20))).unwrap();
    pool.step(paid(id, Some([0xa0; 32]))).unwrap();
    id
}

fn refunded(id: u64, amount: TokenAmount, log: u64) -> PoolStep {
    PoolStep::PayoutRefunded {
        id,
        credit: crate::pool::CreditKey {
            chain: ChainId::BASE,
            tx: TxHash::new([0xa1; 32]),
            log_index: log,
        },
        amount,
        block: BlockNumber::new(40),
    }
}

fn unfilled(id: u64) -> PoolStep {
    PoolStep::PayoutUnfilled {
        id,
        block: BlockNumber::new(38),
    }
}

/// Every step that would pay `id` again is refused.
fn never_paid_again(pool: &mut Pool, id: u64) {
    for step in [
        PoolStep::PayoutWaiting { id },
        PoolStep::PayoutRelisted { id },
        signed(id, order(21)),
        paid(id, None),
        PoolStep::PayoutDelivered {
            id,
            block: BlockNumber::new(39),
        },
    ] {
        assert!(pool.step(step).is_err(), "{id} paid again");
    }
}

/// An Eco payout waits, all its lines as they were, until its intent's fill is read; read
/// filled, it is paid then, exactly as a payout with no intent is at once.
#[test]
fn an_eco_payout_is_delivering_until_its_fill_is_read() {
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x51, 1);
    let (kind, undo) = icp_swap(usdc(100));
    let id = open(&mut pool, kind, undo);
    let amount = TokenAmount::from(100_000_000_u64 - 60_000);
    pool.step(PoolStep::PayoutAmountKnown {
        id,
        amount,
        received: Some(usdc(100)),
    })
    .unwrap();
    pool.step(PoolStep::PayoutWaiting { id }).unwrap();
    pool.step(signed(id, order(22))).unwrap();
    let signed_ledger = pool.ledger.clone();
    pool.step(paid(id, Some([0xa2; 32]))).unwrap();
    assert_eq!(status(&pool, id), PayoutStatus::Delivering);
    assert_eq!(pool.ledger.pockets, signed_ledger.pockets);
    assert_eq!(pool.ledger.owed, signed_ledger.owed);
    assert!(pool.ledger.lines().open.contains(&id));
    assert_eq!(pool.payouts[&id].intent, Some([0xa2; 32]));
    // a second close is refused
    assert!(pool.step(paid(id, Some([0xa2; 32]))).is_err());
    pool.step(PoolStep::PayoutDelivered {
        id,
        block: BlockNumber::new(33),
    })
    .unwrap();
    assert_eq!(status(&pool, id), PayoutStatus::Paid);
    let icp = pool.ledger.pockets.icp;
    assert_eq!(icp.reserved, TokenAmount::ZERO);
    assert_eq!(
        icp.free,
        signed_ledger
            .pockets
            .icp
            .free
            .checked_add(
                usdc(100)
                    .checked_sub(TokenAmount::from(50_000_u32))
                    .unwrap()
            )
            .unwrap()
    );
    assert_eq!(pool.ledger.pockets.base.in_flight, TokenAmount::ZERO);
    assert_eq!(pool.ledger.owed, TokenAmount::ZERO);
    assert!(pool.ledger.lines().open.is_empty());
    // paid: never unfilled, refunded or delivered again
    assert!(pool.step(unfilled(id)).is_err());
    assert!(pool.step(refunded(id, amount, 1)).is_err());
    never_paid_again(&mut pool, id);
}

/// Item 7 of the final review fixes, read first: the intent read unfilled past its route
/// deadline undoes the payout at once, the user refunded; Eco's refund then credits the Base
/// pocket once, and nothing ever pays the payout again.
#[test]
fn an_unfilled_intent_refunds_the_user_then_eco_credits_the_pool_once() {
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x52, 1);
    let before = pool.ledger.clone();
    let id = delivering(&mut pool, false);
    let amount = pool.payouts[&id].amount.unwrap();
    pool.step(unfilled(id)).unwrap();
    assert_eq!(status(&pool, id), PayoutStatus::Unfilled);
    assert_eq!(
        pool.payouts[&id].reclaim,
        Some(crate::pool::payout::Reclaim::Pending)
    );
    // the USDC is owed back by Eco: in flight still
    assert_eq!(pool.ledger.pockets.base.in_flight, amount);
    assert!(pool.step(unfilled(id)).is_err());
    never_paid_again(&mut pool, id);
    let why = || "its Eco intent was not filled".to_string();
    pool.step(PoolStep::PayoutUndoing { id, why: why() })
        .unwrap();
    pool.step(PoolStep::PayoutUndone {
        id,
        why: why(),
        block: Some(14),
    })
    .unwrap();
    never_paid_again(&mut pool, id);
    // Eco's refund: credited once, to the Base pocket only
    assert!(pool.step(refunded(id, usdc(1), 1)).is_err());
    pool.step(refunded(id, amount, 1)).unwrap();
    assert_eq!(status(&pool, id), PayoutStatus::Undone(why()));
    assert_eq!(
        pool.payouts[&id].reclaim,
        Some(crate::pool::payout::Reclaim::Credited)
    );
    assert!(pool.step(refunded(id, amount, 2)).is_err());
    never_paid_again(&mut pool, id);
    // every line where it was before the swap
    assert_eq!(pool.ledger.pockets, before.pockets);
    assert_eq!(pool.ledger.owed, before.owed);
    assert_eq!(pool.ledger.total_assets(), before.total_assets());
    assert_eq!(pool.ledger.lines().fees_icp, TokenAmount::ZERO);
    assert!(pool.ledger.lines().open.is_empty());
}

/// Item 7, Eco's refund reported first: the same one user refund and one pool credit.
#[test]
fn an_eco_refund_first_refunds_the_user_and_credits_the_pool_once() {
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x53, 1);
    let before = pool.ledger.clone();
    let id = delivering(&mut pool, false);
    let amount = pool.payouts[&id].amount.unwrap();
    pool.step(refunded(id, amount, 1)).unwrap();
    assert_eq!(status(&pool, id), PayoutStatus::Unfilled);
    assert_eq!(
        pool.payouts[&id].reclaim,
        Some(crate::pool::payout::Reclaim::Credited)
    );
    assert_eq!(pool.ledger.pockets.base.in_flight, TokenAmount::ZERO);
    // its fill read later finds nothing to do; a second refund nothing to credit
    assert!(pool.step(unfilled(id)).is_err());
    assert!(pool.step(refunded(id, amount, 2)).is_err());
    never_paid_again(&mut pool, id);
    let why = || "its Eco intent was not filled".to_string();
    pool.step(PoolStep::PayoutUndoing { id, why: why() })
        .unwrap();
    pool.step(PoolStep::PayoutUndone {
        id,
        why: why(),
        block: Some(15),
    })
    .unwrap();
    never_paid_again(&mut pool, id);
    assert!(pool.step(refunded(id, amount, 3)).is_err());
    assert_eq!(pool.ledger.pockets, before.pockets);
    assert_eq!(pool.ledger.owed, before.owed);
    assert_eq!(pool.ledger.total_assets(), before.total_assets());
    assert_eq!(pool.ledger.lines().fees_icp, TokenAmount::ZERO);
}

/// Both orders of an unfilled intent end in the same ledger, an ICP swap's and a
/// withdrawal's.
#[test]
fn both_orders_of_an_unfilled_intent_end_in_the_same_ledger() {
    for withdrawing in [false, true] {
        let end = |read_first: bool| {
            let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x54, 1);
            let id = delivering(&mut pool, withdrawing);
            let amount = pool.payouts[&id].amount.unwrap();
            let undo = |pool: &mut Pool| {
                if !withdrawing {
                    pool.step(PoolStep::PayoutUndoing {
                        id,
                        why: "unfilled".to_string(),
                    })
                    .unwrap();
                }
                pool.step(PoolStep::PayoutUndone {
                    id,
                    why: "unfilled".to_string(),
                    block: None,
                })
                .unwrap();
            };
            if read_first {
                pool.step(unfilled(id)).unwrap();
                undo(&mut pool);
                pool.step(refunded(id, amount, 1)).unwrap();
            } else {
                pool.step(refunded(id, amount, 1)).unwrap();
                undo(&mut pool);
            }
            pool
        };
        let (first, second) = (end(true), end(false));
        assert_eq!(first.ledger, second.ledger, "withdrawing: {withdrawing}");
        assert_eq!(first.shares, second.shares);
        assert_eq!(first.credited, second.credited);
    }
}

/// An unfilled withdrawal mints back exactly its shares and the pool is credited once, in
/// both orders; its network fee goes back to the Base pocket's free line.
#[test]
fn an_unfilled_withdrawal_is_reminted_and_the_pool_credited_once() {
    for read_first in [true, false] {
        let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x55, 1);
        let before = pool.ledger.clone();
        let shares = pool.shares_of_evm(staker());
        let id = delivering(&mut pool, true);
        let amount = pool.payouts[&id].amount.unwrap();
        if read_first {
            pool.step(unfilled(id)).unwrap();
        } else {
            pool.step(refunded(id, amount, 1)).unwrap();
        }
        never_paid_again(&mut pool, id);
        let undone = || PoolStep::PayoutUndone {
            id,
            why: "unfilled".to_string(),
            block: None,
        };
        pool.step(undone()).unwrap();
        assert!(pool.step(undone()).is_err());
        if read_first {
            pool.step(refunded(id, amount, 1)).unwrap();
        }
        assert!(pool.step(refunded(id, amount, 2)).is_err());
        assert_eq!(
            pool.ledger.pockets, before.pockets,
            "read first: {read_first}"
        );
        assert_eq!(pool.ledger.owed, before.owed);
        assert_eq!(pool.ledger.total_shares, before.total_shares);
        assert_eq!(pool.ledger.lines().fees_base, TokenAmount::ZERO);
        assert_eq!(pool.shares_of_evm(staker()), shares);
    }
}

/// An unfilled payout whose user refund stopped for a human: Eco's refund still credits the
/// Base pocket, once.
#[test]
fn the_eco_refund_of_a_payout_whose_refund_failed_still_credits_the_pool() {
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x56, 1);
    let id = delivering(&mut pool, false);
    let amount = pool.payouts[&id].amount.unwrap();
    pool.step(unfilled(id)).unwrap();
    pool.step(PoolStep::PayoutUndoing {
        id,
        why: "unfilled".to_string(),
    })
    .unwrap();
    pool.step(PoolStep::PayoutStopped {
        id,
        why: "ALERT: the refund was refused".to_string(),
    })
    .unwrap();
    let free = pool.ledger.pockets.base.free;
    pool.step(refunded(id, amount, 1)).unwrap();
    assert_eq!(
        pool.ledger.pockets.base.free,
        free.checked_add(amount).unwrap()
    );
    assert_eq!(pool.ledger.pockets.base.in_flight, TokenAmount::ZERO);
    assert!(matches!(status(&pool, id), PayoutStatus::Failed(_)));
    assert!(pool.step(refunded(id, amount, 2)).is_err());
}

/// The lead's check of the deferred Eco accounting: the stakers' assets and the share price
/// stay as they were at the signature through `Delivering`, `PayoutDelivered`,
/// `PayoutUnfilled` and `PayoutRefunded`, in both orders, an ICP swap's and a withdrawal's.
#[test]
fn total_assets_and_the_share_price_hold_through_an_eco_payout() {
    let price = |pool: &Pool| (pool.ledger.total_assets(), pool.ledger.total_shares);
    for withdrawing in [false, true] {
        // filled
        let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x57, 1);
        let id = delivering(&mut pool, withdrawing);
        // `PayoutPaid` of an Eco order moves no line (`an_eco_payout_paid_moves_no_line`):
        // the price delivering is the signature's
        let at_signature = price(&pool);
        pool.step(PoolStep::PayoutDelivered {
            id,
            block: BlockNumber::new(34),
        })
        .unwrap();
        assert_eq!(price(&pool), at_signature, "delivered");
        // unfilled, read first, then refunded
        let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x57, 1);
        let id = delivering(&mut pool, withdrawing);
        let amount = pool.payouts[&id].amount.unwrap();
        pool.step(unfilled(id)).unwrap();
        assert_eq!(price(&pool), at_signature, "unfilled");
        pool.step(refunded(id, amount, 1)).unwrap();
        assert_eq!(price(&pool), at_signature, "refunded after");
        // refunded first
        let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x57, 1);
        let id = delivering(&mut pool, withdrawing);
        pool.step(refunded(id, amount, 1)).unwrap();
        assert_eq!(price(&pool), at_signature, "refunded first");
    }
}

/// `PayoutPaid` of an Eco order moves no line: its ckUSDC, owed line, USDC in flight and a
/// withdrawal's fee stay until its fill is read.
#[test]
fn an_eco_payout_paid_moves_no_line() {
    for withdrawing in [false, true] {
        let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x58, 1);
        let (kind, undo, amount, received) = if withdrawing {
            let (kind, undo) = withdrawal(&pool, usdc(1_000), 21);
            let PayoutKind::Withdrawal(w) = kind else {
                unreachable!()
            };
            (kind, undo, w.payout_amount().unwrap(), None)
        } else {
            let (kind, undo) = icp_swap(usdc(100));
            (
                kind,
                undo,
                TokenAmount::from(100_000_000_u64 - 60_000),
                Some(usdc(100)),
            )
        };
        let id = open(&mut pool, kind, undo);
        pool.step(PoolStep::PayoutAmountKnown {
            id,
            amount,
            received,
        })
        .unwrap();
        pool.step(PoolStep::PayoutWaiting { id }).unwrap();
        pool.step(signed(id, order(20))).unwrap();
        let before = pool.ledger.clone();
        pool.step(paid(id, Some([0xa0; 32]))).unwrap();
        assert_eq!(pool.ledger, before);
    }
}

/// A plan for `planned`: a same-chain order paying USDC out on Base, as `abi.encode`.
fn plan_for(planned: TokenAmount) -> PinnedOrder {
    use crate::swapic::{addr, encode_order, Order, Payout};
    let usdc = EvmAddress::new([0x83; 20]);
    let order = Order {
        r#ref: alloy_primitives::FixedBytes([0x61; 32]),
        payer: addr(EvmAddress::new([0x36; 20])),
        tokenIn: addr(usdc),
        amountIn: alloy_primitives::U256::from_be_bytes(planned.to_be_bytes()),
        deadline: alloy_primitives::U256::from(1_800_000_000_u64),
        steps: vec![],
        payout: Payout {
            token: addr(usdc),
            recipient: addr(payer()),
            minOut: alloy_primitives::U256::from(1_u8),
        },
        memo: Default::default(),
    };
    PinnedOrder {
        order_id: [0x62; 32],
        order: encode_order(&order),
        gas_limit: 300_000,
        deadline_s: 1_800_000_000,
    }
}

/// A planned swap of `token_in`, its floor `min_usdc`, for `planned`, 100 bps of slippage.
fn planned_swap(
    token_in: candid::Principal,
    min_usdc: TokenAmount,
    planned: TokenAmount,
) -> IcpSwapTerms {
    IcpSwapTerms {
        token_in,
        amount_in: usdc(100),
        from: recipient(5),
        min_usdc,
        premium: TokenAmount::ZERO,
        network_fee: TokenAmount::from(50_000_u32),
        refund_to: recipient(6),
        slippage_bps: Some(100),
        planned: Some(planned),
    }
}

fn open_planned(
    pool: &mut Pool,
    swap: IcpSwapTerms,
    plan: PinnedOrder,
) -> Result<u64, PoolStepError> {
    let id = pool.ledger.lines().next_id;
    pool.step(PoolStep::PayoutOpened {
        id,
        kind: Box::new(PayoutKind::IcpSwap(swap)),
        terms: terms(),
        undo: Undo::Refund { to: swap.refund_to },
        plan: Some(Box::new(plan)),
        ck: Default::default(),
    })?;
    Ok(id)
}

/// M-01, fixed by the payout plan: a planned swap's premium is the settings' share of what
/// its sale really made, whatever amount the plan named, and its payout is what is left.
#[test]
fn a_planned_amount_takes_the_premium_from_what_the_sale_made() {
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x59, 1);
    let token = candid::Principal::from_slice(&[0x31; 10]);
    // a plan for 1 USDC, a sale that made 5,000
    let swap = planned_swap(token, usdc(1), usdc(1));
    let id = open_planned(&mut pool, swap, plan_for(usdc(1))).unwrap();
    let premium = TokenAmount::from(5_000_000_u64);
    let amount = usdc(5_000)
        .checked_sub(premium)
        .and_then(|left| left.checked_sub(TokenAmount::from(50_000_u32)))
        .unwrap();
    pool.step(PoolStep::PayoutAmountKnown {
        id,
        amount,
        received: Some(usdc(5_000)),
    })
    .unwrap();
    assert_eq!(pool.payouts[&id].plan, Some(plan_for(usdc(1))));
    assert_eq!(pool.ledger.owed, amount);
}

/// The planned amount with any other premium, the user's fixed one included, is refused.
#[test]
fn a_planned_amount_with_another_premium_is_refused() {
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x5a, 1);
    let token = candid::Principal::from_slice(&[0x31; 10]);
    let id = open_planned(
        &mut pool,
        planned_swap(token, usdc(1), usdc(1)),
        plan_for(usdc(1)),
    )
    .unwrap();
    for premium in [0_u64, 1_000, 4_999_999, 5_000_001] {
        let amount = usdc(5_000)
            .checked_sub(TokenAmount::from(premium))
            .and_then(|left| left.checked_sub(TokenAmount::from(50_000_u32)))
            .unwrap();
        assert!(matches!(
            pool.step(PoolStep::PayoutAmountKnown {
                id,
                amount,
                received: Some(usdc(5_000)),
            }),
            Err(PoolStepError::Terms(_))
        ));
    }
    // and a premium the opening named is refused there
    let swap = IcpSwapTerms {
        premium: usdc(1),
        ..planned_swap(token, usdc(2), usdc(1))
    };
    assert!(matches!(
        open_planned(&mut pool, swap, plan_for(usdc(1))),
        Err(PoolStepError::Terms(_))
    ));
}

/// A planned swap opens only while the Base pocket can pay it behind an empty queue: the
/// plan's amount and 5%, and a ckUSDC swap's own payout too; its plan, slippage and planned
/// amount come together and agree.
#[test]
fn a_planned_open_needs_the_base_pocket_and_five_percent() {
    let token = candid::Principal::from_slice(&[0x31; 10]);
    let mut pool = with_base(funded(usdc(1_000)), usdc(100), 0x5b, 1);
    let free = pool.ledger.pockets.base.free;
    assert_eq!(free, usdc(100));
    // 100 USDC and 5% is 105: refused; 95.23 and 5% fits
    assert!(matches!(
        open_planned(
            &mut pool,
            planned_swap(token, usdc(1), usdc(100)),
            plan_for(usdc(100))
        ),
        Err(PoolStepError::BaseShort { .. })
    ));
    let fits = TokenAmount::from(95_238_095_u64);
    open_planned(
        &mut pool,
        planned_swap(token, usdc(1), fits),
        plan_for(fits),
    )
    .unwrap();
    // a plan whose order spends another amount, a slippage above 500 bps, a plan alone
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x5c, 1);
    assert!(matches!(
        open_planned(
            &mut pool,
            planned_swap(token, usdc(1), usdc(10)),
            plan_for(usdc(11))
        ),
        Err(PoolStepError::Terms(_))
    ));
    let steep = IcpSwapTerms {
        slippage_bps: Some(501),
        ..planned_swap(token, usdc(1), usdc(10))
    };
    assert!(matches!(
        open_planned(&mut pool, steep, plan_for(usdc(10))),
        Err(PoolStepError::Terms(_))
    ));
    let unplanned = IcpSwapTerms {
        planned: None,
        slippage_bps: None,
        premium: usdc(1),
        ..planned_swap(token, usdc(10), usdc(10))
    };
    assert_eq!(
        open_planned(&mut pool, unplanned, plan_for(usdc(10))),
        Err(PoolStepError::Mismatch)
    );
    // ckUSDC: its own payout (100 less 10 bps and the fee) must be covered too, and its
    // least ckUSDC is all of it
    let ckusdc = super::super::tests::settings().ckusdc_ledger;
    let mut pool = with_base(
        funded(usdc(1_000)),
        TokenAmount::from(99_000_000_u64),
        0x5d,
        1,
    );
    assert!(matches!(
        open_planned(
            &mut pool,
            planned_swap(ckusdc, usdc(99), usdc(90)),
            plan_for(usdc(90))
        ),
        Err(PoolStepError::Terms(_))
    ));
    let ckusdc_swap = planned_swap(ckusdc, usdc(100), usdc(90));
    // 90 and 5% is 94.5, under the 99 free; but the payout is 99.85
    let pool_short = open_planned(&mut pool, ckusdc_swap, plan_for(usdc(90)));
    assert!(
        matches!(pool_short, Err(PoolStepError::BaseShort { need, .. }) if need == TokenAmount::from(99_850_000_u64))
    );
}

fn resolved(id: u64, resolution: crate::pool::payout::PayoutResolution) -> PoolStep {
    PoolStep::PayoutResolved {
        id,
        resolution,
        refund_at: Some(Timestamp::from_nanos(5)),
    }
}

fn stopped(id: u64) -> PoolStep {
    PoolStep::PayoutStopped {
        id,
        why: "ALERT: a human's".to_string(),
    }
}

/// A payout signed, reverted, then stopped for a human (its order ran after all): a
/// withdrawal of 1,000 USDC, or an ICP swap of 100 ckUSDC.
fn stopped_after_its_revert(pool: &mut Pool, withdrawing: bool) -> u64 {
    let (kind, undo, amount, received) = if withdrawing {
        let (kind, undo) = withdrawal(pool, usdc(1_000), 31);
        let PayoutKind::Withdrawal(w) = kind else {
            unreachable!()
        };
        (kind, undo, w.payout_amount().unwrap(), None)
    } else {
        let (kind, undo) = icp_swap(usdc(100));
        (
            kind,
            undo,
            TokenAmount::from(100_000_000_u64 - 60_000),
            Some(usdc(100)),
        )
    };
    let id = open(pool, kind, undo);
    pool.step(PoolStep::PayoutAmountKnown {
        id,
        amount,
        received,
    })
    .unwrap();
    pool.step(PoolStep::PayoutWaiting { id }).unwrap();
    pool.step(signed(id, order(30))).unwrap();
    pool.step(PoolStep::PayoutReverted { id, block: None })
        .unwrap();
    pool.step(stopped(id)).unwrap();
    id
}

/// The review's finding (`resolve_payout`, Jeff 2026-10-23): a payout stopped for a human
/// was locked for good. A controller marks it paid (its order ran after all): its lines end
/// exactly where a paid payout's do, once.
#[test]
fn a_stopped_payout_marked_paid_books_its_paid_line_once() {
    use crate::pool::payout::PayoutResolution::MarkPaid;
    for withdrawing in [false, true] {
        let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x5e, 1);
        let id = stopped_after_its_revert(&mut pool, withdrawing);
        // where the same payout paid at once would end
        let mut straight = with_base(funded(usdc(1_000)), usdc(5_000), 0x5e, 1);
        let other = {
            let (kind, undo, amount, received) = if withdrawing {
                let (kind, undo) = withdrawal(&straight, usdc(1_000), 31);
                let PayoutKind::Withdrawal(w) = kind else {
                    unreachable!()
                };
                (kind, undo, w.payout_amount().unwrap(), None)
            } else {
                let (kind, undo) = icp_swap(usdc(100));
                (
                    kind,
                    undo,
                    TokenAmount::from(100_000_000_u64 - 60_000),
                    Some(usdc(100)),
                )
            };
            let id = open(&mut straight, kind, undo);
            straight
                .step(PoolStep::PayoutAmountKnown {
                    id,
                    amount,
                    received,
                })
                .unwrap();
            straight.step(PoolStep::PayoutWaiting { id }).unwrap();
            straight.step(signed(id, order(30))).unwrap();
            straight.step(paid(id, None)).unwrap();
            id
        };
        assert_eq!(other, id);
        pool.step(resolved(id, MarkPaid)).unwrap();
        assert_eq!(status(&pool, id), PayoutStatus::Paid, "{withdrawing}");
        assert_eq!(pool.ledger.pockets, straight.ledger.pockets);
        assert_eq!(pool.ledger.owed, straight.ledger.owed);
        assert_eq!(
            pool.ledger.lines().fees_base,
            straight.ledger.lines().fees_base
        );
        assert_eq!(
            pool.ledger.lines().fees_icp,
            straight.ledger.lines().fees_icp
        );
        assert!(pool.ledger.lines().open.is_empty());
        // once
        assert!(pool.step(resolved(id, MarkPaid)).is_err());
        assert!(pool
            .step(resolved(id, crate::pool::payout::PayoutResolution::Refund))
            .is_err());
    }
}

/// A controller refunds a stopped ICP swap: it is back on its undo, its refund asked next
/// under the instant the door chose; its undo then leaves every line where it was.
#[test]
fn a_stopped_icp_swap_refunded_goes_back_on_its_undo() {
    use crate::pool::payout::PayoutResolution::Refund;
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x5f, 1);
    let before = pool.ledger.clone();
    let id = stopped_after_its_revert(&mut pool, false);
    assert!(pool.ledger.lines().open.is_empty());
    pool.step(resolved(id, Refund)).unwrap();
    assert!(matches!(status(&pool, id), PayoutStatus::Undoing(_)));
    assert_eq!(pool.payouts[&id].undoing_at, Some(Timestamp::from_nanos(5)));
    assert!(pool.ledger.lines().open.contains(&id));
    assert!(pool.step(resolved(id, Refund)).is_err());
    pool.step(PoolStep::PayoutUndone {
        id,
        why: "refunded by a controller".to_string(),
        block: Some(16),
    })
    .unwrap();
    assert_eq!(pool.ledger.pockets, before.pockets);
    assert_eq!(pool.ledger.owed, before.owed);
    assert_eq!(pool.ledger.lines().fees_icp, TokenAmount::ZERO);
}

/// A controller refunds a stopped withdrawal: its shares are minted back with its undo.
#[test]
fn a_stopped_withdrawal_refunded_is_reminted() {
    use crate::pool::payout::PayoutResolution::Refund;
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x60, 1);
    let before = pool.ledger.clone();
    let shares = pool.shares_of_evm(staker());
    let id = stopped_after_its_revert(&mut pool, true);
    pool.step(resolved(id, Refund)).unwrap();
    pool.step(PoolStep::PayoutUndone {
        id,
        why: "refunded by a controller".to_string(),
        block: None,
    })
    .unwrap();
    assert_eq!(pool.ledger.pockets, before.pockets);
    assert_eq!(pool.ledger.owed, before.owed);
    assert_eq!(pool.ledger.total_shares, before.total_shares);
    assert_eq!(pool.shares_of_evm(staker()), shares);
}

/// Only a payout stopped for a human is resolved; only one whose order was signed, and whose
/// Eco intent was not read unfilled, can be marked paid.
#[test]
fn only_a_stopped_payout_is_resolved_and_only_a_signed_one_marked_paid() {
    use crate::pool::payout::PayoutResolution::{MarkPaid, Refund};
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x61, 1);
    // waiting, not stopped
    let (kind, undo) = icp_swap(usdc(100));
    let id = open(&mut pool, kind, undo);
    for resolution in [Refund, MarkPaid] {
        assert!(matches!(
            pool.step(resolved(id, resolution)),
            Err(PoolStepError::PayoutNotFrom { .. })
        ));
    }
    // stopped before its amount was known: never signed, nothing paid
    pool.step(stopped(id)).unwrap();
    assert!(matches!(
        pool.step(resolved(id, MarkPaid)),
        Err(PoolStepError::Terms(_))
    ));
    pool.step(resolved(id, Refund)).unwrap();
    // an unfilled Eco payout whose refund stopped: its money was never delivered
    let id = delivering(&mut pool, false);
    pool.step(unfilled(id)).unwrap();
    pool.step(PoolStep::PayoutUndoing {
        id,
        why: "unfilled".to_string(),
    })
    .unwrap();
    pool.step(stopped(id)).unwrap();
    assert!(matches!(
        pool.step(resolved(id, MarkPaid)),
        Err(PoolStepError::Terms(_))
    ));
}

/// CR-08's payouts held for a human before they started are deposits paid on ICP, which
/// `resolve_payout` never reaches. A payout from the Base pocket is stopped only once it
/// started (its pull out, its legs, its undo, its revert), never queued, known or waiting;
/// one stopped before its amount was known booked nothing, and its refund leaves every line
/// exactly as it was.
#[test]
fn a_base_payout_stopped_before_its_amount_is_known_resolves_with_every_line_as_it_was() {
    use crate::pool::payout::PayoutResolution::Refund;
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x62, 1);
    // never stopped while known, queued or waiting
    let (kind, undo) = withdrawal(&pool, usdc(1_000), 41);
    let PayoutKind::Withdrawal(w) = kind else {
        unreachable!()
    };
    let known = open(&mut pool, kind, undo);
    pool.step(PoolStep::PayoutAmountKnown {
        id: known,
        amount: w.payout_amount().unwrap(),
        received: None,
    })
    .unwrap();
    assert!(pool.step(stopped(known)).is_err());
    pool.step(PoolStep::PayoutQueued { id: known }).unwrap();
    assert!(pool.step(stopped(known)).is_err());
    pool.step(PoolStep::PayoutUndone {
        id: known,
        why: "past its deadline".to_string(),
        block: None,
    })
    .unwrap();
    // an ICP swap stopped with its pull's outcome unknown: nothing booked
    let before = pool.ledger.clone();
    let (kind, undo) = icp_swap(usdc(100));
    let id = open(&mut pool, kind, undo);
    pool.step(stopped(id)).unwrap();
    pool.step(resolved(id, Refund)).unwrap();
    pool.step(PoolStep::PayoutUndone {
        id,
        why: crate::pool::payout::REFUNDED.to_string(),
        block: Some(17),
    })
    .unwrap();
    assert_eq!(pool.ledger.pockets, before.pockets);
    assert_eq!(pool.ledger.owed, before.owed);
    assert_eq!(pool.ledger.lines().queue_len, 0);
    assert_eq!(pool.ledger.lines().fees_icp, before.lines().fees_icp);
}

/// The review (2026-10-23): a planned opening refused for the Base pocket reports the line it
/// checked, the pocket's free USDC, not what is left of it behind the queue.
#[test]
fn a_planned_open_refused_reports_the_free_line_it_checked() {
    let token = candid::Principal::from_slice(&[0x31; 10]);
    let pool = with_base(funded(usdc(1_000)), usdc(100), 0x63, 1);
    let mut pool = with_icp_for_staker(pool, usdc(3_000));
    // a withdrawal the pocket cannot cover queues
    let (kind, undo) = withdrawal(&pool, usdc(1_000), 51);
    let PayoutKind::Withdrawal(w) = kind else {
        unreachable!()
    };
    let queued = open(&mut pool, kind, undo);
    pool.step(PoolStep::PayoutAmountKnown {
        id: queued,
        amount: w.payout_amount().unwrap(),
        received: None,
    })
    .unwrap();
    pool.step(PoolStep::PayoutQueued { id: queued }).unwrap();
    assert!(pool.ledger.lines().queued > TokenAmount::ZERO);
    let free = pool.ledger.pockets.base.free;
    assert!(matches!(
        open_planned(&mut pool, planned_swap(token, usdc(1), usdc(10)), plan_for(usdc(10))),
        Err(PoolStepError::BaseShort { free: reported, .. }) if reported == free
    ));
}

fn fit_waited(id: u64) -> PoolStep {
    PoolStep::PayoutFitWaited {
        id,
        why: "the scaler's read: Unreachable".to_string(),
    }
}

/// The review (2026-10-23): a planned payout's plan is tried at most three times in all,
/// each try that waits counted in the payout; only while it waits with its plan, never
/// signed; and a try moves no line.
#[test]
fn a_plan_is_tried_at_most_three_times() {
    let token = candid::Principal::from_slice(&[0x31; 10]);
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x64, 1);
    let id = open_planned(
        &mut pool,
        planned_swap(token, usdc(1), usdc(10)),
        plan_for(usdc(10)),
    )
    .unwrap();
    // not before it waits
    assert!(pool.step(fit_waited(id)).is_err());
    let received = usdc(10);
    let amount = crate::pool::plan::payout_of(
        pool.ledger.settings.as_ref().unwrap(),
        received,
        TokenAmount::from(50_000_u32),
    )
    .unwrap();
    pool.step(PoolStep::PayoutAmountKnown {
        id,
        amount,
        received: Some(received),
    })
    .unwrap();
    pool.step(PoolStep::PayoutWaiting { id }).unwrap();
    let before = pool.ledger.clone();
    for tries in 1..=crate::pool::payout::MAX_FIT_TRIES {
        pool.step(fit_waited(id)).unwrap();
        assert_eq!(pool.payouts[&id].fit_tries, Some(tries));
    }
    assert!(pool.step(fit_waited(id)).is_err());
    assert_eq!(pool.ledger, before);
    // a payout with no plan is never tried
    let (kind, undo) = withdrawal(&pool, usdc(1_000), 61);
    let other = open(&mut pool, kind, undo);
    assert!(pool.step(fit_waited(other)).is_err());
}

/// The review (2026-10-23): a fill read too early is noted on the delivering payout only;
/// nothing moves.
#[test]
fn a_fill_read_too_early_is_noted_on_a_delivering_payout_only() {
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x65, 1);
    let id = delivering(&mut pool, false);
    let before = pool.ledger.clone();
    pool.step(PoolStep::PayoutFillEarly { id }).unwrap();
    assert_eq!(
        pool.payouts[&id].fill_early_at,
        Some(Timestamp::from_nanos(1))
    );
    assert_eq!(pool.ledger, before);
    pool.step(PoolStep::PayoutDelivered {
        id,
        block: BlockNumber::new(35),
    })
    .unwrap();
    assert!(pool.step(PoolStep::PayoutFillEarly { id }).is_err());
}

/// What a ck swap holds: 100 USDC made, 0.67 network fee, 99.33 held and owed.
const CK_RECEIVED: u64 = 100_000_000;
const CK_NETWORK_FEE: u64 = 670_000;
const CK_HOLD: u64 = CK_RECEIVED - CK_NETWORK_FEE;
/// The ledger's fee in `settings_with_fee`.
const CK_FEE: u64 = 10_000;
const CK_BURN: u64 = CK_HOLD - 2 * CK_FEE;

/// A pool whose lines a double subtraction would show on: ICP stake on `free`, a Base payout
/// in flight, and another swap's ckUSDC reserved.
fn pool_with_live_lines() -> (Pool, u64, u64) {
    let mut pool = with_base(funded(usdc(1_000)), usdc(500), 9, 90);
    pool.step(PoolStep::PayoutSettingsSet {
        settings: PayoutSettings {
            ck: Some(CkSettings {
                open: true,
                min_network_fee: TokenAmount::from(CK_NETWORK_FEE),
                ck_swap_fee_allowance: TokenAmount::from(1_u8),
            }),
            ..PayoutSettings::default()
        },
    })
    .unwrap();
    // a planless swap paying from Base, reserved on ICP and in flight on Base
    let (kind, undo) = icp_swap(usdc(50));
    let live = open(&mut pool, kind, undo);
    pool.step(PoolStep::PayoutPulled {
        id: live,
        block: 1,
        attempt: None,
    })
    .unwrap();
    pool.step(PoolStep::PayoutAmountKnown {
        id: live,
        amount: usdc(50).checked_sub(TokenAmount::from(60_000_u32)).unwrap(),
        received: Some(usdc(50)),
    })
    .unwrap();
    pool.step(PoolStep::PayoutWaiting { id: live }).unwrap();
    pool.step(signed(live, order(1))).unwrap();
    let ck = ck_known(&mut pool);
    (pool, live, ck)
}

/// A ck swap with its amount known.
fn ck_known(pool: &mut Pool) -> u64 {
    let swap = IcpSwapTerms {
        token_in: candid::Principal::from_slice(&[0x31; 10]),
        amount_in: TokenAmount::from(CK_RECEIVED),
        from: recipient(5),
        min_usdc: TokenAmount::from(CK_RECEIVED),
        premium: TokenAmount::ZERO,
        network_fee: TokenAmount::from(CK_NETWORK_FEE),
        refund_to: recipient(6),
        slippage_bps: None,
        planned: None,
    };
    let id = pool.ledger.lines().next_id;
    pool.step(PoolStep::PayoutOpened {
        id,
        kind: Box::new(PayoutKind::IcpSwap(swap)),
        terms: PayoutTerms {
            min_out: TokenAmount::from(CK_BURN),
            ..terms()
        },
        undo: Undo::Refund { to: swap.refund_to },
        plan: None,
        ck: Flag(true),
    })
    .unwrap();
    pool.step(PoolStep::PayoutPulled {
        id,
        block: 2,
        attempt: None,
    })
    .unwrap();
    pool.step(PoolStep::PayoutAmountKnown {
        id,
        amount: TokenAmount::from(CK_HOLD),
        received: Some(TokenAmount::from(CK_RECEIVED)),
    })
    .unwrap();
    id
}

fn withdrawing(pool: &mut Pool, id: u64) {
    pool.step(PoolStep::PayoutCkWithdrawing {
        id,
        created_at: Timestamp::from_nanos(9),
        amount: TokenAmount::from(CK_BURN),
        fee: TokenAmount::from(CK_FEE),
    })
    .unwrap();
}

/// Every line the ck steps must leave alone, and those they move.
#[derive(Debug, PartialEq, Eq)]
struct Lines {
    icp_free: TokenAmount,
    icp_reserved: TokenAmount,
    base: crate::pool::Pocket,
    owed: TokenAmount,
    fees_icp: TokenAmount,
    assets: TokenAmount,
}

fn lines(pool: &Pool) -> Lines {
    Lines {
        icp_free: pool.ledger.pockets.icp.free,
        icp_reserved: pool.ledger.pockets.icp.reserved,
        base: pool.ledger.pockets.base,
        owed: pool.ledger.owed,
        fees_icp: pool.ledger.lines().fees_icp,
        assets: pool.ledger.total_assets(),
    }
}

/// F6: its withdrawal takes its hold off `icp.reserved` and `owed`, once and only its own, and
/// the fee line keeps the whole network fee; another swap's reserve and the Base pocket's
/// flight stand. A landing moves nothing more.
#[test]
fn a_ck_withdrawal_takes_its_hold_alone_and_a_landing_moves_nothing() {
    let (mut pool, _, id) = pool_with_live_lines();
    let before = lines(&pool);
    withdrawing(&mut pool, id);
    let after = lines(&pool);
    let hold = TokenAmount::from(CK_HOLD);
    assert_eq!(
        after.icp_reserved,
        before.icp_reserved.checked_sub(hold).unwrap()
    );
    assert_eq!(after.owed, before.owed.checked_sub(hold).unwrap());
    assert_eq!(after.fees_icp, before.fees_icp);
    assert_eq!(after.icp_free, before.icp_free);
    assert_eq!(after.base, before.base);
    assert_eq!(after.assets, before.assets);
    pool.step(PoolStep::PayoutCkWithdrawn {
        id,
        withdrawal_id: 12,
    })
    .unwrap();
    pool.step(PoolStep::PayoutCkLanded {
        id,
        tx_hash: TxHash::new([7; 32]),
        by_controller: false,
    })
    .unwrap();
    assert_eq!(lines(&pool), after);
    assert_eq!(pool.payouts[&id].status, PayoutStatus::Paid);
    assert!(!pool.ledger.lines().open.contains(&id));
}

/// A reimbursement adds back exactly what the withdrawal took, and its undo takes it once: no
/// other reserve pays for it, and the network fee stays.
#[test]
fn a_reimbursed_ck_withdrawal_undoes_once_and_keeps_the_network_fee() {
    let (mut pool, _, id) = pool_with_live_lines();
    let known = lines(&pool);
    withdrawing(&mut pool, id);
    pool.step(PoolStep::PayoutCkWithdrawn {
        id,
        withdrawal_id: 12,
    })
    .unwrap();
    let gone = lines(&pool);
    pool.step(PoolStep::PayoutCkReimbursed {
        id,
        left: TokenAmount::from(CK_BURN),
        block: Some(77),
        burned: true,
    })
    .unwrap();
    assert_eq!(lines(&pool), known);
    assert!(matches!(pool.payouts[&id].status, PayoutStatus::Undoing(_)));
    pool.step(PoolStep::PayoutUndone {
        id,
        why: "refunded".to_string(),
        block: Some(5),
    })
    .unwrap();
    assert_eq!(lines(&pool), gone);
    // what the user gets: the burn less the way back's fee and the refund's own
    assert_eq!(
        pool.payouts[&id].ck_refundable(),
        Some(TokenAmount::from(CK_BURN - CK_FEE))
    );
}

/// Nothing burned: the same, and the network fee goes back with the refund.
#[test]
fn a_ck_withdrawal_that_burned_nothing_gives_the_network_fee_back() {
    let (mut pool, _, id) = pool_with_live_lines();
    withdrawing(&mut pool, id);
    let gone = lines(&pool);
    pool.step(PoolStep::PayoutCkReimbursed {
        id,
        left: TokenAmount::from(CK_BURN),
        block: None,
        burned: false,
    })
    .unwrap();
    pool.step(PoolStep::PayoutUndone {
        id,
        why: "refunded".to_string(),
        block: Some(5),
    })
    .unwrap();
    let done = lines(&pool);
    assert_eq!(
        done.fees_icp,
        gone.fees_icp
            .checked_sub(TokenAmount::from(CK_NETWORK_FEE))
            .unwrap()
    );
    assert_eq!(done.icp_reserved, gone.icp_reserved);
    assert_eq!(done.owed, gone.owed);
    assert_eq!(
        pool.payouts[&id].ck_refundable(),
        Some(TokenAmount::from(CK_BURN - CK_FEE + CK_NETWORK_FEE))
    );
}

/// None of what reaches the Base pocket reaches a ck swap, nor any undo past its withdrawal,
/// and a withdrawal burns its hold less both ledger fees and nothing else.
#[test]
fn a_ck_swap_refuses_every_base_step_and_any_undo_past_its_withdrawal() {
    let (mut pool, _, id) = pool_with_live_lines();
    for step in [
        PoolStep::PayoutQueued { id },
        PoolStep::PayoutWaiting { id },
    ] {
        assert!(pool.step(step).is_err());
    }
    for (amount, fee) in [
        (CK_BURN + 1, CK_FEE),
        (CK_BURN - 1, CK_FEE),
        (CK_BURN, CK_FEE - 1),
    ] {
        assert!(pool
            .step(PoolStep::PayoutCkWithdrawing {
                id,
                created_at: Timestamp::from_nanos(9),
                amount: TokenAmount::from(amount),
                fee: TokenAmount::from(fee),
            })
            .is_err());
    }
    // nothing burned past the start: a reimbursement of a burn that was never recorded
    assert!(pool
        .step(PoolStep::PayoutCkReimbursed {
            id,
            left: TokenAmount::ZERO,
            block: None,
            burned: false,
        })
        .is_err());
    withdrawing(&mut pool, id);
    for step in [
        PoolStep::PayoutUndoing {
            id,
            why: "late".to_string(),
        },
        PoolStep::PayoutUndone {
            id,
            why: "late".to_string(),
            block: None,
        },
        PoolStep::PayoutCkReimbursed {
            id,
            left: TokenAmount::ZERO,
            block: None,
            burned: true,
        },
    ] {
        assert!(pool.step(step).is_err());
    }
    pool.step(PoolStep::PayoutCkWithdrawn {
        id,
        withdrawal_id: 12,
    })
    .unwrap();
    for step in [
        PoolStep::PayoutUndoing {
            id,
            why: "late".to_string(),
        },
        PoolStep::PayoutUndone {
            id,
            why: "late".to_string(),
            block: None,
        },
        PoolStep::PayoutStopped {
            id,
            why: "stop".to_string(),
        },
        PoolStep::PayoutCkReimbursed {
            id,
            left: TokenAmount::ZERO,
            block: None,
            burned: false,
        },
    ] {
        assert!(pool.step(step).is_err());
    }
}

/// F9: a stopped withdrawal is refunded by no controller until a proof brings its lines up.
#[test]
fn a_stopped_ck_withdrawal_refuses_a_refund_and_only_goes_on() {
    let (mut pool, _, id) = pool_with_live_lines();
    withdrawing(&mut pool, id);
    pool.step(PoolStep::PayoutStopped {
        id,
        why: "short".to_string(),
    })
    .unwrap();
    assert!(!pool.ledger.lines().open.contains(&id));
    let held = lines(&pool);
    for resolution in [PayoutResolution::Refund, PayoutResolution::MarkPaid] {
        assert!(pool
            .step(PoolStep::PayoutResolved {
                id,
                resolution,
                refund_at: None,
            })
            .is_err());
    }
    pool.step(PoolStep::PayoutResolved {
        id,
        resolution: PayoutResolution::Retry,
        refund_at: None,
    })
    .unwrap();
    assert_eq!(pool.payouts[&id].status, PayoutStatus::CkWithdrawing);
    assert!(pool.ledger.lines().open.contains(&id));
    assert_eq!(lines(&pool), held);
}

/// F3 at the fold: a ck swap's floor pays `min_out`, the network fee and both ledger fees.
#[test]
fn a_ck_swap_opens_only_with_a_floor_that_pays_its_minimum() {
    let (mut pool, _, _) = pool_with_live_lines();
    let swap = |min_usdc: u64, premium: u64| IcpSwapTerms {
        token_in: candid::Principal::from_slice(&[0x31; 10]),
        amount_in: TokenAmount::from(CK_RECEIVED),
        from: recipient(5),
        min_usdc: TokenAmount::from(min_usdc),
        premium: TokenAmount::from(premium),
        network_fee: TokenAmount::from(CK_NETWORK_FEE),
        refund_to: recipient(6),
        slippage_bps: None,
        planned: None,
    };
    let opened = |pool: &mut Pool, terms: IcpSwapTerms| {
        let id = pool.ledger.lines().next_id;
        pool.step(PoolStep::PayoutOpened {
            id,
            kind: Box::new(PayoutKind::IcpSwap(terms)),
            terms: PayoutTerms {
                min_out: TokenAmount::from(CK_BURN),
                ..self::terms()
            },
            undo: Undo::Refund {
                to: terms.refund_to,
            },
            plan: None,
            ck: Flag(true),
        })
    };
    assert!(opened(&mut pool, swap(CK_RECEIVED - 1, 0)).is_err());
    assert!(opened(&mut pool, swap(CK_RECEIVED, 1)).is_err());
    assert!(opened(&mut pool, swap(CK_RECEIVED, 0)).is_ok());
}

/// An order whose one step deposits on Across: what makes a signed payout's USDC out on
/// Across.
fn across_order(id: u8) -> PinnedOrder {
    use crate::swapic::across::SWAP_AND_BRIDGE;
    use alloy_primitives::{Address, U256};
    let mut data = SWAP_AND_BRIDGE.to_vec();
    data.extend_from_slice(&[id; 32]);
    let order = crate::swapic::Order {
        r#ref: [id; 32].into(),
        payer: Address::repeat_byte(0x8f),
        tokenIn: Address::repeat_byte(0x83),
        amountIn: U256::from(1u8),
        deadline: U256::from(1_800_000_000u64),
        steps: vec![crate::swapic::Step {
            target: Address::repeat_byte(0x97),
            data: data.into(),
            token: Address::repeat_byte(0x83),
            min: U256::from(1u8),
            writes: Vec::new(),
        }],
        payout: crate::swapic::Payout {
            token: Address::ZERO,
            recipient: Address::ZERO,
            minOut: U256::ZERO,
        },
        memo: Vec::new().into(),
    };
    PinnedOrder {
        order_id: [id; 32],
        order: crate::swapic::encode_order(&order),
        gas_limit: 400_000,
        deadline_s: 1_800_000_000,
    }
}

/// An Across deposit of `input` (the payout's amount and any gift with it), its fill deadline
/// `deadline`.
fn across_out(input: TokenAmount, deadline: u32) -> crate::pool::AcrossOut {
    crate::pool::AcrossOut {
        destination: ChainId::BSC,
        relay: crate::swapic::across::RelayData {
            depositor: [0x8f; 32],
            recipient: [0x0f; 32],
            exclusive_relayer: [0; 32],
            input_token: [0x83; 32],
            output_token: [0x8a; 32],
            input_amount: input,
            output_amount: input,
            origin_chain_id: ChainId::BASE,
            deposit_id: TokenAmount::from(u64::from(deadline)),
            fill_deadline: deadline,
            exclusivity_deadline: 0,
            message: Vec::new(),
        },
        deposit_time: u64::from(deadline) - 1_200,
    }
}

fn across_paid(id: u64, out: crate::pool::AcrossOut) -> PoolStep {
    PoolStep::PayoutPaid {
        id,
        tx_hash: TxHash::new([0x77; 32]),
        block: BlockNumber::new(30),
        intent: None,
        across: Some(Box::new(out)),
    }
}

/// `pool` with an ICP swap of 100 ckUSDC signed with an Across order (`tag` its order's
/// bytes): its id and amount.
fn across_signed(pool: &mut Pool, tag: u8) -> (u64, TokenAmount) {
    across_cap(pool, usdc(1_000_000));
    let (kind, undo) = icp_swap(usdc(100));
    let amount = TokenAmount::from(100_000_000_u64 - 60_000);
    let id = open(pool, kind, undo);
    pool.step(PoolStep::PayoutAmountKnown {
        id,
        amount,
        received: Some(usdc(100)),
    })
    .unwrap();
    pool.step(PoolStep::PayoutWaiting { id }).unwrap();
    pool.step(signed(id, across_order(tag))).unwrap();
    (id, amount)
}

/// `pool`'s payout settings with the Across in-flight cap `cap`, where it holds none yet.
fn across_cap(pool: &mut Pool, cap: TokenAmount) {
    let settings = pool.ledger.lines().settings.unwrap_or_default();
    if settings.across_in_flight_max.is_none() {
        pool.step(PoolStep::PayoutSettingsSet {
            settings: PayoutSettings {
                across_in_flight_max: Some(cap),
                ..settings
            },
        })
        .unwrap();
    }
}

/// An ICP swap of 100 ckUSDC in `pool`, waiting for its order: its id and amount.
fn across_waiting(pool: &mut Pool) -> (u64, TokenAmount) {
    let (kind, undo) = icp_swap(usdc(100));
    let amount = TokenAmount::from(100_000_000_u64 - 60_000);
    let id = open(pool, kind, undo);
    pool.step(PoolStep::PayoutAmountKnown {
        id,
        amount,
        received: Some(usdc(100)),
    })
    .unwrap();
    pool.step(PoolStep::PayoutWaiting { id }).unwrap();
    (id, amount)
}

/// D16, held in the fold: two Across payouts signed at once never both pass the cap on one
/// old total; the one refused waits on, its USDC still reserved, and signs once the first is
/// no longer out.
#[test]
fn the_across_cap_is_held_where_a_payout_is_signed() {
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x64, 1);
    // a cap for one payout and a half
    across_cap(&mut pool, usdc(150));
    let (first, _) = across_waiting(&mut pool);
    let (second, amount) = across_waiting(&mut pool);
    pool.step(signed(first, across_order(0x45))).unwrap();
    let before = pool.ledger.clone();
    assert_eq!(
        pool.step(signed(second, across_order(0x46))),
        Err(PoolStepError::Terms(
            "the Across payouts in flight would pass their cap"
        ))
    );
    assert_eq!(pool.ledger, before);
    assert_eq!(status(&pool, second), PayoutStatus::Waiting);
    // an order with no Across step is not held to it
    pool.step(signed(second, order(47))).unwrap();
    // no cap set: no Across payout is signed
    let mut uncapped = with_base(funded(usdc(1_000)), usdc(5_000), 0x65, 1);
    let (id, _) = across_waiting(&mut uncapped);
    assert!(uncapped.step(signed(id, across_order(0x48))).is_err());
    // once the first is no longer out, the next one fits
    pool.step(PoolStep::PayoutReverted {
        id: first,
        block: None,
    })
    .unwrap();
    let (third, _) = across_waiting(&mut pool);
    assert!(amount <= usdc(150));
    pool.step(signed(third, across_order(0x49))).unwrap();
}

fn across_refunded(
    refunded: Vec<u64>,
    amount: TokenAmount,
    surplus: TokenAmount,
    log: u64,
) -> PoolStep {
    PoolStep::AcrossRefunded {
        credit: crate::pool::CreditKey {
            chain: ChainId::BASE,
            tx: TxHash::new([0xa2; 32]),
            log_index: log,
        },
        amount,
        block: BlockNumber::new(41),
        refunded,
        surplus,
    }
}

/// BSC design 6.2.7: a payout signed with an Across order is out on Across from its signature;
/// paid, it delivers with its deposit, every line as it was; found filled, it is paid and no
/// longer out.
#[test]
fn an_across_payout_is_out_from_its_signature_and_delivering_until_its_fill_is_read() {
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x61, 1);
    let (id, amount) = across_signed(&mut pool, 0x40);
    assert!(pool.ledger.lines().across_owed.contains(&id));
    let signed_ledger = pool.ledger.clone();
    // an Across order is paid with its deposit, and nothing else is
    assert_eq!(pool.step(paid(id, None)), Err(PoolStepError::Mismatch));
    let out = across_out(amount, 2_000);
    pool.step(across_paid(id, out.clone())).unwrap();
    assert_eq!(status(&pool, id), PayoutStatus::Delivering);
    assert_eq!(pool.payouts[&id].across, Some(out.clone()));
    assert_eq!(pool.ledger.pockets, signed_ledger.pockets);
    pool.step(PoolStep::PayoutDelivered {
        id,
        block: BlockNumber::new(33),
    })
    .unwrap();
    assert_eq!(status(&pool, id), PayoutStatus::Paid);
    assert!(!pool.ledger.lines().across_owed.contains(&id));
    assert_eq!(pool.ledger.pockets.base.in_flight, TokenAmount::ZERO);
    // a payout with no Across order is never paid with a deposit
    let (kind, undo) = icp_swap(usdc(100));
    let other = open(&mut pool, kind, undo);
    pool.step(PoolStep::PayoutAmountKnown {
        id: other,
        amount,
        received: Some(usdc(100)),
    })
    .unwrap();
    pool.step(PoolStep::PayoutWaiting { id: other }).unwrap();
    pool.step(signed(other, order(41))).unwrap();
    assert!(!pool.ledger.lines().across_owed.contains(&other));
    assert_eq!(
        pool.step(across_paid(other, out)),
        Err(PoolStepError::Mismatch)
    );
}

/// A reverted Across payout is no longer out: its USDC is reserved again for its undo.
#[test]
fn a_reverted_across_payout_is_no_longer_out() {
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x62, 1);
    let (id, _) = across_signed(&mut pool, 0x42);
    pool.step(PoolStep::PayoutReverted { id, block: None })
        .unwrap();
    assert!(!pool.ledger.lines().across_owed.contains(&id));
}

/// D9: an Across refund credits the payouts it pays back, each its whole deposit (a gift
/// included), and the rest is the canister's surplus; the pool ends where it began. Read
/// unfilled, a payout is NOT undone (Jeff, 2026-11-09: the user waits, the pool never fronts
/// it): no undo is admitted and no ckUSDC moves until Across's refund of it is credited, and
/// the credit begins its undo in the same step, once.
#[test]
fn an_across_refund_credits_its_payouts_and_books_the_rest_as_surplus() {
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x63, 1);
    let before = pool.ledger.clone();
    let (first, amount) = across_signed(&mut pool, 0x43);
    let (second, _) = across_signed(&mut pool, 0x44);
    // the first deposit carried a 1 unit gift a stranger left in the SwapProxy
    let gifted = amount.checked_add(TokenAmount::from(1_u8)).unwrap();
    pool.step(across_paid(first, across_out(gifted, 2_000)))
        .unwrap();
    pool.step(across_paid(second, across_out(amount, 2_100)))
        .unwrap();
    let why = || "the transfer to BNB Chain didn't go through".to_string();
    for id in [first, second] {
        pool.step(unfilled(id)).unwrap();
        // no undo before Across's refund is credited: the user's ckUSDC stays held
        let held = pool.ledger.clone();
        let refund_first = Err(PoolStepError::Terms(
            "an unfilled Across payout is undone only once Across's refund of it is credited",
        ));
        assert_eq!(
            pool.step(PoolStep::PayoutUndoing { id, why: why() }),
            refund_first
        );
        assert_eq!(
            pool.step(PoolStep::PayoutUndone {
                id,
                why: why(),
                block: Some(14),
            }),
            refund_first
        );
        assert_eq!(pool.ledger, held);
        assert_eq!(status(&pool, id), PayoutStatus::Unfilled);
        never_paid_again(&mut pool, id);
    }
    assert_eq!(pool.ledger.lines().across_owed.0.len(), 2);
    // a refund of both deposits and a stranger's 5 units: the surplus is what is not the pool's
    let total = gifted
        .checked_add(amount)
        .unwrap()
        .checked_add(TokenAmount::from(5_u8))
        .unwrap();
    let surplus = TokenAmount::from(6_u8);
    // the surplus must be exactly the rest, the deposits within the refund, each once
    assert!(pool
        .step(across_refunded(
            vec![first, second],
            total,
            TokenAmount::from(5_u8),
            1
        ))
        .is_err());
    assert!(pool
        .step(across_refunded(vec![first, first], total, surplus, 1))
        .is_err());
    assert!(pool
        .step(across_refunded(
            vec![first, second],
            amount,
            TokenAmount::ZERO,
            1
        ))
        .is_err());
    pool.step(across_refunded(vec![first, second], total, surplus, 1))
        .unwrap();
    for id in [first, second] {
        assert_eq!(
            pool.payouts[&id].reclaim,
            Some(crate::pool::payout::Reclaim::Credited)
        );
        // the credit began its undo, once: no second one
        assert_eq!(status(&pool, id), PayoutStatus::Undoing(why()));
        assert!(pool.step(PoolStep::PayoutUndoing { id, why: why() }).is_err());
        never_paid_again(&mut pool, id);
        // its ckUSDC back to the user
        pool.step(PoolStep::PayoutUndone {
            id,
            why: why(),
            block: Some(14),
        })
        .unwrap();
    }
    assert_eq!(pool.ledger.lines().across_owed.0.len(), 0);
    // credited once
    assert!(pool.step(across_refunded(vec![], total, total, 1)).is_err());
    assert_eq!(pool.ledger.pockets, before.pockets);
    assert_eq!(pool.ledger.owed, before.owed);
    // and a refund of nobody's: all of it surplus
    pool.step(across_refunded(
        vec![],
        TokenAmount::from(1_u8),
        TokenAmount::from(1_u8),
        2,
    ))
    .unwrap();
    assert_eq!(pool.ledger.pockets, before.pockets);
}

/// D8: a delivering Across payout whose fill read contradicts itself stops for a human. A
/// controller who finds it unfilled refunds the user and it is owed back as an unfilled one
/// is; one who finds it filled marks it paid from where its USDC went.
#[test]
fn a_stopped_across_payout_resolves_from_where_its_usdc_is() {
    use crate::pool::payout::PayoutResolution::{MarkPaid, Refund};
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x64, 1);
    let before = pool.ledger.clone();
    let (refund, amount) = across_signed(&mut pool, 0x45);
    pool.step(across_paid(refund, across_out(amount, 2_000)))
        .unwrap();
    pool.step(stopped(refund)).unwrap();
    pool.step(resolved(refund, Refund)).unwrap();
    assert_eq!(
        pool.payouts[&refund].reclaim,
        Some(crate::pool::payout::Reclaim::Pending)
    );
    assert_eq!(pool.ledger.pockets.base.in_flight, amount);
    let why = crate::pool::payout::REFUNDED.to_string();
    pool.step(PoolStep::PayoutUndone {
        id: refund,
        why,
        block: Some(15),
    })
    .unwrap();
    pool.step(across_refunded(vec![refund], amount, TokenAmount::ZERO, 3))
        .unwrap();
    assert_eq!(pool.ledger.pockets, before.pockets);
    // filled after all: paid from in flight, once
    let (paid_id, amount) = across_signed(&mut pool, 0x46);
    pool.step(across_paid(paid_id, across_out(amount, 2_200)))
        .unwrap();
    pool.step(stopped(paid_id)).unwrap();
    pool.step(resolved(paid_id, MarkPaid)).unwrap();
    assert_eq!(status(&pool, paid_id), PayoutStatus::Paid);
    assert_eq!(pool.ledger.pockets.base.in_flight, TokenAmount::ZERO);
    assert!(!pool.ledger.lines().across_owed.contains(&paid_id));
    assert!(pool.step(resolved(paid_id, MarkPaid)).is_err());
    // a payout signed with no Across order never stops from its signature
    let (kind, undo) = icp_swap(usdc(100));
    let other = open(&mut pool, kind, undo);
    pool.step(PoolStep::PayoutAmountKnown {
        id: other,
        amount,
        received: Some(usdc(100)),
    })
    .unwrap();
    pool.step(PoolStep::PayoutWaiting { id: other }).unwrap();
    pool.step(signed(other, order(47))).unwrap();
    assert!(pool.step(stopped(other)).is_err());
}

/// An Across payout stopped because its receipt showed none of the canister's deposits is
/// never refunded: its USDC is out on Across, and with no deposit read Across's refund of it
/// could never be credited to it, so the pool would count it in flight for good while the user
/// had their ckUSDC back. Marked paid once its fill is found. Before, the refund went through.
#[test]
fn an_across_payout_whose_deposit_was_never_read_is_not_refunded() {
    use crate::pool::payout::PayoutResolution::{MarkPaid, Refund};
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x64, 1);
    let (id, amount) = across_signed(&mut pool, 0x47);
    pool.step(stopped(id)).unwrap();
    let before = pool.ledger.clone();
    assert!(matches!(
        pool.step(resolved(id, Refund)),
        Err(PoolStepError::Terms(why)) if why.contains("cannot be read")
    ));
    assert_eq!(pool.ledger.pockets, before.pockets);
    assert_eq!(pool.ledger.pockets.base.in_flight, amount);
    pool.step(resolved(id, MarkPaid)).unwrap();
    assert_eq!(status(&pool, id), PayoutStatus::Paid);
    assert_eq!(pool.ledger.pockets.base.in_flight, TokenAmount::ZERO);
}

/// K7 of the final review (2026-11-29): an Across payout whose receipt showed none of the
/// canister's deposits, stopped for a human, is refunded and owed back from its signed order's
/// own Across step (its whole amount, after the step's fill deadline), so Across's refund of
/// it is credited to it and the pool is whole again. One whose step cannot be read is never
/// refunded (see `an_across_payout_whose_deposit_was_never_read_is_not_refunded`).
#[test]
fn an_unread_across_deposit_is_owed_back_from_its_signed_step() {
    use crate::pool::payout::PayoutResolution::Refund;
    use alloy_primitives::{Address, U256};
    let mut pool = with_base(funded(usdc(1_000)), usdc(5_000), 0x64, 1);
    let before = pool.ledger.clone();
    across_cap(&mut pool, usdc(1_000_000));
    let (kind, undo) = icp_swap(usdc(100));
    let amount = TokenAmount::from(100_000_000_u64 - 60_000);
    let id = open(&mut pool, kind, undo);
    pool.step(PoolStep::PayoutAmountKnown {
        id,
        amount,
        received: Some(usdc(100)),
    })
    .unwrap();
    pool.step(PoolStep::PayoutWaiting { id }).unwrap();
    // its order's step a real swapAndBridge, fill deadline 1,800,000,600
    let deposit = crate::swapic::across::AcrossDeposit {
        periphery: crate::evm::EvmAddress::new([0x97; 20]),
        spoke_pool: crate::evm::EvmAddress::new([0x4e; 20]),
        input_token: crate::evm::EvmAddress::new([0x83; 20]),
        output_token: crate::evm::EvmAddress::new([0x8a; 20]),
        output_amount: U256::from(99_000_000_000_000_000_000u128),
        min_expected: U256::from(1u8),
        depositor: crate::evm::EvmAddress::new([0x8f; 20]),
        recipient: crate::evm::EvmAddress::new([0x77; 20]),
        destination_chain_id: 56,
        exclusive_relayer: crate::evm::EvmAddress::ZERO,
        quote_timestamp: 1_800_000_000,
        fill_deadline: 1_800_000_600,
        exclusivity: 0,
        message: Vec::new(),
    };
    let mut pinned = across_order(0x48);
    let mut order = crate::swapic::decode_order(&pinned.order).unwrap();
    order.steps[0].data = deposit.calldata().into();
    order.steps[0].target = Address::repeat_byte(0x97);
    pinned.order = crate::swapic::encode_order(&order);
    pool.step(signed(id, pinned)).unwrap();
    pool.step(stopped(id)).unwrap();
    pool.step(resolved(id, Refund)).unwrap();
    assert_eq!(
        pool.payouts[&id].reclaim,
        Some(crate::pool::payout::Reclaim::Pending)
    );
    assert_eq!(
        pool.payouts[&id].across_owed_back(),
        Some((amount, 1_800_000_600))
    );
    pool.step(PoolStep::PayoutUndone {
        id,
        why: crate::pool::payout::REFUNDED.to_string(),
        block: Some(15),
    })
    .unwrap();
    // Across's refund of the deposit is credited to it: the pool whole again
    pool.step(across_refunded(vec![id], amount, TokenAmount::ZERO, 3))
        .unwrap();
    assert_eq!(pool.ledger.pockets, before.pockets);
}
