//! `resolve_payout`: a payout stopped for
//! a human (`PayoutStopped`, status `Failed`) held its lines for good, since nothing led out
//! of `Failed`. A controller, having looked at the ledgers and the chain, resolves it once:
//!
//! - `Refund`: back on its undo. An ICP swap's refund (all its ckUSDC less one ledger fee, or
//!   its token, `icp_swap::refund_of`) is asked next by the payout drive, under the pool's
//!   guard like every outflow, with the undo's own dedup instant while the ledger still
//!   deduplicates it (a refund whose answer was lost, and that went out, is then the same
//!   transfer), else now; a withdrawal's shares are minted back in the same call.
//! - `MarkPaid`: its signed order ran after all (a reorg turned its revert into a payment):
//!   the paid line, once.
//! - `Retry`: back on the path it stopped on, nothing moved: an ICP swap's legs that stopped on
//!   their way back are quoted again, once the pool is healthy.
//! - `NotSwapped` ([`not_swapped`]): an ICP swap stopped because its first sale began and never
//!   answered, which the controller found never took the user's token. Its sale is undone at
//!   no cost after the canister's own read of the pool, and its refund follows as any undone
//!   sale's.
//!
//! A deposit's payout stopped on ICP (`DepositStatus::PayoutFailed`) and an ICP stake whose
//! pull can no longer be asked are not payouts from the Base pocket, keyed by a ref and an op
//! id: [`deposit`] (`resolve_deposit`) and [`stake`] (`resolve_stake`) resolve them.

pub mod deposit;
pub mod stake;
#[cfg(test)]
mod tests;

use crate::ic::{CallError, LedgerTransfer, Party};
use crate::pool::payout::{Ledgers, DEDUP_WINDOW};
use crate::storage::pool as pool_store;
use candid::Principal;
use settlement_api::types::pool::{PayoutResolution as WireResolution, PoolError};
use types::pool::payout::{EvmPayout, PayoutKind, PayoutResolution, PayoutStatus};
use types::pool::{evm_payout_ref, IcpAccount, PayoutPath, PoolHeld, PoolStep, SwapLeg};
use types::{Timestamp, TokenAmount};

/// What a controller's resolution reads of an ICRC ledger, so a door runs the same against a
/// fake.
#[allow(async_fn_in_trait)]
pub trait LedgerBlocks {
    /// The transfer in `ledger`'s block `block`: none for no such block, or one that is no
    /// transfer.
    async fn transfer_at(
        &self,
        ledger: Principal,
        block: u64,
    ) -> Result<Option<LedgerTransfer>, CallError>;
}

impl LedgerBlocks for crate::pool::payout::Live {
    async fn transfer_at(
        &self,
        ledger: Principal,
        block: u64,
    ) -> Result<Option<LedgerTransfer>, CallError> {
        let configured = crate::storage::pool::ledger()
            .settings
            .and_then(|settings| settings.routes)
            .and_then(|routes| routes.icp_ledger)
            .map(|icp| icp.0);
        let is_icp = crate::ic::is_icp_ledger(ledger, configured);
        crate::ic::ledger_transfer_at(ledger, block, is_icp).await
    }
}

/// Whether the party a ledger block names is `expected`: an ICRC account, the default
/// subaccount written either way, or the ICP ledger's account identifier of it.
pub fn same_account(party: &Party, expected: IcpAccount) -> bool {
    match party {
        Party::Account(account) => {
            let theirs = match account.subaccount.as_deref() {
                None => Some([0; 32]),
                Some(bytes) => <[u8; 32]>::try_from(bytes).ok(),
            };
            account.owner == expected.owner && theirs == Some(expected.subaccount_bytes())
        }
        Party::Identifier(identifier) => *identifier == expected.identifier(),
    }
}

/// A ledger block's read that failed, in the interface's words: a refusal stays one; a
/// ledger not read now (none of its reads answering, a stopped ledger) is asked again later.
pub fn read_error(block: u64, error: CallError) -> PoolError {
    match error {
        CallError::Refused(why) => PoolError::NotAllowed(why),
        error => PoolError::Unavailable(format!(
            "the ledger's block {block} was not read, try later: {error}"
        )),
    }
}

/// The dedup instant of a refund a controller asks for: the payout's undo's own while a
/// ledger still deduplicates it, else `now`.
pub fn refund_at(payout: &EvmPayout, now: Timestamp) -> Timestamp {
    match payout.undoing_at {
        Some(at) if now.saturating_duration_since(at) < DEDUP_WINDOW => at,
        _ => now,
    }
}

/// Records `step` at `now`; a line the fold refuses is the door's refusal.
pub(crate) fn record(step: PoolStep, now: Timestamp) -> Result<(), PoolError> {
    pool_store::record_at(step, now)
        .map(drop)
        .map_err(|error| PoolError::NotAllowed(error.to_string()))
}

/// `resolve_payout`'s body, the guards given.
pub fn resolve(
    halted: bool,
    is_controller: bool,
    id: u64,
    resolution: WireResolution,
    now: Timestamp,
) -> Result<(), PoolError> {
    crate::pool::controller_only(halted, is_controller, "resolves a payout")?;
    let payout = pool_store::payout(id).ok_or(PoolError::Unknown)?;
    if !matches!(payout.status, PayoutStatus::Failed(_)) {
        return Err(PoolError::NotAllowed(format!(
            "the payout is {:?}, not stopped for a human",
            payout.status
        )));
    }
    let (resolution, refund_at) = match resolution {
        WireResolution::Refund => (PayoutResolution::Refund, Some(refund_at(&payout, now))),
        WireResolution::MarkPaid => (PayoutResolution::MarkPaid, None),
        WireResolution::Retry => (PayoutResolution::Retry, None),
        // it reads the pool before anything is written: `not_swapped`, asked by the door
        WireResolution::NotSwapped => {
            return Err(PoolError::NotAllowed(
                "NotSwapped reads the pool first: resolve_payout asks it".to_string(),
            ))
        }
    };
    record(
        PoolStep::PayoutResolved {
            id,
            resolution,
            refund_at,
        },
        now,
    )?;
    // a withdrawal's shares come back at once: no ledger is asked (the pass would do it too)
    if resolution == PayoutResolution::Refund && !payout.is_icp_swap() {
        record(
            PoolStep::PayoutUndone {
                id,
                why: types::pool::payout::REFUNDED.to_string(),
                block: None,
            },
            now,
        )?;
    }
    Ok(())
}

/// An ICP swap's first sale that began and never answered: where it was asked, and what the
/// pool held of the canister's just before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Unanswered {
    pool: Principal,
    token_in: Principal,
    token_out: Principal,
    before: PoolHeld,
    sale: SwapLeg,
}

/// Payout `id`, if it is an ICP swap stopped for a human with its first sale begun and
/// unanswered (no output, not undone), read before its pool's holdings were: that sale.
fn unanswered(id: u64) -> Result<Unanswered, PoolError> {
    let refused = |why: &str| PoolError::NotAllowed(why.to_string());
    let payout = pool_store::payout(id).ok_or(PoolError::Unknown)?;
    if !matches!(payout.status, PayoutStatus::Failed(_)) {
        return Err(PoolError::NotAllowed(format!(
            "the payout is {:?}, not stopped for a human",
            payout.status
        )));
    }
    let PayoutKind::IcpSwap(terms) = payout.kind else {
        return Err(refused("only an ICP swap's sale is undone"));
    };
    let legs = payout
        .legs
        .as_ref()
        .ok_or_else(|| refused("its sale never began"))?;
    let sale = legs.swap;
    if !sale.begun || sale.out.is_some() || sale.undone.is_some() {
        return Err(refused("its first sale is not begun and unanswered"));
    }
    let before = sale
        .before
        .ok_or_else(|| refused("its sale began before the pool's holdings were read"))?;
    let (pool, token_out) = match legs.attempt.map(|attempt| attempt.path) {
        Some(PayoutPath::Icpswap { pool }) => {
            let ckusdc = pool_store::ledger()
                .settings
                .map(|settings| settings.ckusdc_ledger)
                .ok_or_else(|| refused("the pool has no settings"))?;
            (pool, ckusdc)
        }
        Some(PayoutPath::IcpswapVia { first, icp, .. }) => (first, icp),
        Some(PayoutPath::Ckusdc) | None => return Err(refused("its path sells nothing")),
    };
    Ok(Unanswered {
        pool,
        token_in: terms.token_in,
        token_out,
        before,
        sale,
    })
}

/// `resolve_payout(NotSwapped)`'s body, the guards given: an ICP swap stopped because its first
/// sale began and never answered ("the ICPSwap swap's outcome is unknown"), which a controller
/// found never took the user's token (the token's ledger shows no pull by the pool after the
/// canister's). The canister reads the pool first: anything of its own there above what it
/// held just before the sale may be the sale's, and refuses this (a human looks again).
/// Else, with no await between them, the payout goes back on its path (`PayoutResolved`
/// `Retry`) and its sale is undone at no cost (`SwapUndone`), the lines a sale never sent
/// writes: the drive undoes the payout and refunds the token, less the fees its approval and
/// the refund's transfer took.
pub async fn not_swapped(
    ledgers: &impl Ledgers,
    halted: impl Fn() -> bool,
    is_controller: bool,
    id: u64,
    now: impl Fn() -> Timestamp,
) -> Result<(), PoolError> {
    crate::pool::controller_only(halted(), is_controller, "resolves a payout")?;
    let read = unanswered(id)?;
    let unavailable =
        |error: CallError| PoolError::Unavailable(format!("the pool was not read: {error}"));
    let zero_for_one = ledgers
        .direction(read.pool, read.token_in, read.token_out)
        .await
        .map_err(unavailable)?
        .ok_or_else(|| PoolError::NotAllowed("the pool does not trade the pair".to_string()))?;
    let (unused0, unused1) = ledgers.unused(read.pool).await.map_err(unavailable)?;
    // as the sale's own read holds it: what it sold, and what it buys
    let (sold, bought) = if zero_for_one {
        (unused0, unused1)
    } else {
        (unused1, unused0)
    };
    if sold > read.before.ckusdc || bought > read.before.token {
        return Err(PoolError::NotAllowed(format!(
            "the pool holds {sold} and {bought} of the canister's, above the {} and {} before \
             the sale: the sale may have moved money",
            read.before.ckusdc, read.before.token
        )));
    }
    // what was checked is what the lines are written on
    crate::pool::controller_only(halted(), is_controller, "resolves a payout")?;
    if unanswered(id)? != read {
        return Err(PoolError::NotAllowed(
            "the payout moved while the pool was read".to_string(),
        ));
    }
    let at = now();
    record(
        PoolStep::PayoutResolved {
            id,
            resolution: PayoutResolution::Retry,
            refund_at: None,
        },
        at,
    )?;
    record(
        PoolStep::SwapUndone {
            r#ref: evm_payout_ref(id),
            cost: TokenAmount::ZERO,
            withdrawn: TokenAmount::ZERO,
            leg: None,
        },
        at,
    )
}
