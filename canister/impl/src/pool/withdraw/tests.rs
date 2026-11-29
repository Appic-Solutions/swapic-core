use super::*;
use crate::storage::events::read_state;
use crate::storage::on_fresh_memory;
use crate::storage::pool::tests::{at, base_stake, funded_pool, usdc};
use crate::storage::pool::{ledger, payout, record_at, shares_of};
use std::collections::BTreeMap;
use types::config::{ChainTable, EvmChain, PerAction};
use types::pool::payout::{PayoutStatus, PayoutTerms};
use types::pool::PayoutSettings;
use types::TokenAmount;

fn key() -> libsecp256k1::SecretKey {
    libsecp256k1::SecretKey::parse(&[0x42; 32]).unwrap()
}

fn address_of(key: &libsecp256k1::SecretKey) -> EvmAddress {
    EvmAddress::from_public_key(&libsecp256k1::PublicKey::from_secret_key(key).serialize())
}

/// `r ++ s ++ v`, `v` 27 or 28, as a wallet signs.
fn sign(digest: [u8; 32], key: &libsecp256k1::SecretKey) -> Vec<u8> {
    let (signature, recovery) = libsecp256k1::sign(&libsecp256k1::Message::parse(&digest), key);
    let mut out = signature.serialize().to_vec();
    out.push(recovery.serialize() + 27);
    out
}

fn swapic() -> EvmAddress {
    "0xF0Ba68cBc87c31eCaA9654EB14daF3632eaCa406"
        .parse()
        .unwrap()
}

fn config() -> types::Config {
    let chain = EvmChain {
        swapic: swapic(),
        runner: EvmAddress::new([0x22; 20]),
        cctp_receiver: EvmAddress::new([0x23; 20]),
        usdc: EvmAddress::new([0x24; 20]),
        token_messenger: EvmAddress::new([0x25; 20]),
        message_transmitter: EvmAddress::new([0x26; 20]),
        gas_limit: PerAction::all(types::GasAmount::from(500_000_u64)),
        gas_budget: PerAction::all(types::Wei::from(1_000_000_000_000_000_u64)),
        min_network_fee: PerAction::all(TokenAmount::from(50_000_u64)),
        usdc_name: None,
        usdc_version: None,
        block_time: std::time::Duration::from_secs(2),
        usdc_decimals: None,
        across: None,
    };
    types::Config {
        evm_chains: ChainTable(BTreeMap::from([
            (ChainId::BASE, chain),
            (ChainId::ARBITRUM, chain),
        ])),
        pool_chain: Some(ChainId::BASE),
        ..types::Config::default()
    }
}

/// A pool with 1,000 ckUSDC on ICP and the staker's 2,000 USDC staked on Base.
fn pool() {
    funded_pool(usdc(1_000));
    record_at(
        PoolStep::PayoutSettingsSet {
            settings: PayoutSettings::default(),
        },
        at(1),
    )
    .unwrap();
    base_stake(address_of(&key()), usdc(2_000), 0x71, 1);
}

fn request(usdc_out: u64, nonce: u64) -> WithdrawalRequest {
    let staker = address_of(&key());
    let pool = ledger();
    let burned = Shares::burn_for(usdc(usdc_out), pool.total_assets(), pool.total_shares).unwrap();
    WithdrawalRequest {
        staker,
        usdc: usdc(usdc_out),
        max_shares: burned,
        move_fee: usdc(usdc_out)
            .checked_mul(2_u8)
            .and_then(|scaled| scaled.checked_div_ceil(10_000_u32))
            .unwrap(),
        network_fee: TokenAmount::from(50_000_u32),
        payout: PayoutTerms {
            dst_chain: ChainId::ARBITRUM,
            recipient: staker,
            token_out: "0xaf88d065e77c8cC2239327C5EDb3A432268e5831"
                .parse()
                .unwrap(),
            min_out: TokenAmount::from(1_u8),
            deadline: at(10).checked_add(MIN_DEADLINE).unwrap(),
        },
        nonce,
    }
}

fn signed(request: &WithdrawalRequest, key: &libsecp256k1::SecretKey) -> Vec<u8> {
    sign(request.digest(ChainId::BASE, swapic()), key)
}

fn planned(request: &WithdrawalRequest, signature: &[u8]) -> Result<Planned, PoolError> {
    read_state(|state| {
        plan(
            state,
            &config(),
            request,
            signature,
            at(10),
            Some(EvmAddress::new([0x36; 20])),
            None,
            |_| false,
        )
    })
}

/// Review Focus 3: a good signature burns the shares `usdc` is worth and opens a payout of
/// the rest, waiting with its USDC reserved; the nonce is spent with it.
#[test]
fn a_signed_withdrawal_burns_its_shares_and_waits() {
    on_fresh_memory(|| {
        crate::storage::init();
        pool();
        let request = request(500, 7);
        let staker = PoolAccount::Evm(request.staker);
        let before = shares_of(&staker);
        let planned = planned(&request, &signed(&request, &key())).unwrap();
        let burned = planned.withdrawal.burned;
        assert_eq!(burned, request.max_shares);
        let id = record(planned, request.payout, at(10));
        assert_eq!(shares_of(&staker), before.checked_sub(burned).unwrap());
        let opened = payout(id).unwrap();
        assert_eq!(opened.status, PayoutStatus::Waiting);
        let amount = usdc(500)
            .checked_sub(request.move_fee)
            .and_then(|left| left.checked_sub(request.network_fee))
            .unwrap();
        assert_eq!(opened.amount, Some(amount));
        // the whole withdrawal is held: the payout and Swapic's two fees
        assert_eq!(ledger().pockets.base.reserved, usdc(500));
        // used once: the same signature again is refused
        assert!(matches!(
            planned_again(&request),
            Err(PoolError::NotAllowed(why)) if why.contains("nonce")
        ));
    });
}

fn planned_again(request: &WithdrawalRequest) -> Result<Planned, PoolError> {
    planned(request, &signed(request, &key()))
}

#[test]
fn another_keys_signature_is_refused() {
    on_fresh_memory(|| {
        crate::storage::init();
        pool();
        let request = request(500, 7);
        let stranger = libsecp256k1::SecretKey::parse(&[0x43; 32]).unwrap();
        assert!(matches!(
            planned(&request, &signed(&request, &stranger)),
            Err(PoolError::NotAllowed(why)) if why.contains("not the staker's")
        ));
        // a signature over other terms recovers to someone else
        let mut other = request;
        other.payout.min_out = TokenAmount::from(2_u8);
        assert!(matches!(
            planned(&request, &signed(&other, &key())),
            Err(PoolError::NotAllowed(_))
        ));
        // a malformed signature
        let mut bad = signed(&request, &key());
        bad[64] = 29;
        assert!(matches!(
            planned(&request, &bad),
            Err(PoolError::NotAllowed(_))
        ));
        assert!(matches!(
            planned(&request, &bad[..64]),
            Err(PoolError::NotAllowed(_))
        ));
    });
}

#[test]
fn an_expired_deadline_or_terms_below_the_floors_are_refused() {
    on_fresh_memory(|| {
        crate::storage::init();
        pool();
        let mut late = request(500, 7);
        late.payout.deadline = at(10)
            .checked_add(MIN_DEADLINE)
            .and_then(|deadline| deadline.checked_sub(std::time::Duration::from_nanos(1)))
            .unwrap();
        assert_eq!(
            planned(&late, &signed(&late, &key())).unwrap_err(),
            PoolError::Expired
        );
        // no least move fee until a controller sets one; then an ICP to Base move's least
        let mut free = request(500, 7);
        free.move_fee = TokenAmount::ZERO;
        assert!(planned(&free, &signed(&free, &key())).is_ok());
        let mut settings = ledger().settings.unwrap();
        settings.least_move_fee.icp_to_base = TokenAmount::from(1_400_000_u64);
        record_at(PoolStep::SettingsSet { settings }, at(9)).unwrap();
        assert!(matches!(
            planned(&free, &signed(&free, &key())),
            Err(PoolError::NotAllowed(why)) if why.contains("1400000")
        ));
        let mut settings = ledger().settings.unwrap();
        settings.least_move_fee.icp_to_base = TokenAmount::ZERO;
        record_at(PoolStep::SettingsSet { settings }, at(9)).unwrap();
        let mut cheap = request(500, 7);
        cheap.network_fee = TokenAmount::from(49_999_u32);
        assert!(matches!(
            planned(&cheap, &signed(&cheap, &key())),
            Err(PoolError::NotAllowed(why)) if why.contains("network fee")
        ));
        let good = request(500, 7);
        let sanctioned = read_state(|state| {
            plan(
                state,
                &config(),
                &good,
                &signed(&good, &key()),
                at(10),
                None,
                None,
                |address| *address == Address::from(good.staker),
            )
        });
        assert!(matches!(sanctioned, Err(PoolError::Sanctioned(_))));
        let closed = read_state(|state| {
            plan(
                state,
                &config(),
                &good,
                &signed(&good, &key()),
                at(10),
                None,
                Some("paused".to_string()),
                |_| false,
            )
        });
        assert_eq!(closed.unwrap_err(), PoolError::Closed("paused".to_string()));
    });
}

/// Above the staker's value, or `max_shares` below the burn: refused, nothing burned.
#[test]
fn a_withdrawal_above_its_value_or_its_cap_is_refused() {
    on_fresh_memory(|| {
        crate::storage::init();
        pool();
        // 2,001 is above the staker's 2,000
        let mut above = request(2_000, 7);
        above.usdc = usdc(2_001);
        above.move_fee = usdc(1);
        above.max_shares = Shares::new(u128::MAX);
        assert!(matches!(
            planned(&above, &signed(&above, &key())),
            Err(PoolError::ShortShares { .. })
        ));
        let mut capped = request(500, 7);
        capped.max_shares = Shares::new(capped.max_shares.get() - 1);
        assert!(matches!(
            planned(&capped, &signed(&capped, &key())),
            Err(PoolError::ShortShares { .. })
        ));
        assert!(ledger().lines().open.is_empty());
    });
}

/// The Base pocket short: the withdrawal is queued, its shares burned all the same.
#[test]
fn a_withdrawal_the_base_pocket_cannot_cover_is_queued() {
    on_fresh_memory(|| {
        crate::storage::init();
        pool();
        // the staker also stakes 1,000 on ICP: its value is above what the Base pocket holds
        let id = types::hash::PoolOpId::new([0xef; 32]);
        let owner = PoolAccount::Evm(address_of(&key()));
        record_at(
            PoolStep::StakeStarted {
                id,
                owner,
                from: crate::storage::pool::tests::account(9),
                amount: usdc(1_000),
                created_at: at(2),
                move_fee: TokenAmount::ZERO,
            },
            at(2),
        )
        .unwrap();
        let shares = ledger().mint_now(usdc(1_000)).unwrap();
        record_at(
            PoolStep::StakedIcp {
                id,
                owner,
                amount: usdc(1_000),
                move_fee: TokenAmount::ZERO,
                shares,
                block: 3,
            },
            at(2),
        )
        .unwrap();
        let request = request(1_999, 7);
        let first = planned(&request, &signed(&request, &key())).unwrap();
        let id = record(first, request.payout, at(10));
        // 1,999 less its share and fee, and the fee, are within the 2,000: it waits
        assert_eq!(payout(id).unwrap().status, PayoutStatus::Waiting);
        let staker = PoolAccount::Evm(request.staker);
        assert!(shares_of(&staker) > Shares::ZERO);
        let second = WithdrawalRequest {
            usdc: TokenAmount::from(1_500_000_u32),
            max_shares: Shares::new(u128::MAX),
            move_fee: TokenAmount::from(1_000_u32),
            ..request
        };
        let second = WithdrawalRequest { nonce: 8, ..second };
        let next = planned(&second, &signed(&second, &key()));
        // what is left on Base cannot cover it
        let id = record(next.unwrap(), second.payout, at(10));
        assert_eq!(payout(id).unwrap().status, PayoutStatus::Queued);
        assert_eq!(ledger().lines().queue_len, 1);
    });
}

/// With a pool fee the door burns the cent's worth too, within what the staker signed, and what
/// it answers goes through the fold; the payout stays exactly what was signed.
#[test]
fn a_withdrawal_burns_the_pool_fee_within_what_was_signed() {
    on_fresh_memory(|| {
        crate::storage::init();
        pool();
        record_at(
            PoolStep::SettingsSet {
                settings: types::pool::PoolSettings {
                    pool_fee: Some(TokenAmount::from(10_000_u32)),
                    ..crate::storage::pool::tests::settings()
                },
            },
            at(2),
        )
        .unwrap();
        // signed for exactly the USDC's worth: no room for the fee, refused
        let tight = request(500, 7);
        assert!(matches!(
            planned(&tight, &signed(&tight, &key())),
            Err(PoolError::ShortShares { .. })
        ));
        // the quoter's room: it goes, through the fold
        let mut padded = request(500, 8);
        let least = padded.max_shares;
        padded.max_shares = Shares::new(least.get() + least.get() / 100);
        let plan = planned(&padded, &signed(&padded, &key())).unwrap();
        let burned = plan.withdrawal.burned;
        assert!(burned > least, "the cent's worth is burned too");
        assert!(burned <= padded.max_shares);
        let id = record(plan, padded.payout, at(10));
        let amount = usdc(500)
            .checked_sub(padded.move_fee)
            .and_then(|left| left.checked_sub(padded.network_fee))
            .unwrap();
        assert_eq!(payout(id).unwrap().amount, Some(amount), "as signed");
    });
}

/// Max: a staker withdrawing all it holds pays what its shares allow and is not refused.
#[test]
fn a_full_exit_still_works_with_a_pool_fee() {
    on_fresh_memory(|| {
        crate::storage::init();
        pool();
        record_at(
            PoolStep::SettingsSet {
                settings: types::pool::PoolSettings {
                    pool_fee: Some(TokenAmount::from(10_000_u32)),
                    ..crate::storage::pool::tests::settings()
                },
            },
            at(2),
        )
        .unwrap();
        let mut all = request(2_000, 9);
        let staker = PoolAccount::Evm(all.staker);
        let owned = shares_of(&staker);
        all.max_shares = owned;
        all.move_fee = usdc(1);
        let plan = planned(&all, &signed(&all, &key())).unwrap();
        assert_eq!(plan.withdrawal.burned, owned);
    });
}

/// A withdrawal due further off than any order could need is refused, and one staker holds at
/// most `max_open_per_payer` withdrawals open at once. Before, a deadline of `u64::MAX` kept
/// a withdrawal waiting for good, and a staker's many tiny ones crowded the queue and the log.
#[test]
fn a_far_deadline_or_one_withdrawal_too_many_is_refused() {
    on_fresh_memory(|| {
        crate::storage::init();
        pool();
        let mut far = request(10, 1);
        far.payout.deadline = at(10).checked_add(MAX_DEADLINE).unwrap();
        assert!(planned(&far, &signed(&far, &key())).is_ok(), "at the cap");
        far.payout.deadline = Timestamp::from_nanos(u64::MAX);
        assert!(matches!(
            planned(&far, &signed(&far, &key())),
            Err(PoolError::NotAllowed(why)) if why.contains("days away")
        ));
        let most = ledger().settings.unwrap().max_open_per_payer as u64;
        for nonce in 1..=most {
            let open = request(10, nonce);
            let planned = planned(&open, &signed(&open, &key())).unwrap();
            record(planned, open.payout, at(10));
        }
        let one_more = request(10, most + 1);
        assert!(matches!(
            planned(&one_more, &signed(&one_more, &key())),
            Err(PoolError::NotAllowed(why)) if why.contains("withdrawals open")
        ));
    });
}
