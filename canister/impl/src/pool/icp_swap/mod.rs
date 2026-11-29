//! `swap_from_icp` (spec 3.2, the fixed interface sections 3b and 4; the payout plan of the
//! final review fixes): an ICP user swaps ckUSDC or a listed ICP token to any
//! token on an EVM chain through the pool, handing in the quoter's ready-made order for the
//! payout it expects (the payout plan, its `amountIn` the planned payout) and one slippage.
//! The recipient, the token, the chain and the least out are read from the plan, which goes
//! through the same checks as any payout order (`pay::check_order`, its amount not known
//! yet). The canister pulls what the user approved, brings a token to ckUSDC through its
//! route's leg or legs, at least the sale floor (half the slippage below what the plan
//! needs), and only then knows the exact ckUSDC `u`: the payout from the Base pocket is `u`
//! less the settings' premium on it and the payouts' flat network fee. No per swap cap: a
//! swap opens only while the Base pocket can pay it. The door answers once the money is in: the
//! sale, the fit and the signature go on in a message chain of their own
//! ([`crate::pool::payout::carry_on`]), since a wallet holds its screen open until the answer. A
//! plan that fits that payout is signed by the canister in that chain ([`crate::pool::plan`]);
//! one that does not waits for the watcher's order (`pay_payout`).
//!
//! Each line before the call it guards:
//! - The pull first, under the door's own pair, before any line (audit C15): refused, nothing
//!   is written; unclear, it is kept in `pulls_to_check` for a human, nothing written.
//! - `PayoutOpened` with the plan and the undo account once the money is in, in the same
//!   message as its pull's line; money no line takes is given back at once.
//! - `PayoutPulled` with the legs' path; each leg recorded before its call
//!   ([`crate::pool::legs`]). `min_usdc` is the ckUSDC the canister holds after the last
//!   leg's output is withdrawn (one ckUSDC fee, interface section 4): a leg that cannot give
//!   it refunds the token, all of it less the fees spent, to `refund_to` (a route through ICP
//!   whose second leg cannot swaps the ICP back into the token first; a way back that fails
//!   stops for a human).
//! - `PayoutAmountKnown`, then `PayoutWaiting` (the Base pocket covers it behind an empty
//!   queue). A planned swap never queues: one the Base pocket cannot pay any more is undone
//!   at once, its ckUSDC refunded; one opened before the plan flow is queued.
//! - A planned swap's fit, read and checked after those lines: its signature's own lines
//!   (`TxCreated`, `PayoutSigned`) are the caller's, which holds the payout.

#[cfg(test)]
mod tests;

use crate::ic::{CallError, Dedup};
use crate::pool::legs::{self, LegEnd, LegSpec};
use crate::pool::pay::{self, refused, AmountIn};
use crate::pool::payout::{carry_on_after_read, open, record, Ledgers, Leg, ReadDone, Stop};
use crate::pool::plan::{Decided, Fit, Fitted, PlanReads};
use crate::pool::{self, now};
use crate::relay::{read_plan, Chains, Delivery, Party, Plan};
use crate::state::{State, Store};
use crate::storage::events::read_state;
use crate::storage::pool as pool_store;
use alloy_primitives::keccak256;
use candid::Principal;
use settlement_api::types::pool::{PoolError, SwapFromIcpOk};
use std::time::Duration;
use types::config::GasAction;
use types::pool::payout::{
    EvmPayout, IcpSwapTerms, PayoutKind, PayoutStatus, PayoutTerms, PinnedOrder, Undo,
};
use types::pool::plan::{self, MAX_SLIPPAGE_BPS};
use types::pool::{
    evm_payout_ref, IcpAccount, PayoutAttempt, PayoutPath, PoolStep, PrincipalBytes, RoutePath,
    LEG_BACK, LEG_SECOND,
};
use types::swapic::Order;
use types::{Address, EvmAddress, Timestamp, TokenAmount};

/// The least time a payout's deadline must be ahead of its opening.
pub const MIN_DEADLINE: Duration = Duration::from_secs(300);

/// The most time a payout's deadline may be ahead of its opening.
pub const MAX_DEADLINE: Duration = Duration::from_secs(3_600);

/// The most bytes a payout plan may have.
pub const MAX_PLAN_BYTES: usize = 16 * 1_024;

/// How long before its deadline a swap may still begin its first sale. The sale, the fit and
/// the signature take well under it; a payout not signed by its deadline is undone with its
/// ckUSDC, the user's token already sold.
pub const SELL_MARGIN: Duration = Duration::from_secs(120);

/// Why a swap too close to its deadline to begin its sale is undone.
pub const TOO_LATE_TO_SELL: &str =
    "too close to its deadline to sell: the token goes back unsold";

/// Whether a swap with `deadline` may no longer begin its first sale at `now`.
pub fn too_late_to_sell(now: Timestamp, deadline: Timestamp) -> bool {
    now.checked_add(SELL_MARGIN)
        .is_none_or(|last| last >= deadline)
}

/// The swap as its caller asks it, read off the wire.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwapRequest {
    pub caller: Principal,
    pub token_in: Principal,
    pub amount_in: TokenAmount,
    /// The caller's account the token is pulled from.
    pub from: IcpAccount,
    pub refund_to: IcpAccount,
    pub slippage_bps: u16,
    pub deadline: Timestamp,
    /// The payout plan: `abi.encode` of the order, and its gas.
    pub plan: Vec<u8>,
    pub gas_limit: u64,
}

/// The wire terms as the domain takes them: the caller's account at `from_subaccount` is
/// pulled from, `refund_to` is the caller's account unless named.
pub fn request_of(
    caller: Principal,
    args: settlement_api::types::pool::IcpSwapTerms,
) -> Result<SwapRequest, PoolError> {
    use settlement_api::types::pool::{amount, bytes32};
    let from_subaccount = args
        .from_subaccount
        .map(|bytes| bytes32("from_subaccount", &bytes))
        .transpose()?;
    let from = IcpAccount {
        owner: caller,
        subaccount: from_subaccount,
    };
    let refund_to = match args.refund_to {
        Some(account) => {
            let account: IcpAccount = account.try_into()?;
            crate::pool::not_anonymous("the refund account", account.owner)?;
            account
        }
        None => from,
    };
    if args.plan.order.len() > MAX_PLAN_BYTES {
        return Err(PoolError::NotAllowed(format!(
            "a payout plan is at most {MAX_PLAN_BYTES} bytes"
        )));
    }
    Ok(SwapRequest {
        caller,
        token_in: args.token_in,
        amount_in: amount("amount_in", &args.amount_in)?,
        from,
        refund_to,
        slippage_bps: args.slippage_bps,
        deadline: Timestamp::from_nanos(args.deadline_ns),
        plan: args.plan.order,
        gas_limit: args.plan.gas_limit,
    })
}

/// The payout terms a canister may sign for, whoever asks: a chain it signs on, a token and a
/// minimum, and a recipient that is neither nobody, the canister, nor one of Swapic's own
/// contracts there.
pub fn check_payout_terms(
    config: &types::Config,
    terms: &PayoutTerms,
    canister: Option<EvmAddress>,
    sanctioned: &impl Fn(&Address) -> bool,
) -> Result<(), PoolError> {
    let chain = config.evm_chains.get(terms.dst_chain).ok_or_else(|| {
        PoolError::NotAllowed(format!(
            "chain {} is not one the canister pays on",
            terms.dst_chain
        ))
    })?;
    if terms.min_out == TokenAmount::ZERO {
        return Err(PoolError::NotAllowed(
            "min_out must be above zero".to_string(),
        ));
    }
    if terms.token_out == EvmAddress::ZERO {
        return Err(PoolError::NotAllowed(
            "token_out is the zero address".to_string(),
        ));
    }
    let ours = [
        chain.swapic,
        chain.runner,
        chain.cctp_receiver,
        EvmAddress::ZERO,
    ];
    if ours.contains(&terms.recipient) || Some(terms.recipient) == canister {
        return Err(PoolError::NotAllowed(
            "the recipient is nobody, the canister or one of Swapic's contracts".to_string(),
        ));
    }
    if sanctioned(&Address::from(terms.recipient)) {
        return Err(PoolError::Sanctioned(
            "the recipient is sanctioned".to_string(),
        ));
    }
    Ok(())
}

/// The payout plan's order, or the refusal `check` answers for bytes that are none.
pub fn decode_plan(plan: &[u8]) -> Result<Order, PoolError> {
    types::swapic::decode_order(plan)
        .ok_or_else(|| refused("the payout plan is not abi.encode of an Order"))
}

/// The plan as the canister's own reader reads it against `chains`, and its one delivery:
/// the chain, the recipient, the token and the least out `check` takes for the payout's
/// terms, and that a consent message states.
pub fn plan_delivery(order: &Order, chains: &Chains) -> Result<(Plan, Delivery), PoolError> {
    let read = read_plan(order, chains).map_err(|error| refused(format!("the plan {error}")))?;
    let delivery = read
        .delivery
        .ok_or_else(|| refused("the plan has no single delivery the canister reads"))?;
    Ok((read, delivery))
}

/// A swap that met every rule: what `PayoutOpened` records.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opening {
    /// The token's path into ckUSDC.
    pub path: RoutePath,
    pub terms: IcpSwapTerms,
    /// Read from the plan's one delivery, the deadline the user's.
    pub payout: PayoutTerms,
    pub plan: PinnedOrder,
}

/// Every rule a swap meets before anything is recorded, in the interface's order: the pool's
/// and the payouts' settings, the pool open for swaps, a listed token, a slippage of at most
/// 500 bps, no sanctioned party, a deadline 5 minutes to 1 hour away; then the plan: an
/// order, its one delivery the payout's terms (a chain the canister pays on, a recipient
/// none of its own), the network fee its rail takes, the sale floor (half the slippage below
/// what the plan's amount needs; a ckUSDC swap sells nothing, its payout exact and within 5%
/// of the plan), the plan's first minimum within what the floor pays, the Base pocket able
/// to pay it behind an empty queue (the plan and 5%, and a ckUSDC swap's own payout), and
/// the plan through the payout orders' own checks, its amount not known yet.
#[allow(clippy::too_many_arguments)]
pub fn check<S: Store>(
    state: &State<S>,
    config: &types::Config,
    request: &SwapRequest,
    now: Timestamp,
    canister: Option<EvmAddress>,
    eco_prover: Option<EvmAddress>,
    sanctioned: impl Fn(&Address) -> bool,
) -> Result<Opening, PoolError> {
    let ledger = state.pool();
    let settings = ledger
        .settings
        .as_ref()
        .ok_or_else(|| PoolError::Closed("the pool has no settings".to_string()))?;
    let lines = ledger.lines();
    let payouts = lines
        .settings
        .ok_or_else(|| PoolError::Closed("the payouts have no settings".to_string()))?;
    if !settings.open_for_swaps {
        return Err(PoolError::Closed(
            "the pool is not open for swaps".to_string(),
        ));
    }
    let path = settings
        .path_of(request.token_in)
        .ok_or(PoolError::TokenNotListed(request.token_in))?;
    if request.amount_in == TokenAmount::ZERO {
        return Err(refused("amount_in must be above zero"));
    }
    if request.slippage_bps > MAX_SLIPPAGE_BPS {
        return Err(refused(format!(
            "the slippage must be at most {MAX_SLIPPAGE_BPS} bps"
        )));
    }
    if pool::principal_sanctioned(request.caller, &sanctioned)
        || pool::principal_sanctioned(request.refund_to.owner, &sanctioned)
    {
        return Err(PoolError::Sanctioned(
            "a party to the swap is sanctioned".to_string(),
        ));
    }
    let after = |wait: Duration| {
        now.checked_add(wait)
            .unwrap_or(Timestamp::from_nanos(u64::MAX))
    };
    if request.deadline < after(MIN_DEADLINE) {
        return Err(PoolError::Expired);
    }
    if request.deadline > after(MAX_DEADLINE) {
        return Err(refused("the deadline is more than an hour away"));
    }
    let order = decode_plan(&request.plan)?;
    let canister = canister.ok_or_else(|| {
        PoolError::Unavailable("the canister's address is not derived yet".to_string())
    })?;
    let mut payer = pay::payer_of(config, canister, eco_prover)?;
    payer.across_out = pay::across_out(state);
    let (read, delivery) = plan_delivery(&order, &payer.chains)?;
    let payout = PayoutTerms {
        dst_chain: delivery.chain,
        recipient: delivery.recipient,
        token_out: delivery.token,
        min_out: delivery.min_out,
        deadline: request.deadline,
    };
    check_payout_terms(config, &payout, Some(canister), &sanctioned)?;
    // the flat floor of the rail the plan takes: the canister reads no gas
    // price in USDC of its own
    let network_fee = if read.action == GasAction::RelayCctp {
        if !payouts.cctp_payouts {
            return Err(refused("no CCTP payout is signed: CCTP payouts are off"));
        }
        pay::cctp_floor(&payer.chains, read.arrival.as_ref()).map_err(refused)?
    } else {
        payouts.min_network_fee
    };
    let planned = TokenAmount::from_u256(order.amountIn);
    let too_large = || refused("the plan's amount is too large");
    let floor = if path == RoutePath::Ckusdc {
        request.amount_in
    } else {
        let expected =
            plan::expected_received(settings, planned, network_fee).ok_or_else(too_large)?;
        plan::sale_floor(expected, request.slippage_bps).ok_or_else(too_large)?
    };
    // what the swap pays at its floor: a ckUSDC swap's exact payout
    let least = plan::payout_of(settings, floor, network_fee)
        .ok_or_else(|| refused("the premium and the network fee take all of the swap"))?;
    if path == RoutePath::Ckusdc && !plan::fits(planned, least) {
        return Err(refused(format!(
            "the plan is built for {planned}, the swap pays {least}: more than 5% apart"
        )));
    }
    let first = plan::first_minimum(&order);
    if first > least {
        return Err(refused(format!(
            "the plan's first step asks {first}, above the {least} the swap pays at its floor"
        )));
    }
    let mut need = plan::open_cover(planned).ok_or_else(too_large)?;
    if path == RoutePath::Ckusdc {
        need = need.max(least);
    }
    if lines.queue_len > 0 || need > ledger.pockets.base.free {
        return Err(refused(format!("the Base pocket cannot pay {need} now")));
    }
    let terms = IcpSwapTerms {
        token_in: request.token_in,
        amount_in: request.amount_in,
        from: request.from,
        min_usdc: floor,
        premium: TokenAmount::ZERO,
        network_fee,
        refund_to: request.refund_to,
        slippage_bps: Some(request.slippage_bps),
        planned: Some(planned),
    };
    let prospective = EvmPayout::new(
        lines.next_id,
        PayoutKind::IcpSwap(terms),
        payout,
        Undo::Refund {
            to: request.refund_to,
        },
        now,
    );
    let pinned = pay::check_order(
        &prospective,
        &order,
        &request.plan,
        request.gas_limit,
        &payer,
        &payouts,
        now.as_secs().get(),
        |party| match party {
            Party::Evm(address) => sanctioned(&Address::from(*address)),
            Party::Icp(principal) => pool::principal_sanctioned(*principal, &sanctioned),
        },
        AmountIn::NotKnownYet,
    )?;
    Ok(Opening {
        path,
        terms,
        payout,
        plan: pinned,
    })
}

/// `swap_from_icp`'s body: the payout's id and where it stands. A pull the ledger refused
/// answers its refusal (nothing moved, the payout undone); anything else answers the id once the
/// money is in, and `payout(id)` tells where it stands (the sale and the signature go on in a
/// message of their own, and whatever stops them continues on the canister's payout timer).
pub async fn swap_from_icp(
    args: settlement_api::types::pool::IcpSwapTerms,
    sanctioned: impl Fn(&Address) -> bool,
) -> Result<SwapFromIcpOk, PoolError> {
    pool::require_running()?;
    pool::require_pool_open()?;
    pool::caller_not_anonymous(ic_cdk::api::caller())?;
    let request = request_of(ic_cdk::api::caller(), args)?;
    let config = crate::storage::config::get();
    let canister = crate::storage::ecdsa_address::get();
    let eco_prover = crate::storage::flow_settings::get().eco_prover;
    let opening = |at: Timestamp| {
        read_state(|state| -> Result<(u64, Opening), PoolError> {
            let opening = check(
                state,
                &config,
                &request,
                at,
                canister,
                eco_prover,
                &sanctioned,
            )?;
            Ok((state.pool().lines().next_id, opening))
        })
    };
    // every check first; nothing is written before the money is in (audit C15)
    let at = now();
    let (_, opened) = opening(at)?;
    crate::pool::pull_first::worth_pulling(request.token_in, request.amount_in)?;
    let read = read_sale_beside_pull(&opened.terms);
    let pair = crate::pool::pull_first::dedup(
        "swap_from_icp",
        &request.from,
        request.token_in,
        request.amount_in,
        at,
    );
    let block = crate::pool::pull_first::pull(
        "swap_from_icp",
        request.token_in,
        request.from,
        request.amount_in,
        pair,
        at,
    )
    .await?;
    // the money is in: the lines in this one message, the checks run again on the pool as
    // it is now; money no line takes goes back at once
    let at = now();
    let id = match opened_and_pulled(&opening, at, block, request.token_in, request.amount_in) {
        Ok(id) => id,
        Err(why) => {
            let fee = pool_store::ledger()
                .settings
                .and_then(|settings| settings.fee_of(request.token_in));
            crate::pool::pull_first::give_back(
                "swap_from_icp",
                request.token_in,
                request.from,
                request.amount_in,
                fee,
                pair,
                &format!("{why:?}"),
            )
            .await;
            return Err(why);
        }
    };
    carry_on_after_read(id, read, move |busy| async move {
        // a plan that fits is signed in this same message chain, and one that is not waits for
        // the watcher's order
        if let Ok(Some(fitted)) = drive(
            &crate::pool::payout::Live,
            id,
            now,
            &crate::pool::payout::guard,
        )
        .await
        {
            crate::pool::plan::sign_fitted(&busy, id, fitted, now).await;
        }
    });
    answer(id)
}

/// What a swap's first leg sells: what was pulled less its approval's and its pull's fees.
fn first_leg_in(amount_in: TokenAmount, fee_in: TokenAmount) -> Option<TokenAmount> {
    amount_in
        .checked_sub(fee_in.checked_mul(2_u8)?)
        .filter(|left| *left > TokenAmount::ZERO)
}

/// A sale on one pool has nothing to wait for once its money is in, if what it reads comes back
/// with the pull. A route through ICP reads on when its first leg is done, and ckUSDC sells
/// nothing.
fn read_sale_beside_pull(terms: &IcpSwapTerms) -> Option<ReadDone> {
    let settings = pool_store::ledger().settings?;
    let Some(PayoutPath::Icpswap { pool }) = inbound_path(&settings, terms.token_in) else {
        return None;
    };
    let amount_in = first_leg_in(terms.amount_in, settings.fee_of(terms.token_in)?)?;
    crate::pool::payout::read_beside_pull(pool, terms.token_in, settings.ckusdc_ledger, amount_in)
}

/// The swap's opening and its pull, both written once the money is in, with no await between:
/// the opening checked again on the pool as it is now. Answers the payout's id.
fn opened_and_pulled(
    opening: &impl Fn(Timestamp) -> Result<(u64, Opening), PoolError>,
    at: Timestamp,
    block: u64,
    token_in: Principal,
    amount_in: TokenAmount,
) -> Result<u64, PoolError> {
    // the pool may have closed while the pull was out: then the money goes back
    pool::require_running()?;
    pool::require_pool_open()?;
    let (id, opening) = opening(at)?;
    let settings = pool_store::ledger()
        .settings
        .ok_or_else(|| PoolError::Closed("the pool has no settings".to_string()))?;
    pool_store::record_at(
        PoolStep::PayoutOpened {
            id,
            kind: Box::new(PayoutKind::IcpSwap(opening.terms)),
            terms: opening.payout,
            undo: Undo::Refund {
                to: opening.terms.refund_to,
            },
            plan: Some(Box::new(opening.plan)),
            ck: types::pool::Flag(false),
        },
        at,
    )
    .map_err(|error| PoolError::NotAllowed(error.to_string()))?;
    pulled_line(id, &settings, at, block, token_in, amount_in)?;
    Ok(id)
}

/// The pull's own line, written in the opening's message: the legs' path, as a pull the
/// drive made writes it. A line the fold refuses here undoes the payout with nothing moved
/// on its account, and the caller gives the money back.
pub(crate) fn pulled_line(
    id: u64,
    settings: &types::pool::PoolSettings,
    at: Timestamp,
    block: u64,
    token_in: Principal,
    amount_in: TokenAmount,
) -> Result<(), PoolError> {
    let attempt = inbound_path(settings, token_in).map(|path| PayoutAttempt {
        created_at: at,
        memo: evm_payout_ref(id).into_bytes(),
        path,
        amount: Some(amount_in),
        token: Some(PrincipalBytes(token_in)),
    });
    if let Err(error) = pool_store::record_at(PoolStep::PayoutPulled { id, block, attempt }, at) {
        let why = format!("the pull's line was refused: {error}");
        let _ = pool_store::record_at(
            PoolStep::PayoutUndone {
                id,
                why: why.clone(),
                block: None,
            },
            at,
        );
        return Err(PoolError::NotAllowed(why));
    }
    Ok(())
}

/// A swap door's answer once the money is in: the payout's id and where it stands now.
pub(crate) fn answer(id: u64) -> Result<SwapFromIcpOk, PoolError> {
    match pool_store::payout(id) {
        // the pull was refused: nothing moved
        Some(EvmPayout {
            status: PayoutStatus::Undone(why),
            icp_block: None,
            ..
        }) => Err(PoolError::Ledger(why)),
        Some(payout) => Ok(SwapFromIcpOk {
            id,
            status: (&payout.status).into(),
        }),
        None => Err(PoolError::Unknown),
    }
}

/// The pull's and the refund's dedup pairs: the payout's own instant (and the undo's), memos
/// apart.
fn pull_dedup(payout: &EvmPayout) -> Dedup {
    Dedup {
        memo: evm_payout_ref(payout.id).into_bytes(),
        created_at_nanos: payout.opened_at.as_nanos(),
    }
}

fn refund_dedup(payout: &EvmPayout) -> Dedup {
    let mut preimage = b"swapic.pool.v1.refund".to_vec();
    preimage.extend_from_slice(&payout.id.to_be_bytes());
    Dedup {
        memo: keccak256(&preimage).0,
        created_at_nanos: payout.undoing_at.unwrap_or(payout.opened_at).as_nanos(),
    }
}

fn terms_of(payout: &EvmPayout) -> Result<IcpSwapTerms, Stop> {
    match payout.kind {
        PayoutKind::IcpSwap(terms) => Ok(terms),
        PayoutKind::Withdrawal(_) => Err(Stop::Failed("a withdrawal has no ICP leg".to_string())),
    }
}

/// An ICP swap's next steps, as far as they go now: the pull, the legs, the amount, its place,
/// a planned swap's fit (the order to sign, answered to the caller, which holds the payout),
/// and an undo's refund.
pub async fn drive(
    ledgers: &(impl Ledgers + PlanReads),
    id: u64,
    clock: impl Fn() -> Timestamp + Copy,
    guard: &impl Fn() -> Result<(), String>,
) -> Result<Option<Fitted>, Stop> {
    let mut placed = false;
    // a swap goes a few lines at most in one drive: pulled, the legs, known, placed, undone
    for _ in 0..6 {
        let Some(payout) = pool_store::payout(id) else {
            return Ok(None);
        };
        // a swap through the ck minter is never placed: its withdrawal is `ck::drive`'s
        if payout.status == PayoutStatus::Known && payout.ck.is_some() {
            return Ok(None);
        }
        // a payout whose amount is known takes its place, whatever it is: a planned swap the
        // Base pocket cannot pay any more is undone, its refund next
        if payout.status == PayoutStatus::Known {
            place(id, clock())?;
            placed = true;
            continue;
        }
        // a planned swap placed by this drive: its plan fitted to its exact amount (a try
        // that waits is counted; the pass tries again while it can still fit)
        if placed && payout.status == PayoutStatus::Waiting && is_planned(&payout) {
            placed = false;
            let decided = crate::pool::plan::decide_payout(&payout, clock().as_secs().get());
            match try_plan(ledgers, &payout, decided, clock, guard).await? {
                Tried::Sign(fitted) => return Ok(Some(*fitted)),
                Tried::Waits | Tried::Closed => return Ok(None),
                Tried::Undone => continue,
            }
        }
        if !payout.is_icp_swap() {
            return Ok(None);
        }
        match &payout.status {
            PayoutStatus::Opened => pull(ledgers, &payout, clock).await?,
            PayoutStatus::Swapping => swap(ledgers, &payout, clock, guard).await?,
            PayoutStatus::Undoing(_) => {
                return refund(ledgers, &payout, clock, guard).await.map(|()| None)
            }
            _ => return Ok(None),
        }
    }
    Ok(None)
}

fn is_planned(payout: &EvmPayout) -> bool {
    matches!(payout.kind, PayoutKind::IcpSwap(terms) if terms.is_planned())
}

/// What one try of a waiting planned swap's plan did.
enum Tried {
    /// It fits: the order to sign.
    Sign(Box<Fitted>),
    /// It waits, the try counted.
    Waits,
    /// The pool is closed: nothing tried, nothing counted.
    Closed,
    /// It could only revert: its undo began.
    Undone,
}

/// One try of `payout`'s plan: a plan that could only revert is
/// undone at once whatever the pool's guard (an undo pays nothing on Base; its refund on ICP
/// is guarded like the deadline undo's); else the guard is read before any read, so a closed
/// pool reads no scaler and spends no try. Fitted, or the try counted with why it waits.
/// `decided` is the plan's decision before any read (`plan::decide_payout`), made once.
async fn try_plan(
    reads: &impl PlanReads,
    payout: &EvmPayout,
    decided: Option<Result<Decided, Fit>>,
    clock: impl Fn() -> Timestamp + Copy,
    guard: &impl Fn() -> Result<(), String>,
) -> Result<Tried, Stop> {
    let id = payout.id;
    let decided = match decided {
        // the user's ckUSDC back at once
        Some(Err(Fit::Undo(why))) => {
            undo(id, why, clock())?;
            return Ok(Tried::Undone);
        }
        Some(Err(Fit::Wait(why))) => Err(why),
        Some(Ok(decided)) => Ok(decided),
        None => Err("the payout has no plan".to_string()),
    };
    if open(guard).is_err() {
        return Ok(Tried::Closed);
    }
    let why = match decided {
        Ok(decided) => {
            // the gas its signature needs, read beside the fit's own read: one round for both
            let (fitted, ()) = futures::future::join(
                crate::pool::plan::fit(reads, id, decided, clock()),
                reads.gas_ready(),
            )
            .await;
            match fitted {
                Ok(fitted) if open(guard).is_ok() => return Ok(Tried::Sign(Box::new(fitted))),
                // closed during the read: tried again once it opens, not counted
                Ok(_) => {
                    pool::log(&format!(
                        "the pool payout {id}'s plan waits: the pool closed"
                    ));
                    return Ok(Tried::Closed);
                }
                Err(why) => why,
            }
        }
        Err(why) => why,
    };
    pool::log(&format!("the pool payout {id} waits for an order: {why}"));
    crate::pool::plan::count_try(id, why, clock());
    Ok(Tried::Waits)
}

/// A waiting planned swap's plan tried again (the pass, after a try that waited): the order
/// to sign if it fits now, its refund at once if it could only revert, nothing once its tries
/// are spent or it was signed. `decided` is the decision the pass's `queue::next` made.
pub async fn refit(
    ledgers: &(impl Ledgers + PlanReads),
    id: u64,
    decided: Result<Decided, Fit>,
    clock: impl Fn() -> Timestamp + Copy,
    guard: &impl Fn() -> Result<(), String>,
) -> Result<Option<Fitted>, Stop> {
    let Some(payout) = pool_store::payout(id) else {
        return Ok(None);
    };
    // a waiting payout has no order pinned (`order` is set only by `PayoutSigned`)
    if payout.status != PayoutStatus::Waiting
        || !is_planned(&payout)
        || payout.fit_tries.unwrap_or(0) >= types::pool::payout::MAX_FIT_TRIES
    {
        return Ok(None);
    }
    match try_plan(ledgers, &payout, Some(decided), clock, guard).await? {
        Tried::Sign(fitted) => Ok(Some(*fitted)),
        Tried::Waits | Tried::Closed => Ok(None),
        Tried::Undone => drive(ledgers, id, clock, guard).await,
    }
}

/// Why a planned swap the Base pocket cannot pay any more is undone.
pub const BASE_SHORT: &str = "the Base pocket cannot pay it now";

/// Waiting when the Base pocket covers it behind an empty queue; else a planned swap is
/// undone at once (it never queues), and any other payout queued.
pub fn place(id: u64, now: Timestamp) -> Result<(), Stop> {
    let ledger = pool_store::ledger();
    let Some(payout) = pool_store::payout(id) else {
        return Ok(());
    };
    let covered = ledger.lines().queue_len == 0 && payout.base_hold() <= ledger.pockets.base.free;
    if covered {
        record(PoolStep::PayoutWaiting { id }, now)
    } else if is_planned(&payout) {
        undo(id, BASE_SHORT.to_string(), now)
    } else {
        record(PoolStep::PayoutQueued { id }, now)
    }
}

/// The path the token's legs take into ckUSDC, read the way the token goes in.
fn inbound_path(settings: &types::pool::PoolSettings, token: Principal) -> Option<PayoutPath> {
    match settings.path_of(token)? {
        RoutePath::Ckusdc => None,
        RoutePath::Direct { pool } => Some(PayoutPath::Icpswap { pool }),
        RoutePath::ViaIcp { first, second, icp } => Some(PayoutPath::IcpswapVia {
            first: second,
            second: first,
            icp,
        }),
    }
}

async fn pull(
    ledgers: &impl Ledgers,
    payout: &EvmPayout,
    clock: impl Fn() -> Timestamp + Copy,
) -> Result<(), Stop> {
    let terms = terms_of(payout)?;
    let settings = pool_store::ledger()
        .settings
        .ok_or_else(|| Stop::Retry("the pool has no settings".to_string()))?;
    match ledgers
        .pull(
            terms.token_in,
            terms.from,
            terms.amount_in,
            pull_dedup(payout),
        )
        .await
    {
        Ok(block) => {
            // a token no longer listed has no path: its legs refund it
            let attempt = inbound_path(&settings, terms.token_in).map(|path| PayoutAttempt {
                created_at: payout.opened_at,
                memo: evm_payout_ref(payout.id).into_bytes(),
                path,
                amount: Some(terms.amount_in),
                token: Some(PrincipalBytes(terms.token_in)),
            });
            record(
                PoolStep::PayoutPulled {
                    id: payout.id,
                    block,
                    attempt,
                },
                clock(),
            )
        }
        // nothing moved: the payout ends here
        Err(CallError::Refused(why)) => {
            record(
                PoolStep::PayoutUndone {
                    id: payout.id,
                    why: format!("the ledger refused the pull: {why}"),
                    block: None,
                },
                clock(),
            )?;
            Err(Stop::Failed(format!("the ledger refused the pull: {why}")))
        }
        Err(error @ CallError::Expired(_)) => {
            record(
                PoolStep::PayoutStopped {
                    id: payout.id,
                    why: format!("ALERT: the pull's outcome can no longer be known: {error}"),
                },
                clock(),
            )?;
            Err(Stop::Failed(error.to_string()))
        }
        // never sent: nothing pulled, asked again as the same pull (never undone for a moment's
        // trouble)
        Err(error @ (CallError::Unknown(_) | CallError::NotSent(_))) => {
            Err(Stop::Retry(format!("the pull: {error}")))
        }
    }
}

pub(crate) fn undo(id: u64, why: String, now: Timestamp) -> Result<(), Stop> {
    record(PoolStep::PayoutUndoing { id, why }, now)
}

/// The ckUSDC the canister holds of a leg's output: the output less the pool's withdrawal.
fn landed(out: TokenAmount, fee: TokenAmount) -> TokenAmount {
    out.checked_sub(fee).unwrap_or(TokenAmount::ZERO)
}

/// Starts a planned swap's fit's reads beside the sale that ends in ckUSDC, for what its quote
/// says the sale makes. A plan that would not fit that amount reads nothing.
fn read_fit_beside_sale(
    reads: &impl PlanReads,
    payout: &EvmPayout,
    terms: &IcpSwapTerms,
    settings: &types::pool::PoolSettings,
    received: TokenAmount,
    now: Timestamp,
) {
    let (Some(pinned), Some(planned)) = (payout.plan.as_ref(), terms.planned) else {
        return;
    };
    let Some(amount) = plan::payout_of(settings, received, terms.network_fee) else {
        return;
    };
    if let Ok(decided) = crate::pool::plan::decide(pinned, planned, amount, now.as_secs().get()) {
        // a KyberSwap step's route alone is read ahead: an Across step is fitted with no read
        let route = decided
            .swap
            .map(|at| decided.order.steps[at].data.to_vec());
        reads.read_fit_ahead(payout.id, route, amount);
    }
}

async fn swap(
    ledgers: &(impl Ledgers + PlanReads),
    payout: &EvmPayout,
    clock: impl Fn() -> Timestamp + Copy,
    guard: &impl Fn() -> Result<(), String>,
) -> Result<(), Stop> {
    let terms = terms_of(payout)?;
    let settings = pool_store::ledger()
        .settings
        .ok_or_else(|| Stop::Retry("the pool has no settings".to_string()))?;
    let ckusdc = settings.ckusdc_ledger;
    let fee_ck = settings
        .fee_of(ckusdc)
        .ok_or_else(|| Stop::Failed("no ckUSDC fee was read".to_string()))?;
    let known = |received: TokenAmount| -> Result<(), Stop> {
        // a planned swap's premium is the settings' share of what it made
        let amount = if terms.is_planned() {
            plan::payout_of(&settings, received, terms.network_fee)
        } else {
            received
                .checked_sub(terms.premium)
                .and_then(|left| left.checked_sub(terms.network_fee))
        }
        .ok_or_else(|| Stop::Failed("the ckUSDC does not cover the fees".to_string()))?;
        record(
            PoolStep::PayoutAmountKnown {
                id: payout.id,
                amount,
                received: Some(received),
            },
            clock(),
        )
    };
    let Some(progress) = payout.legs.clone() else {
        // ckUSDC in: the amount pulled is the ckUSDC; a token no longer listed goes back
        if terms.token_in == ckusdc {
            return known(terms.amount_in);
        }
        return undo(
            payout.id,
            format!("{} is no longer listed", terms.token_in),
            clock(),
        );
    };
    let attempt = progress
        .attempt
        .ok_or_else(|| Stop::Failed("the legs have no path".to_string()))?;
    // a first sale too close to the deadline could not be paid before it: the token goes back
    // unsold, before any lock or read. A sale begun goes on: its token is already at the pool
    if !progress.swap.begun
        && progress.swap.out.is_none()
        && attempt.path != PayoutPath::Ckusdc
        && too_late_to_sell(clock(), payout.terms.deadline)
    {
        return undo(payout.id, TOO_LATE_TO_SELL.to_string(), clock());
    }
    let fee_in = settings
        .fee_of(terms.token_in)
        .ok_or_else(|| Stop::Failed(format!("no fee was read for {}", terms.token_in)))?;
    // what the user's ckUSDC minimum asks of the last leg's output: the ckUSDC held after its
    // withdrawal to the canister, which takes one fee
    let least = terms
        .min_usdc
        .checked_add(fee_ck)
        .ok_or_else(|| Stop::Failed("min_usdc is too large".to_string()))?;
    // the first leg sells what was pulled less its approval's and its pull's fees
    let in0 = first_leg_in(terms.amount_in, fee_in)
        .ok_or_else(|| Stop::Failed("the amount does not cover the token's fees".to_string()))?;
    let id = evm_payout_ref(payout.id);
    // what `known` will read off the sale that ends in ckUSDC, as its quote says it
    let read_fit = |quoted: TokenAmount| {
        let received = landed(quoted, fee_ck);
        read_fit_beside_sale(ledgers, payout, &terms, &settings, received, clock());
    };
    match attempt.path {
        PayoutPath::Ckusdc => known(terms.amount_in),
        PayoutPath::Icpswap { pool } => {
            let spec = LegSpec {
                id,
                leg: None,
                pool,
                token_in: terms.token_in,
                token_out: ckusdc,
                amount_in: in0,
                least,
                fee_in,
                fee_out: fee_ck,
                pays_out: false,
            };
            match run_leg_beside(ledgers, spec, progress.swap, clock, guard, read_fit).await? {
                LegEnd::Out(out) => known(landed(out, fee_ck)),
                LegEnd::Short(quoted) => undo(
                    payout.id,
                    format!("the pool quotes {quoted}, below the {least} min_usdc needs"),
                    clock(),
                ),
                LegEnd::NoPair => undo(
                    payout.id,
                    "the pool does not trade the pair".to_string(),
                    clock(),
                ),
                LegEnd::NotDone(why) => undo(payout.id, why, clock()),
            }
        }
        PayoutPath::IcpswapVia { first, second, icp } => {
            let fee_icp = settings
                .fee_of(icp)
                .ok_or_else(|| Stop::Failed("no fee was read for ICP".to_string()))?;
            let fees_before_second = fee_icp
                .checked_mul(3_u8)
                .ok_or_else(|| Stop::Failed("the ICP fees overflow".to_string()))?;
            let out0 = match progress.swap.out {
                Some(out) => out,
                None => {
                    // the first pool held for this leg from its first read: what the pool holds
                    // of the canister's is read beside the chained quote, and the leg reads
                    // nothing again
                    let _held = hold_pool(first, id)?;
                    let mut least0 = TokenAmount::ZERO;
                    let mut read0 = None;
                    if !progress.swap.begun {
                        match legs::chained_least(
                            ledgers,
                            (first, terms.token_in, in0),
                            (second, icp, ckusdc),
                            fees_before_second,
                            least,
                            legs::ChainNames {
                                first: "the first pool",
                                second: "the second pool",
                                need: "min_usdc needs",
                            },
                        )
                        .await?
                        {
                            Ok(chained) => {
                                least0 = chained.least;
                                read0 = Some(chained.read);
                            }
                            Err(why) => return undo(payout.id, why, clock()),
                        }
                    }
                    let spec = LegSpec {
                        id,
                        leg: None,
                        pool: first,
                        token_in: terms.token_in,
                        token_out: icp,
                        amount_in: in0,
                        least: least0,
                        fee_in,
                        fee_out: fee_icp,
                        pays_out: false,
                    };
                    match legs::run_with(ledgers, spec, progress.swap, clock, guard, read0).await? {
                        LegEnd::Out(out) => out,
                        LegEnd::Short(quoted) => {
                            return undo(
                                payout.id,
                                format!("the token's ICP pool quotes {quoted}, below {least0}"),
                                clock(),
                            )
                        }
                        LegEnd::NoPair => {
                            return undo(
                                payout.id,
                                "the token's ICP pool does not trade the pair".to_string(),
                                clock(),
                            )
                        }
                        LegEnd::NotDone(why) => return undo(payout.id, why, clock()),
                    }
                }
            };
            let progress = pool_store::payout(payout.id)
                .and_then(|payout| payout.legs)
                .unwrap_or(progress);
            let second_leg = progress.leg(Some(LEG_SECOND));
            let back = progress.leg(Some(LEG_BACK));
            let in1 = out0
                .checked_sub(fees_before_second)
                .unwrap_or(TokenAmount::ZERO);
            if !back.begun && back.out.is_none() && in1 > TokenAmount::ZERO {
                let spec = LegSpec {
                    id,
                    leg: Some(LEG_SECOND),
                    pool: second,
                    token_in: icp,
                    token_out: ckusdc,
                    amount_in: in1,
                    least,
                    fee_in: fee_icp,
                    fee_out: fee_ck,
                    pays_out: false,
                };
                if let LegEnd::Out(out) =
                    run_leg_beside(ledgers, spec, second_leg, clock, guard, read_fit).await?
                {
                    return known(landed(out, fee_ck));
                }
            }
            // the second leg cannot give min_usdc: the ICP goes back into the token
            let progress = pool_store::payout(payout.id)
                .and_then(|payout| payout.legs)
                .unwrap_or(progress);
            let second_leg = progress.leg(Some(LEG_SECOND));
            let held = out0
                .checked_sub(fee_icp)
                .and_then(|left| left.checked_sub(legs::cost_in(&second_leg, fee_icp)?))
                .unwrap_or(TokenAmount::ZERO);
            let amount_back = held
                .checked_sub(fee_icp.checked_mul(2_u8).unwrap_or(TokenAmount::MAX))
                .unwrap_or(TokenAmount::ZERO);
            if amount_back == TokenAmount::ZERO {
                return stop(
                    payout.id,
                    "ALERT: the ICP the first leg bought does not cover the way back",
                    clock(),
                );
            }
            let sold = progress.swap.amount_in.unwrap_or(in0);
            let least_back = way_back_least(sold)
                .ok_or_else(|| Stop::Failed("the token sold overflows".to_string()))?;
            let spec = LegSpec {
                id,
                leg: Some(LEG_BACK),
                pool: first,
                token_in: icp,
                token_out: terms.token_in,
                amount_in: amount_back,
                least: least_back,
                fee_in: fee_icp,
                fee_out: fee_in,
                pays_out: false,
            };
            let back = progress.leg(Some(LEG_BACK));
            match run_leg(ledgers, spec, back, clock, guard).await? {
                LegEnd::Out(_) => undo(
                    payout.id,
                    "the second leg could not give min_usdc; the ICP went back into the token"
                        .to_string(),
                    clock(),
                ),
                // never at any price: once more on the next pass, then a human
                LegEnd::Short(quoted) if back.declined == 0 => {
                    record(
                        PoolStep::SwapDeclined {
                            r#ref: id,
                            why: format!(
                                "the way back quotes {quoted}, below the {least_back} it must give"
                            ),
                            leg: Some(LEG_BACK),
                        },
                        clock(),
                    )?;
                    Err(Stop::Later)
                }
                LegEnd::Short(_) | LegEnd::NoPair | LegEnd::NotDone(_) => stop(
                    payout.id,
                    "ALERT: the ICP could not be swapped back into the token; the swap waits for a human",
                    clock(),
                ),
            }
        }
    }
}

pub(crate) fn stop(id: u64, why: &str, now: Timestamp) -> Result<(), Stop> {
    record(
        PoolStep::PayoutStopped {
            id,
            why: why.to_string(),
        },
        now,
    )?;
    Err(Stop::Failed(why.to_string()))
}

/// One leg, its pool held for it alone and no other leg there unsettled.
async fn run_leg(
    ledgers: &impl Ledgers,
    spec: LegSpec,
    state: types::pool::SwapLeg,
    clock: impl Fn() -> Timestamp + Copy,
    guard: &impl Fn() -> Result<(), String>,
) -> Result<LegEnd, Stop> {
    run_leg_beside(ledgers, spec, state, clock, guard, |_| {}).await
}

async fn run_leg_beside(
    ledgers: &impl Ledgers,
    spec: LegSpec,
    state: types::pool::SwapLeg,
    clock: impl Fn() -> Timestamp + Copy,
    guard: &impl Fn() -> Result<(), String>,
    beside: impl FnOnce(TokenAmount),
) -> Result<LegEnd, Stop> {
    if state.out.is_some() {
        return legs::run_beside(ledgers, spec, state, clock, guard, beside).await;
    }
    let _held = hold_pool(spec.pool, spec.id)?;
    legs::run_beside(ledgers, spec, state, clock, guard, beside).await
}

/// `pool` held for one leg of payout `id` alone, with no other leg there unsettled: what the
/// pool holds of the canister's is then known to be whose.
fn hold_pool(pool: Principal, id: types::hash::PoolRef) -> Result<Leg, Stop> {
    let Some(held) = Leg::take(pool) else {
        return Err(Stop::Retry(format!(
            "another payout's leg is at the ICPSwap pool {pool}"
        )));
    };
    if let Some(other) = read_state(|state| crate::pool::payout::unsettled_at(state, pool, id)) {
        return Err(Stop::Retry(format!(
            "the swap of {other} at the ICPSwap pool {pool} is not settled yet"
        )));
    }
    Ok(held)
}

/// How far below the token its first leg sold a way back from ICP may buy it: wide enough
/// for two pool fees and a price move, so a healthy way back never stops, and never a sale at
/// any price into a pool someone pushed.
pub const WAY_BACK_FLOOR_BPS: u16 = 500;

/// The least the way back from ICP must buy of the token, `sold` being what its first leg
/// sold.
pub fn way_back_least(sold: TokenAmount) -> Option<TokenAmount> {
    plan::sale_floor(sold, 2 * WAY_BACK_FLOOR_BPS).filter(|least| *least > TokenAmount::ZERO)
}

/// What an undone swap gives back, and in which token: its ckUSDC (all it made, less the
/// ledger's fee) once known; else the token, all of it less what its legs spent and the
/// transfer's fee (a way back from ICP adds what it bought). After a ck withdrawal began, what
/// came back to the main account and the network fee when nothing burned, less the transfer's
/// fee: the fees the trip spent are the user's.
pub fn refund_of(
    payout: &EvmPayout,
    settings: &types::pool::PoolSettings,
) -> Option<(Principal, TokenAmount)> {
    let PayoutKind::IcpSwap(terms) = payout.kind else {
        return None;
    };
    if let Some(refundable) = payout.ck_refundable() {
        let fee = settings.fee_of(settings.ckusdc_ledger)?;
        return Some((
            settings.ckusdc_ledger,
            refundable
                .checked_sub(fee)
                .filter(|left| *left > TokenAmount::ZERO)?,
        ));
    }
    if let Some(received) = payout.received {
        let fee = settings.fee_of(settings.ckusdc_ledger)?;
        return Some((
            settings.ckusdc_ledger,
            received
                .checked_sub(fee)
                .filter(|left| *left > TokenAmount::ZERO)?,
        ));
    }
    let fee = settings.fee_of(terms.token_in)?;
    let progress = payout.legs.clone().unwrap_or_default();
    let spent = legs::cost_in(&progress.swap, fee)?;
    let back = progress
        .back
        .and_then(|back| back.out)
        .map_or(TokenAmount::ZERO, |out| landed(out, fee));
    let held = terms.amount_in.checked_sub(spent)?.checked_add(back)?;
    Some((
        terms.token_in,
        held.checked_sub(fee)
            .filter(|left| *left > TokenAmount::ZERO)?,
    ))
}

/// An undo's refund to `refund_to`, with its own dedup pair, then `PayoutUndone`. A refusal
/// stops it for a human; an answer lost is asked again as the same transfer.
async fn refund(
    ledgers: &impl Ledgers,
    payout: &EvmPayout,
    clock: impl Fn() -> Timestamp + Copy,
    guard: &impl Fn() -> Result<(), String>,
) -> Result<(), Stop> {
    let PayoutStatus::Undoing(why) = &payout.status else {
        return Ok(());
    };
    let Undo::Refund { to } = payout.undo else {
        return Err(Stop::Failed("an ICP swap's undo is a refund".to_string()));
    };
    let settings = pool_store::ledger()
        .settings
        .ok_or_else(|| Stop::Retry("the pool has no settings".to_string()))?;
    let Some((ledger, computed)) = refund_of(payout, &settings) else {
        return stop(
            payout.id,
            "ALERT: the refund does not cover its ledger's fee",
            clock(),
        );
    };
    open(guard)?;
    let amount = refund_pinned(payout.id, computed);
    match ledgers
        .transfer(ledger, to, amount, refund_dedup(payout))
        .await
    {
        // the pin dropped only once the undo is written: a write that failed leaves the
        // payout undoing, and its next ask is the same transfer the ledger deduplicates
        Ok(block) => {
            record(
                PoolStep::PayoutUndone {
                    id: payout.id,
                    why: why.clone(),
                    block: Some(block),
                },
                clock(),
            )?;
            refund_answered(payout.id);
            Ok(())
        }
        // asked again as the same refund; one never sent moved nothing
        Err(error @ (CallError::Unknown(_) | CallError::NotSent(_))) => {
            Err(Stop::Retry(format!("the refund: {error}")))
        }
        Err(error) => {
            refund_answered(payout.id);
            stop(
                payout.id,
                &format!("ALERT: the refund was refused: {error}"),
                clock(),
            )
        }
    }
}

/// The amount payout `id`'s undo refund is asked at: the one it was first asked at, else
/// `computed`, pinned from now on. A retry after a lost answer is then the same transfer the
/// ledger deduplicates; recomputed after the ledger's fee changed, it would be another, and
/// the user refunded twice from the pool. Before, every retry recomputed it.
pub(crate) fn refund_pinned(id: u64, computed: TokenAmount) -> TokenAmount {
    crate::storage::timer_state::update(|state| {
        let asked = state.refunds_asked.get_or_insert_with(Default::default);
        let had = asked.contains_key(&id);
        (*asked.entry(id).or_insert(computed), !had)
    })
}

/// Payout `id`'s undo refund was answered: its pinned amount is dropped.
pub(crate) fn refund_answered(id: u64) {
    crate::storage::timer_state::update(|state| {
        let had = state
            .refunds_asked
            .as_mut()
            .is_some_and(|asked| asked.remove(&id).is_some());
        ((), had)
    })
}
