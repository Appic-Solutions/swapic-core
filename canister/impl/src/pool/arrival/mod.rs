//! `note_pool_arrival` and the canister's own read of Base (spec 3.1 step 4): the canister
//! reads the receipt itself, finds every USDC transfer to its own address in it, and proves
//! each against the rail that brought it, on logs it reads itself:
//!
//! - SameChain: the Runner's `PaidOut(id, canister, USDC, value)` and Swapic's
//!   `OrderStarted(id, ref, payer)` in the same receipt. A Runner transfer to the canister
//!   that no `PaidOut` explains is a fee step, which the books book, and is no arrival.
//! - CCTP: the USDC minted to the canister (a transfer from the zero address) and the
//!   `MessageReceived` of the pool chain's transmitter whose body mints it to the canister,
//!   burned by Swapic's Runner (`messageSender`) on a chain the canister knows (its domain
//!   and its `TokenMessengerV2`), the envelope in its hook data a Deliver naming the ref.
//!   The order's payer is on the source chain and not in this receipt, so it is not bound.
//! - Eco: the Portal's `IntentFulfilled(intentHash)` on Base, and on the source chain (one
//!   more read) the Portal's `IntentPublished(intentHash)` whose route is
//!   `USDC.transfer(canister, value)` into the pool chain, beside Swapic's one
//!   `OrderStarted(ref, payer)`. The intent's hash commits no source chain, so a copy of it
//!   may be published anywhere: it is the order's only when its creator is the
//!   order's payer, its reward the source chain's USDC, and the source Runner funded it in
//!   full in the same transaction. An intent the canister created is a move's, never a
//!   deposit.
//!
//! - Across (BSC design 6.2.8): the closest `FilledRelay` of the pool chain's SpokePool pin
//!   before the transfer, paired with it by the relay's identity (`pool::across::explain`),
//!   and on the source chain (one more read, at its final block) the order's one
//!   `OrderStarted`, the one deposit the fill repeats field by field, and the Runner's funding
//!   of it (`pool::across::origin_proof`). A transfer from the SpokePool that a relayer refund
//!   leaf or the canister's own claim explains is an Across refund to the canister, credited
//!   to the payouts it owes back (D9).
//!
//! No registration: the canister learns of a deposit only when its
//! USDC arrives. Whoever reports the arrival hands over the deposit's terms, the preimage of
//! the ref the order carries; the canister recomputes the ref and credits the transfer whose
//! proof carries it, checking the terms on what arrived: the parties not sanctioned, the
//! pool open, a swap (with no cap: the per-swap cap is the quoter's) with its ICP fees at
//! least its path's own ckUSDC fees and, on a ckUSDC payout, `arrived - premium - icp_fees` at least `min_out`;
//! a stake within the TVL cap. Terms it does not take hold the transfer for a controller,
//! with the terms and the payer. One deposit per ref: a second arrival under a credited ref
//! is held. A transfer whose proof fails for good is held with its payer when known. A
//! deposit's transfer found without its terms (the canister's own read of Base) waits 24
//! hours for them on the unattributed line, then is held for a controller. Every step of
//! one call is appended in the message that checks it, after the last read, so the same
//! transfer reported twice is credited once. Every receipt a proof reads is read by every
//! node of the subnet and agreed on: no one provider or node makes up a deposit.

#[cfg(test)]
mod tests;

mod memo;
pub use memo::*;

use crate::cctp::parse_address;
use crate::ecdsa;
use crate::evm_reads::TransferRead;
use crate::pool;
use crate::rpc::{self, hex0x, parse_block_number, parse_hash32, Keep, RpcError};
use crate::state::{State, Store};
use crate::storage::events::read_state;
use crate::storage::{config, pool as pool_store};
use serde_json::{json, Value};
use settlement_api::types::pool::{PoolArrival, PoolArrivalOutcome, PoolError};
use std::time::Duration;
use types::hash::PoolRef;
use types::pool::{
    check_arrival, CreditKey, DepositKind, DepositStatus, DepositTerms, OrphanStatus, PoolAccount,
    PoolRail, PoolStep, Registered,
};
use types::swapic::{self, topics, Action, Envelope};
use types::{
    Address, BlockDepth, BlockNumber, ChainId, EvmAddress, Timestamp, TokenAmount, TxHash,
};

/// How long a deposit's transfer found without its terms waits for them before it is a
/// controller's to resolve.
pub const AWAIT_TERMS: Duration = Duration::from_secs(24 * 60 * 60);

/// The terms an arrival's report hands over, the ref they commit to, and the source chain
/// the report names (proven by the Eco read; the pool chain on the other rails).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Given {
    pub terms: DepositTerms,
    pub r#ref: PoolRef,
    pub src_chain: ChainId,
}

/// What a report's terms are judged with beside the fold: why the pool is closed, if it is,
/// and the sanctions set.
pub struct Judge<'a> {
    /// The terms at hand, each under its own ref: a deposit's transfer takes the ones under
    /// its ref.
    pub givens: &'a [Given],
    pub closed: Option<String>,
    pub sanctioned: &'a dyn Fn(&Address) -> bool,
}

impl<'a> Judge<'a> {
    /// A judge of `givens` beside the pool as it is: why it is closed, and the sanctions set.
    /// No terms judge nothing, and read nothing of the pool.
    pub fn of(givens: &'a [Given]) -> Self {
        if givens.is_empty() {
            return Judge::without_terms();
        }
        Judge {
            givens,
            closed: pool::pool_closed(),
            sanctioned: &crate::storage::sanctions::is_sanctioned,
        }
    }

    /// A judge with no terms: every deposit's transfer awaits its own.
    pub fn without_terms() -> Judge<'static> {
        Judge {
            givens: &[],
            closed: None,
            sanctioned: &|_| false,
        }
    }

    /// The terms under `r#ref`, if they are at hand.
    fn given(&self, r#ref: PoolRef) -> Option<&'a Given> {
        self.givens.iter().find(|given| given.r#ref == r#ref)
    }
}

/// The most one receipt read may answer.
const MAX_RECEIPT_BYTES: u64 = 512 * 1024;

/// A chain a CCTP arrival may leave from, as the canister's config names it: its CCTP domain,
/// its `TokenMessengerV2` (a burn's sender), and its Runner (the burn's `messageSender`: the
/// Runner makes an order's burn step).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CctpSource {
    pub domain: u32,
    pub token_messenger: EvmAddress,
    pub runner: EvmAddress,
    /// The chain itself and its Swapic, whose `OrderStarted` carries a deposit's memo.
    pub chain: ChainId,
    pub swapic: EvmAddress,
}

/// The addresses a proof on the pool chain reads, all the canister's own configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PoolChain {
    pub chain: ChainId,
    pub usdc: EvmAddress,
    pub runner: EvmAddress,
    pub swapic: EvmAddress,
    pub transmitter: EvmAddress,
    pub eco_portal: Option<EvmAddress>,
    pub canister: EvmAddress,
    /// Every chain a CCTP arrival may come from.
    pub cctp_sources: Vec<CctpSource>,
    /// Across on the pool chain, when it holds Across's pins there.
    pub across: Option<crate::pool::across::AcrossPool>,
}

/// The addresses an Eco proof reads on the order's own chain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceChain {
    pub chain: ChainId,
    pub swapic: EvmAddress,
    pub eco_portal: Option<EvmAddress>,
    /// The chain's USDC: an intent's reward.
    pub usdc: EvmAddress,
    /// The chain's Runner: an order's funder of its intent.
    pub runner: EvmAddress,
    /// Across's pins on the chain: an Across deposit's proof.
    pub across: Option<types::config::AcrossPins>,
}

impl SourceChain {
    /// What an Across deposit's origin proof reads here, if the chain holds Across's pins.
    fn across(&self) -> Option<crate::pool::across::AcrossSource> {
        Some(crate::pool::across::AcrossSource {
            chain: self.chain,
            swapic: self.swapic,
            runner: self.runner,
            pins: self.across?,
        })
    }
}

/// One log as a receipt carries it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Log {
    pub index: u64,
    pub address: EvmAddress,
    pub topics: Vec<[u8; 32]>,
    pub data: Vec<u8>,
    /// The block's time, in seconds, where the provider gives it.
    pub block_time: Option<u64>,
}

impl Log {
    pub(crate) fn is(&self, emitter: EvmAddress, topic: [u8; 32]) -> bool {
        self.address == emitter && self.topics.first() == Some(&topic)
    }

    /// The log `value` is; its index read as `index` when it carries none.
    fn parse(value: &Value, index: Option<u64>) -> Option<Self> {
        Some(Log {
            index: hex_u64(value.get("logIndex")).or(index)?,
            address: parse_address(value.get("address")?.as_str()?)?,
            topics: value
                .get("topics")?
                .as_array()?
                .iter()
                .map(|topic| parse_hash32(Some(topic)))
                .collect::<Option<_>>()?,
            data: hex_bytes(value.get("data"))?,
            block_time: hex_u64(value.get("blockTimestamp")),
        })
    }
}

/// Every log of a receipt `value` that reads, in order, a removed one left out: what the
/// books' fee reading and the arrival's proof classify alike.
pub fn logs_of(value: &Value) -> Vec<Log> {
    value
        .get("logs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .filter(|(_, log)| log.get("removed").and_then(Value::as_bool) != Some(true))
        .filter_map(|(at, log)| Log::parse(log, u64::try_from(at).ok()))
        .collect()
}

/// A USDC transfer from the Runner to the canister, as one classifier reads it for both the
/// books and the pool: a same-chain order's payout to the canister, which a `PaidOut(id,
/// canister, USDC, value)` of the Runner in the same receipt explains (each payout explains
/// one transfer of its value), or else a relayed order's fee step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunnerTransfer {
    Payout {
        index: u64,
        id: [u8; 32],
        amount: TokenAmount,
    },
    Fee {
        index: u64,
        amount: TokenAmount,
    },
}

/// The Runner's USDC transfers to the canister in `logs`, each classified, in log order. A
/// `PaidOut` explains the nearest transfer of its value before it not explained yet: the Runner
/// logs a payout's transfer and then its `PaidOut`, with no transfer between. Any transfer
/// explained by none is a fee step. So in a transaction that runs several orders (a bundle), a
/// later order's payout never takes an earlier order's fee step of the same value, which would
/// leave that order's burn with no fee and its arrival never finished.
pub fn runner_transfers(
    logs: &[Log],
    usdc: EvmAddress,
    runner: EvmAddress,
    canister: EvmAddress,
) -> Vec<RunnerTransfer> {
    let transfers: Vec<(u64, TokenAmount)> = logs
        .iter()
        .filter(|log| log.is(usdc, topics::transfer()) && log.topics.len() == 3)
        .filter(|log| log.topics[1] == runner.to_word() && log.topics[2] == canister.to_word())
        .filter_map(|log| {
            let value: [u8; 32] = log.data.as_slice().try_into().ok()?;
            Some((log.index, TokenAmount::from_be_bytes(value)))
        })
        .collect();
    let mut explained: Vec<Option<[u8; 32]>> = vec![None; transfers.len()];
    let payouts = logs
        .iter()
        .filter(|log| log.is(runner, topics::paid_out()))
        .filter(|log| log.topics.len() == 3 && log.topics[2] == canister.to_word())
        .filter(|log| log.data.len() == 64 && log.data[..32] == usdc.to_word());
    for log in payouts {
        let amount: [u8; 32] = log.data[32..].try_into().expect("BUG: 64 bytes");
        let amount = TokenAmount::from_be_bytes(amount);
        let nearest = transfers
            .iter()
            .enumerate()
            .rev()
            .find(|(at, (index, value))| {
                *index < log.index && *value == amount && explained[*at].is_none()
            })
            .map(|(at, _)| at);
        if let Some(at) = nearest {
            explained[at] = Some(log.topics[1]);
        }
    }
    transfers
        .into_iter()
        .zip(explained)
        .map(|((index, amount), id)| match id {
            Some(id) => RunnerTransfer::Payout { index, id, amount },
            None => RunnerTransfer::Fee { index, amount },
        })
        .collect()
}

/// A receipt, as far as a proof reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receipt {
    pub tx: TxHash,
    pub block: BlockNumber,
    pub success: bool,
    pub logs: Vec<Log>,
}

fn hex_u64(value: Option<&Value>) -> Option<u64> {
    u64::from_str_radix(value?.as_str()?.strip_prefix("0x")?, 16).ok()
}

fn hex_bytes(value: Option<&Value>) -> Option<Vec<u8>> {
    hex::decode(value?.as_str()?.strip_prefix("0x")?).ok()
}

impl Receipt {
    /// The receipt `value` is, if it is one: its hash, block and status, and its logs, any
    /// a reorg removed left out.
    pub fn parse(value: &Value) -> Option<Self> {
        let tx = TxHash::new(parse_hash32(value.get("transactionHash"))?);
        let block = value
            .get("blockNumber")
            .and_then(Value::as_str)
            .and_then(parse_block_number)?;
        let success = value.get("status").and_then(Value::as_str) == Some("0x1");
        let mut logs = Vec::new();
        for log in value.get("logs")?.as_array()? {
            if log.get("removed").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            logs.push(Log::parse(log, None)?);
        }
        Some(Self {
            tx,
            block,
            success,
            logs,
        })
    }

    /// Every USDC transfer to the canister: its log, sender and value.
    fn transfers_to(&self, chain: &PoolChain) -> Vec<(&Log, EvmAddress, TokenAmount)> {
        self.transfers_of(chain.usdc, chain.canister)
    }

    /// Every transfer of `token` to `to`: its log, sender and value.
    fn transfers_of(
        &self,
        token: EvmAddress,
        to: EvmAddress,
    ) -> Vec<(&Log, EvmAddress, TokenAmount)> {
        self.logs
            .iter()
            .filter(|log| log.is(token, topics::transfer()))
            .filter(|log| log.topics.len() == 3 && log.topics[2] == to.to_word())
            .filter_map(|log| {
                let from = swapic::evm_of_word(log.topics[1])?;
                let value: [u8; 32] = log.data.as_slice().try_into().ok()?;
                Some((log, from, TokenAmount::from_be_bytes(value)))
            })
            // a transfer of nothing proves nothing and is nothing to keep
            .filter(|(_, _, value)| *value > TokenAmount::ZERO)
            .collect()
    }
}

/// What a transfer to the canister proves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Proof {
    /// A deposit under `r#ref`; `payer` the order's, where the chain shows it.
    Deposit {
        r#ref: PoolRef,
        payer: Option<EvmAddress>,
    },
    /// An Eco fill of an intent the canister created beside its own order under `r#ref`: a
    /// rebalance move's arrival, never a deposit.
    Move { r#ref: PoolRef },
    /// No deposit, for good: kept unattributed.
    Orphan {
        payer: Option<EvmAddress>,
        why: String,
    },
    /// Not proven by what this report read (an Eco transfer the given source does not
    /// explain): left uncredited, for the report that brings its own source.
    Unproven { why: String },
    /// An Eco refund read too early: no block every node agrees on can be past its intent's
    /// route deadline before `from` (seconds). Left uncredited, and read again then: a
    /// wait, not a failure.
    TooEarly { from: u64 },
    /// Eco's Portal refunded the canister, the creator, the reward of these unfilled intents
    /// in this transaction: a paid payout's whose intent is one of them, and whose amount this
    /// transfer is, takes it back.
    Refund { intents: Vec<[u8; 32]> },
    /// Across's SpokePool refunded the canister (a relayer refund leaf, or its own claim):
    /// credited to the payouts Across owes back (D9), the rest the canister's own.
    AcrossRefund,
}

/// The intents whose rewards Eco's Portal refunded to the canister in `base`.
fn refunded_intents(base: &Receipt, chain: &PoolChain) -> Vec<[u8; 32]> {
    let Some(portal) = chain.eco_portal else {
        return Vec::new();
    };
    base.logs
        .iter()
        .filter(|log| log.is(portal, topics::intent_refunded()))
        .filter_map(|log| swapic::read_intent_refunded(&log.topics, &log.data))
        .filter(|(_, refundee)| *refundee == chain.canister)
        .map(|(intent, _)| intent)
        .collect()
}

/// One transfer to the canister and what it proves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub credit: CreditKey,
    pub amount: TokenAmount,
    pub block: BlockNumber,
    /// When it arrived: its block's time where the provider gives it.
    pub at: Option<Timestamp>,
    /// The rail it came by: the Runner's same-chain payout, a CCTP mint, or else Eco.
    pub rail: PoolRail,
    pub proof: Proof,
}

/// Why a receipt holds no arrival to record. Nothing is written for any of these.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoArrival {
    Reverted,
    NoTransfer,
    /// Every transfer to the canister is a fee step.
    OnlyFees,
    /// An Eco arrival is proven on its source transaction, and none was read.
    NeedsSource,
}

impl NoArrival {
    pub fn why(&self) -> &'static str {
        match self {
            NoArrival::Reverted => "the transaction reverted",
            NoArrival::NoTransfer => "the receipt moves no USDC to the canister",
            NoArrival::OnlyFees => "every transfer to the canister is a fee step",
            NoArrival::NeedsSource => "an Eco arrival needs its source transaction",
        }
    }
}

/// Whether the receipt holds a transfer only a proof on its source chain can explain (an Across
/// fill, an Eco fill), which needs the source transaction read.
pub fn needs_source(base: &Receipt, chain: &PoolChain) -> bool {
    // an Across fill to the canister is proven on its deposit's own chain: only a transfer
    // a fill pays, never one beside a stranger's fill in the same multicall (a refund leaf the
    // SpokePool executes after another's slow fill is proven here, and was skipped for good)
    let across_fill = chain.across.as_ref().is_some_and(|across| {
        base.transfers_to(chain).iter().any(|(log, from, value)| {
            matches!(
                crate::pool::across::explain(&base.logs, log.index, *from, *value, across, &mut Vec::new()),
                crate::pool::across::Explained::Fill(_)
            )
        })
    });
    if across_fill {
        return true;
    }
    let Some(portal) = chain.eco_portal else {
        return false;
    };
    let fulfilled = base
        .logs
        .iter()
        .any(|log| log.is(portal, topics::intent_fulfilled()));
    fulfilled
        && base
            .transfers_to(chain)
            .iter()
            .any(|(_, from, _)| *from != chain.runner && *from != EvmAddress::ZERO)
}

/// Every transfer to the canister in `base` and what it proves, reading `source` for an Eco
/// arrival.
pub fn find(
    base: &Receipt,
    source: Option<(&Receipt, &SourceChain)>,
    chain: &PoolChain,
) -> Result<Vec<Found>, NoArrival> {
    if !base.success {
        return Err(NoArrival::Reverted);
    }
    let transfers = base.transfers_to(chain);
    if transfers.is_empty() {
        return Err(NoArrival::NoTransfer);
    }
    let runner = runner_transfers(&base.logs, chain.usdc, chain.runner, chain.canister);
    let mut messages = received_messages(base, chain);
    let refunds = refunded_intents(base, chain);
    let mut found = Vec::new();
    // each refund leaf's entry, and each claim, pays one transfer
    let mut across_refunds = Vec::new();
    for (log, from, amount) in transfers {
        if from != chain.runner && from != EvmAddress::ZERO {
            if let Some((rail, proof)) =
                across_proof(base, source, chain, log.index, from, amount, &mut across_refunds)?
            {
                found.push(Found {
                    credit: CreditKey {
                        chain: chain.chain,
                        tx: base.tx,
                        log_index: log.index,
                    },
                    amount,
                    block: base.block,
                    at: log.block_time.and_then(Timestamp::from_secs),
                    rail,
                    proof,
                });
                continue;
            }
        }
        let rail = if from == chain.runner {
            PoolRail::SameChain
        } else if from == EvmAddress::ZERO {
            PoolRail::Cctp
        } else {
            PoolRail::Eco
        };
        let proof = if from == chain.runner {
            let classified = runner.iter().find_map(|transfer| match transfer {
                RunnerTransfer::Payout { index, id, .. } if *index == log.index => Some(Some(*id)),
                RunnerTransfer::Fee { index, .. } if *index == log.index => Some(None),
                _ => None,
            });
            match classified {
                Some(Some(id)) => same_chain(base, chain, id),
                // the fee step of a relayed order: the books' line, never the pool's
                _ => continue,
            }
        } else if from == EvmAddress::ZERO {
            cctp(&mut messages, log.index, chain, amount)
        } else if !refunds.is_empty() {
            // an unfilled payout intent's reward, back to its creator
            Proof::Refund {
                intents: refunds.clone(),
            }
        } else {
            eco(base, source, chain, amount)?
        };
        found.push(Found {
            credit: CreditKey {
                chain: chain.chain,
                tx: base.tx,
                log_index: log.index,
            },
            amount,
            block: base.block,
            at: log.block_time.and_then(Timestamp::from_secs),
            rail,
            proof,
        });
    }
    if found.is_empty() {
        return Err(NoArrival::OnlyFees);
    }
    Ok(found)
}

/// What Across's events say of the canister's transfer at `index` (BSC design 6.2.8, 6.2.9):
/// a fill proven on its source (read for it: none given is `NeedsSource`), a fill that does
/// not match its transfer (held), a refund to the canister, or nothing of Across's (None).
fn across_proof(
    base: &Receipt,
    source: Option<(&Receipt, &SourceChain)>,
    chain: &PoolChain,
    index: u64,
    from: EvmAddress,
    amount: TokenAmount,
    used_refunds: &mut Vec<(u64, usize)>,
) -> Result<Option<(PoolRail, Proof)>, NoArrival> {
    use crate::pool::across::{explain, origin_proof, Explained};
    let Some(pool) = &chain.across else {
        return Ok(None);
    };
    let proof = match explain(&base.logs, index, from, amount, pool, used_refunds) {
        Explained::Nothing => return Ok(None),
        Explained::Refund => Proof::AcrossRefund,
        Explained::Mismatch(why) => Proof::Orphan {
            payer: None,
            why: format!("an Across fill to the canister that does not match it: {why}"),
        },
        Explained::Fill(filled) => {
            let Some((receipt, at)) = source else {
                return Err(NoArrival::NeedsSource);
            };
            match at.across() {
                Some(at) => origin_proof(&filled, receipt, &at, pool),
                None => Proof::Unproven {
                    why: "the source chain holds no Across pins".to_string(),
                },
            }
        }
    };
    Ok(Some((PoolRail::Across, proof)))
}

/// The ref and payer of the order `id` names, from Swapic's `OrderStarted` in `receipt`.
fn order_started(
    receipt: &Receipt,
    swapic: EvmAddress,
    id: Option<[u8; 32]>,
) -> Vec<(PoolRef, Option<EvmAddress>)> {
    receipt
        .logs
        .iter()
        .filter(|log| log.is(swapic, topics::order_started()) && log.topics.len() == 4)
        .filter(|log| id.is_none_or(|id| log.topics[1] == id))
        .map(|log| {
            (
                PoolRef::new(log.topics[2]),
                swapic::evm_of_word(log.topics[3]),
            )
        })
        .collect()
}

fn same_chain(base: &Receipt, chain: &PoolChain, id: [u8; 32]) -> Proof {
    match order_started(base, chain.swapic, Some(id)).as_slice() {
        [(r#ref, payer)] => Proof::Deposit {
            r#ref: *r#ref,
            payer: *payer,
        },
        _ => Proof::Orphan {
            payer: None,
            why: "a payout to the canister with no order started for it".to_string(),
        },
    }
}

/// The burn body's fields a CCTP proof reads.
struct BurnRead<'a> {
    mint_recipient: [u8; 32],
    /// The burn less Circle's fee: what was minted.
    minted: TokenAmount,
    /// Who burned on the source chain.
    message_sender: [u8; 32],
    hook: &'a [u8],
}

/// A version 1 burn body's mint recipient, minted amount, sender and hook data.
fn burn_body(body: &[u8]) -> Option<BurnRead<'_>> {
    let word = |at: usize| -> Option<[u8; 32]> { body.get(at..at + 32)?.try_into().ok() };
    if body.get(..4)? != 1_u32.to_be_bytes() {
        return None;
    }
    let amount = TokenAmount::from_be_bytes(word(68)?);
    let fee = TokenAmount::from_be_bytes(word(164)?);
    Some(BurnRead {
        mint_recipient: word(36)?,
        minted: amount.checked_sub(fee)?,
        message_sender: word(100)?,
        hook: body.get(228..)?,
    })
}

/// The messages the pool chain's transmitter received in `base`, each with its log index:
/// each mint to the canister takes its own, so two mints of one value in one transaction are
/// each matched to their own message.
fn received_messages(base: &Receipt, chain: &PoolChain) -> Vec<(u64, swapic::ReceivedMessage)> {
    base.logs
        .iter()
        .filter(|log| log.is(chain.transmitter, topics::message_received()))
        .filter_map(|log| {
            swapic::read_message_received(&log.topics, &log.data)
                .map(|message| (log.index, message))
        })
        .collect()
}

/// The CCTP proof of a mint to the canister at log `mint`: the first message received after
/// it (the transmitter logs a message after the mint it makes) that mints `amount` to the
/// canister, taken so no other mint reads it.
fn cctp(
    messages: &mut Vec<(u64, swapic::ReceivedMessage)>,
    mint: u64,
    chain: &PoolChain,
    amount: TokenAmount,
) -> Proof {
    let orphan = |why: &str| Proof::Orphan {
        payer: None,
        why: why.to_string(),
    };
    let position = messages.iter().position(|(index, message)| {
        *index > mint
            && burn_body(&message.body).is_some_and(|burn| {
                burn.mint_recipient == chain.canister.to_word() && burn.minted == amount
            })
    });
    let Some(position) = position else {
        return orphan("a mint to the canister that no received message explains");
    };
    let (_, message) = messages.remove(position);
    let burn = burn_body(&message.body).expect("BUG: the burn body was read to match it");
    // a burn Swapic's Runner made on a chain the canister knows, through that chain's
    // TokenMessengerV2: a burn anyone else made carries a ref it does not own
    let ours = chain.cctp_sources.iter().any(|source| {
        source.domain == message.source_domain
            && source.token_messenger.to_word() == message.sender
            && source.runner.to_word() == burn.message_sender
    });
    if !ours {
        return orphan("the burn was not made by Swapic's Runner on a chain the canister knows");
    }
    match Envelope::decode(burn.hook) {
        // the order's payer is on the source chain, which this receipt does not show: the
        // payer is not bound, so only a clean credit may take the ref
        Ok(envelope) if envelope.action == Action::Deliver => Proof::Deposit {
            r#ref: PoolRef::new(envelope.reference),
            payer: None,
        },
        Ok(_) => orphan("the message's envelope is not a Deliver"),
        Err(_) => orphan("the message carries no envelope of ours"),
    }
}

fn eco(
    base: &Receipt,
    source: Option<(&Receipt, &SourceChain)>,
    chain: &PoolChain,
    amount: TokenAmount,
) -> Result<Proof, NoArrival> {
    let orphan = |payer: Option<EvmAddress>, why: &str| {
        Ok(Proof::Orphan {
            payer,
            why: why.to_string(),
        })
    };
    let fulfilled: Vec<[u8; 32]> = chain
        .eco_portal
        .map(|portal| {
            base.logs
                .iter()
                .filter(|log| log.is(portal, topics::intent_fulfilled()) && log.topics.len() >= 2)
                .map(|log| log.topics[1])
                .collect()
        })
        .unwrap_or_default();
    if fulfilled.is_empty() {
        return orphan(None, "a transfer to the canister that proves no deposit");
    }
    let Some((source, at)) = source else {
        return Err(NoArrival::NeedsSource);
    };
    let Some(portal) = at.eco_portal else {
        return Err(NoArrival::NeedsSource);
    };
    // what the given source does not prove is left for the report that brings its own
    // source: never kept as an orphan under a payer borrowed from another transaction
    let unproven = |why: &str| {
        Ok(Proof::Unproven {
            why: why.to_string(),
        })
    };
    let orders = order_started(source, at.swapic, None);
    if !source.success {
        return unproven("the source transaction reverted");
    }
    let delivering: Vec<swapic::PublishedIntent> = source
        .logs
        .iter()
        .filter(|log| log.is(portal, topics::intent_published()))
        .filter_map(|log| swapic::read_intent_published(&log.topics, &log.data))
        .filter(|intent| fulfilled.contains(&intent.intent_hash))
        .filter(|intent| intent.destination == chain.chain.get())
        .filter(|intent| {
            swapic::route_delivery(&intent.route).is_some_and(|(token, to, value)| {
                token == chain.usdc
                    && to == chain.canister
                    && TokenAmount::from_u256(value) == amount
            })
        })
        .collect();
    if delivering.is_empty() {
        return unproven("no intent the source published delivers this transfer to the canister");
    }
    let [(r#ref, payer)] = orders.as_slice() else {
        return unproven("the source transaction holds no single order");
    };
    let Some(payer) = *payer else {
        return unproven("the source order's payer does not read");
    };
    // H-02: the intent's hash commits no source chain, so anyone may publish a copy of it
    // beside an order of their own on any chain Swapic runs on. It is this order's only when
    // its creator is the order's payer (who alone starts an order under that name, as rule 19
    // binds them), its reward this chain's USDC, and this chain's Runner funded it in full in
    // this very transaction
    let funded = |intent: &[u8; 32]| {
        source
            .logs
            .iter()
            .filter(|log| log.is(portal, topics::intent_funded()))
            .filter_map(|log| swapic::read_intent_funded(&log.topics, &log.data))
            .any(|(hash, funder, complete)| hash == *intent && funder == at.runner && complete)
    };
    let bound = delivering.iter().find(|intent| {
        intent.creator == payer
            && intent.reward_native.is_zero()
            && matches!(intent.reward_tokens.as_slice(), [(token, _)] if *token == at.usdc)
            && funded(&intent.intent_hash)
    });
    match bound {
        // the canister's own order: a move's arrival
        Some(intent) if intent.creator == chain.canister => Ok(Proof::Move { r#ref: *r#ref }),
        Some(_) => Ok(Proof::Deposit {
            r#ref: *r#ref,
            payer: Some(payer),
        }),
        None => unproven(
            "the intent that delivers this transfer is not the source order's: not its payer's, \
             not rewarded in the chain's USDC, or not funded in full by its Runner",
        ),
    }
}

/// The payer, and the owner whoever it is: an EVM address as the set keys it, a principal
/// as its text.
fn screened(
    payer: Option<EvmAddress>,
    kind: &DepositKind,
    sanctioned: &dyn Fn(&Address) -> bool,
) -> Option<&'static str> {
    if payer.is_some_and(|payer| sanctioned(&Address::from(payer))) {
        return Some("the payer is sanctioned");
    }
    // anyone can spend from the anonymous principal's accounts, and its shares can never be
    // withdrawn: held with its payer for a refund, as every ICP door refuses it (audit C4)
    if matches!(kind.owner(), PoolAccount::Icp(account) if account.owner == candid::Principal::anonymous())
    {
        return Some("the owner is the anonymous principal, which anyone can spend from");
    }
    let owner = match kind.owner() {
        PoolAccount::Evm(address) => Some(Address::from(address)),
        PoolAccount::Icp(account) => account.owner.to_text().parse::<Address>().ok(),
    };
    owner
        .is_some_and(|owner| sanctioned(&owner))
        .then_some("the owner is sanctioned")
}

/// The terms in one line, kept with a transfer held for a controller.
fn summary(terms: &DepositTerms) -> String {
    let kind = match terms.kind {
        DepositKind::Swap {
            recipient,
            token_out,
            min_out,
        } => format!(
            "swap to {}{} of {token_out}, min_out {min_out}",
            recipient.owner,
            recipient
                .subaccount
                .map(|sub| format!(" subaccount {}", hex::encode(sub)))
                .unwrap_or_default()
        ),
        DepositKind::Stake { owner } => match owner {
            PoolAccount::Evm(address) => format!("stake for {address}"),
            PoolAccount::Icp(account) => format!("stake for {}", account.owner),
        },
    };
    format!(
        "{kind}, premium {}, icp_fees {}, move_fee {}, salt {}",
        terms.premium,
        terms.icp_fees,
        terms.move_fee,
        hex::encode(terms.salt)
    )
}

/// What a deposit's transfer whose terms came makes: its registration and its arrival line
/// (the registration skipped where one waits under the ref already), or why the pool does
/// not take it, with the terms.
fn decide<S: Store>(
    state: &State<S>,
    found: &Found,
    payer: Option<EvmAddress>,
    given: &Given,
    judge: &Judge<'_>,
    now: Timestamp,
) -> Result<Vec<PoolStep>, String> {
    let held = |why: &str| format!("{why}; held with its terms: {}", summary(&given.terms));
    // the source chain a report names is read on Eco only; the other rails are proven in
    // the pool chain's receipt
    let src_chain = match found.rail {
        // proven on the source the report named
        PoolRail::Eco | PoolRail::Across => given.src_chain,
        PoolRail::Cctp | PoolRail::SameChain => found.credit.chain,
    };
    let registration = given
        .terms
        .registration(found.amount, src_chain, payer, found.rail, now);
    // one deposit per ref; a registration left waiting under it (an arrival line refused
    // after it) is the one credited
    let waiting = match state.store().pool_deposit(&given.r#ref) {
        Some(deposit) if deposit.status == DepositStatus::Registered => Some(deposit),
        Some(deposit) => {
            return Err(held(&format!(
                "the ref was credited already ({:?})",
                deposit.status
            )))
        }
        None => None,
    };
    // the memo's least: a copy of the memo paid with less is never this deposit
    if found.amount < given.terms.min_usdc {
        return Err(held(&format!(
            "{} arrived, below the memo's least of {}",
            found.amount, given.terms.min_usdc
        )));
    }
    if let Some(reason) = &judge.closed {
        return Err(held(&format!("the pool is closed: {reason}")));
    }
    if let Some(why) = screened(payer, &given.terms.kind, judge.sanctioned) {
        return Err(held(why));
    }
    let ledger = state.pool();
    let registered = waiting.is_some();
    let deposit = waiting.unwrap_or_else(|| Registered::new(registration.clone()));
    check_arrival(&ledger, &deposit.terms).map_err(|refusal| held(&refusal.to_string()))?;
    if found.amount < deposit.terms.min_usdc {
        return Err(held(&format!(
            "{} arrived, below the {} registered",
            found.amount, deposit.terms.min_usdc
        )));
    }
    ledger
        .arrival_fits(&deposit, found.amount)
        .map_err(|why| held(&format!("{} arrived: {why}", found.amount)))?;
    let mut steps = Vec::with_capacity(2);
    if !registered {
        steps.push(PoolStep::Registered {
            r#ref: given.r#ref,
            deposit: registration,
        });
    }
    steps.push(PoolStep::Arrived {
        r#ref: given.r#ref,
        credit: found.credit,
        amount: found.amount,
        block: found.block,
    });
    Ok(steps)
}

/// What the fold makes of one transfer, judged at `now` (its block's time when known, for
/// its wait for terms): the steps to append, in order (none when it was credited already),
/// or why nothing is (a proof this report does not make, or terms that waited too long).
pub fn steps_for<S: Store>(
    state: &State<S>,
    found: &Found,
    judge: &Judge<'_>,
    now: Timestamp,
) -> Result<Vec<PoolStep>, String> {
    let credited = state.store().is_pool_credited(&found.credit);
    // a rebalance move's arrival, or an Eco refund of its intent: the move's, never a
    // deposit's, and never awaiting terms while its own transaction closes
    if !credited {
        if let Some(step) = crate::pool::rebalance::arrival::step_for(state, found) {
            return Ok(vec![step]);
        }
        if crate::pool::rebalance::arrival::waits_for_its_move(state, found) {
            return Err("a rebalance move's arrival waits for its move".to_string());
        }
    }
    let orphan = |payer: Option<EvmAddress>, why: String| PoolStep::Unattributed {
        credit: found.credit,
        amount: found.amount,
        src_payer: payer,
        why,
        block: found.block,
        r#ref: None,
        awaiting_until: None,
    };
    let (r#ref, payer) = match &found.proof {
        Proof::Unproven { why } => return Err(why.clone()),
        Proof::TooEarly { from } => return Err(format!("too early: its fill is read from {from}")),
        _ if credited
            && !state
                .store()
                .pool_orphan(&found.credit)
                .is_some_and(|orphan| {
                    matches!(orphan.status, OrphanStatus::AwaitingTerms { .. })
                }) =>
        {
            return Ok(Vec::new())
        }
        Proof::Orphan { payer, why } if !credited => return Ok(vec![orphan(*payer, why.clone())]),
        Proof::Orphan { .. } => return Ok(Vec::new()),
        // a move's fill no open move takes: never a deposit's, held for a controller
        Proof::Move { .. } if !credited => {
            return Ok(vec![orphan(
                None,
                "an Eco fill of an intent the canister created, which no open move takes"
                    .to_string(),
            )])
        }
        Proof::Move { .. } => return Ok(Vec::new()),
        Proof::Deposit { r#ref, payer } => (*r#ref, *payer),
        Proof::Refund { .. } | Proof::AcrossRefund if credited => return Ok(Vec::new()),
        Proof::AcrossRefund => return across_refund_step(state, found, now).map(|step| vec![step]),
        Proof::Refund { intents } => {
            // the payout whose intent was refunded, for exactly its amount: one delivering
            // (the refund proves its intent unfilled), or one whose USDC Eco still owes back.
            // A paid payout's never: it is never paid again
            let owed_back = intents.iter().find_map(|intent| {
                let id = state.store().payout_by_intent(&PoolRef::new(*intent))?;
                let payout = state.store().pool_payout(id)?;
                let owes = (payout.status == types::pool::PayoutStatus::Delivering
                    && payout.reclaim.is_none())
                    || payout.reclaim == Some(types::pool::Reclaim::Pending);
                (owes && payout.amount == Some(found.amount)).then_some(id)
            });
            return Ok(vec![match owed_back {
                Some(id) => PoolStep::PayoutRefunded {
                    id,
                    credit: found.credit,
                    amount: found.amount,
                    block: found.block,
                },
                None => orphan(
                    None,
                    "an Eco refund to the canister no payout owed back that amount takes"
                        .to_string(),
                ),
            }]);
        }
    };
    let Some(given) = judge.given(r#ref) else {
        if credited {
            // it awaits its terms already
            return Ok(Vec::new());
        }
        let until = now
            .checked_add(AWAIT_TERMS)
            .unwrap_or(Timestamp::from_nanos(u64::MAX));
        return Ok(vec![PoolStep::Unattributed {
            credit: found.credit,
            amount: found.amount,
            src_payer: payer,
            why: format!("a deposit's transfer awaiting its terms (ref {ref})", ref = r#ref),
            block: found.block,
            r#ref: Some(r#ref),
            awaiting_until: Some(until),
        }]);
    };
    // a closed pool records nothing for a deposit whose terms are at hand: not now, never an
    // orphan, so the same report credits it once the pool reopens (audit C13)
    if let Some(reason) = &judge.closed {
        return Err(format!(
            "the pool is closed: {reason}; the deposit is credited once it reopens"
        ));
    }
    if credited {
        // a transfer awaiting its terms, which came: claimed while it may be
        let awaiting = state
            .store()
            .pool_orphan(&found.credit)
            .map(|orphan| orphan.status);
        if let Some(OrphanStatus::AwaitingTerms { until, .. }) = awaiting {
            if now > until {
                return Err(
                    "the transfer waited for its terms past its 24 hours: it is held for a controller"
                        .to_string(),
                );
            }
        }
        return Ok(match decide(state, found, payer, given, judge, now) {
            Ok(steps) => std::iter::once(PoolStep::TermsClaimed {
                credit: found.credit,
                refused: None,
            })
            .chain(steps)
            .collect(),
            Err(why) => vec![PoolStep::TermsClaimed {
                credit: found.credit,
                refused: Some(why),
            }],
        });
    }
    Ok(match decide(state, found, payer, given, judge, now) {
        Ok(steps) => steps,
        Err(why) => vec![orphan(payer, why)],
    })
}

/// An Across refund to the canister credited (D9): the longest oldest-first prefix of the
/// payouts Across owes back that fits in it, each its whole deposit, the rest the canister's
/// own surplus; held for a controller only when payouts are owed back and not even the
/// oldest fits. Not now while a payout it may pay back still waits for its fill to be read:
/// booked before that read, its deposit would be the canister's surplus and the payout owed
/// back for good, so the reporter asks again and it is credited once the read is in.
fn across_refund_step<S: Store>(
    state: &State<S>,
    found: &Found,
    now: Timestamp,
) -> Result<PoolStep, String> {
    let payouts = across_owed_payouts(state);
    if crate::pool::across::unread_refundable(&payouts, found.amount, now.as_secs().get()) {
        return Err(
            "an Across refund that may pay back a payout whose fill is not read yet: credited \
             once it is read"
                .to_string(),
        );
    }
    let owed = crate::pool::across::owed_back(&payouts);
    let Some(refunded) = crate::pool::across::credited(&owed, found.amount) else {
        return Ok(PoolStep::Unattributed {
            credit: found.credit,
            amount: found.amount,
            src_payer: None,
            why: "an Across refund to the canister that no payout owed back fits: held for a \
                  controller"
                .to_string(),
            block: found.block,
            r#ref: None,
            awaiting_until: None,
        });
    };
    let back = payouts
        .iter()
        .filter(|payout| refunded.contains(&payout.id))
        .filter_map(|payout| payout.amount)
        .fold(TokenAmount::ZERO, |sum, amount| {
            sum.checked_add(amount).unwrap_or(TokenAmount::MAX)
        });
    Ok(PoolStep::AcrossRefunded {
        credit: found.credit,
        amount: found.amount,
        block: found.block,
        refunded,
        surplus: found.amount.checked_sub(back).unwrap_or(TokenAmount::ZERO),
    })
}

/// The payouts whose USDC Across holds or owes back now.
fn across_owed_payouts<S: Store>(state: &State<S>) -> Vec<types::pool::EvmPayout> {
    state
        .pool()
        .lines()
        .across_owed
        .iter()
        .filter_map(|id| state.store().pool_payout(*id))
        .collect()
}

/// Whether `found`, an Across refund to the canister not credited yet, waits for the fill read
/// of a payout it may pay back (as [`steps_for`] answers it: not now): what holds the
/// canister's own read of Base before its transaction until that read is in.
pub fn across_refund_waits<S: Store>(state: &State<S>, found: &Found, now: Timestamp) -> bool {
    found.proof == Proof::AcrossRefund
        && !state.store().is_pool_credited(&found.credit)
        && crate::pool::across::unread_refundable(
            &across_owed_payouts(state),
            found.amount,
            now.as_secs().get(),
        )
}

/// What one report recorded: each transfer's outcome, and why the others were not recorded
/// (unproven by what was read, or refused by the fold). One transfer never stops the rest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recorded {
    pub outcomes: Vec<PoolArrivalOutcome>,
    /// The outcomes of the transfers whose proof carries the report's ref.
    pub mine: Vec<PoolArrivalOutcome>,
    /// Whether any transfer's proof carries the report's ref.
    pub carried: bool,
    pub not: Vec<String>,
}

/// The outcome a transfer's last appended step answers.
fn outcome_of(step: &PoolStep) -> Option<PoolArrivalOutcome> {
    match step {
        PoolStep::Arrived { r#ref, amount, .. } => Some(PoolArrivalOutcome::Credited {
            r#ref: r#ref.into_bytes().to_vec(),
            amount: candid::Nat::from(*amount),
        }),
        PoolStep::Unattributed { amount, why, .. } => Some(PoolArrivalOutcome::Unattributed {
            amount: candid::Nat::from(*amount),
            why: why.clone(),
        }),
        // an Across refund credited back to the payouts it owed, named by the first one's ref;
        // all of it the canister's own: unattributed, as it is booked
        PoolStep::AcrossRefunded {
            refunded, amount, ..
        } => Some(match refunded.first() {
            Some(id) => PoolArrivalOutcome::Credited {
                r#ref: types::pool::evm_payout_ref(*id).into_bytes().to_vec(),
                amount: candid::Nat::from(*amount),
            },
            None => PoolArrivalOutcome::Unattributed {
                amount: candid::Nat::from(*amount),
                why: "an Across refund of the canister's own".to_string(),
            },
        }),
        // an Eco refund credited back to its payout, named by the payout's ref
        PoolStep::PayoutRefunded { id, amount, .. } => Some(PoolArrivalOutcome::Credited {
            r#ref: types::pool::evm_payout_ref(*id).into_bytes().to_vec(),
            amount: candid::Nat::from(*amount),
        }),
        // a rebalance move's arrival or refund, named by the move's ref
        PoolStep::MoveArrived {
            id,
            credited: amount,
            ..
        }
        | PoolStep::MoveRefunded { id, amount, .. } => Some(PoolArrivalOutcome::Credited {
            r#ref: types::pool::move_ref(*id).into_bytes().to_vec(),
            amount: candid::Nat::from(*amount),
        }),
        _ => None,
    }
}

/// Appends what `found` proves, in this message, each transfer on its own: the ones credited
/// already are left out, the unproven ones left for their own report, and a step the fold
/// refuses is noted and the rest of that transfer's steps left out.
pub fn record(found: &[Found], judge: &Judge<'_>, now: Timestamp) -> Recorded {
    let mut recorded = Recorded::default();
    for one in found {
        let mine = matches!(
            &one.proof,
            Proof::Deposit { r#ref, .. } if judge.given(*r#ref).is_some()
        );
        recorded.carried |= mine;
        let steps = match read_state(|state| steps_for(state, one, judge, now)) {
            Ok(steps) => steps,
            Err(why) => {
                recorded.not.push(why);
                continue;
            }
        };
        let mut outcome = None;
        for step in steps {
            let refused_why = match &step {
                PoolStep::TermsClaimed {
                    refused: Some(why), ..
                } => Some(why.clone()),
                _ => None,
            };
            let answer = outcome_of(&step);
            match pool_store::record_at(step, now) {
                Ok(_) => {
                    outcome = answer.or(refused_why.map(|why| PoolArrivalOutcome::Unattributed {
                        amount: candid::Nat::from(one.amount),
                        why,
                    }));
                }
                Err(error) => {
                    pool::log(&format!(
                        "ALERT: the pool arrival {:?} was refused: {error}",
                        one.credit
                    ));
                    recorded.not.push(error.to_string());
                    outcome = None;
                    break;
                }
            }
        }
        if let Some(outcome) = outcome {
            if mine {
                recorded.mine.push(outcome.clone());
            }
            recorded.outcomes.push(outcome);
        }
    }
    recorded
}

/// The chains an Across deposit into the pool on `chain` may come from: BNB Chain alone
/// ([`crate::pool::across::POOL_ORIGIN`]), where the config holds Across's pins for it.
pub fn across_origins(config: &types::Config, chain: ChainId) -> Vec<ChainId> {
    config
        .evm_chains
        .0
        .iter()
        .filter(|(origin, entry)| {
            **origin == crate::pool::across::POOL_ORIGIN
                && **origin != chain
                && entry.across.is_some()
        })
        .map(|(origin, _)| *origin)
        .collect()
}

/// The pool chain's addresses, from the config and the canister's own address.
pub async fn pool_chain() -> Result<PoolChain, PoolError> {
    let config = config::get();
    let chain = config
        .pool_chain
        .ok_or_else(|| PoolError::Closed("no pool chain is configured".to_string()))?;
    let evm = config
        .evm_chains
        .get(chain)
        .ok_or_else(|| PoolError::Closed("the pool chain has no Swapic configured".to_string()))?;
    let canister = ecdsa::canister_address()
        .await
        .map_err(|_| PoolError::Unavailable("the canister's address".to_string()))?;
    let cctp_sources = config
        .evm_chains
        .0
        .iter()
        .filter_map(|(chain, evm)| {
            Some(CctpSource {
                domain: config.cctp_domains.get(*chain)?.get(),
                token_messenger: evm.token_messenger,
                runner: evm.runner,
                chain: *chain,
                swapic: evm.swapic,
            })
        })
        .collect();
    let across = evm.across.map(|pins| crate::pool::across::AcrossPool {
        chain,
        spoke_pool: pins.spoke_pool,
        usdc: evm.usdc,
        canister,
        origins: across_origins(&config, chain),
    });
    Ok(PoolChain {
        chain,
        usdc: evm.usdc,
        runner: evm.runner,
        swapic: evm.swapic,
        transmitter: evm.message_transmitter,
        eco_portal: config.eco_portal,
        canister,
        cctp_sources,
        across,
    })
}

/// A read that answered nothing usable, as the caller is told: ask again.
fn unavailable(error: RpcError) -> PoolError {
    // a receipt too large for the read never grows smaller: asking again changes nothing
    if let RpcError::AnswerTooLarge { cap } = error {
        return PoolError::BadArrival(format!("the receipt is larger than the {cap} bytes read"));
    }
    // the kind only: a provider's text can carry its url and key
    PoolError::Unavailable(format!("the read failed: {:?}", error.kind()))
}

/// How far below the one node's head the block every node reads beside a receipt stands: the
/// head itself may not be at every node's provider yet. The depth is counted from that agreed
/// block, never from the one node's head (a node that lies about the head gains no depth).
pub const HEADER_BEHIND: u64 = 1;

/// The block every node reads beside a receipt, named from the one node's `head`.
pub fn named_block(head: BlockNumber) -> BlockNumber {
    BlockNumber::new(head.get().saturating_sub(HEADER_BEHIND))
}

/// The receipt every node agreed on in `answers` (`[receipt, header]`, read beside the block
/// `named` a little below the head one node read), pure: a receipt of `tx`, and a header of
/// that very block, which every node saw. A head no node agrees is near a block is no depth:
/// asked again.
pub fn agreed_receipt(
    tx: TxHash,
    named: BlockNumber,
    answers: Vec<Result<Value, RpcError>>,
) -> Result<Receipt, PoolError> {
    let mut answers = answers.into_iter();
    let receipt = answers
        .next()
        .ok_or_else(|| PoolError::Unavailable("no receipt answer".to_string()))?
        .map_err(unavailable)?;
    let header = answers
        .next()
        .ok_or_else(|| PoolError::Unavailable("no head answer".to_string()))?
        .map_err(unavailable)?;
    if receipt.is_null() {
        return Err(PoolError::Unavailable(
            "the transaction has no receipt yet".to_string(),
        ));
    }
    let receipt = Receipt::parse(&receipt)
        .filter(|receipt| receipt.tx == tx)
        .ok_or_else(|| PoolError::BadArrival("the receipt does not read".to_string()))?;
    if crate::agreed::Header::parse(&header).map(|header| header.number) != Some(named) {
        return Err(PoolError::Unavailable(
            "the head is not a block every node sees yet".to_string(),
        ));
    }
    Ok(receipt)
}

/// The receipt of `tx` the nodes agreed on in `answers`, read beside the block named from the
/// one node's `head`, and deep enough under that agreed block, pure: the depth is counted from
/// a block every node saw, so a head claimed past the real one names no block and is
/// refused, and one claimed a block past it is judged on the real head.
pub fn based(
    tx: TxHash,
    head: BlockNumber,
    answers: Vec<Result<Value, RpcError>>,
    chain: &PoolChain,
) -> Result<Receipt, PoolError> {
    let named = named_block(head);
    let receipt = agreed_receipt(tx, named, answers)?;
    let largest = receipt
        .transfers_to(chain)
        .into_iter()
        .map(|(_, _, amount)| amount)
        .max()
        .unwrap_or(TokenAmount::ZERO);
    deep_enough(receipt.block, named, chain.chain, largest)?;
    Ok(receipt)
}

/// The pool chain's receipt of `tx` at the crediting depth, read by every node and agreed on
///: one node reads the head, which only names the block every node reads beside the
/// receipt ([`HEADER_BEHIND`] below it); the depth is counted from that agreed block
/// ([`based`]).
pub async fn read_base(chain: &PoolChain, tx: TxHash) -> Result<Receipt, PoolError> {
    read_base_at(chain, tx, None).await
}

/// [`read_base`], `tx` known to be in `block`: a receipt larger than the read (a transaction
/// that also emits thousands of logs, which anyone may send for cents, receiving a CCTP
/// message to the canister first or filling an Across deposit to it) is rebuilt from the
/// block's logs of the emitters a proof reads ([`receipt_from_logs`]). Before, such an
/// arrival could never be read, and its money sat at the canister unbooked.
pub async fn read_base_at(
    chain: &PoolChain,
    tx: TxHash,
    block: Option<BlockNumber>,
) -> Result<Receipt, PoolError> {
    let head = rpc::head(chain.chain)
        .await
        .map_err(|failure| PoolError::Unavailable(format!("the head: {failure:?}")))?;
    let named = named_block(head);
    let header = (
        "eth_getBlockByNumber",
        json!([format!("0x{:x}", named.get()), false]),
        Keep::Header,
    );
    let calls = [
        (
            "eth_getTransactionReceipt",
            json!([hex0x(tx.as_ref())]),
            Keep::Receipt,
        ),
        header.clone(),
    ];
    match rpc::rpc_batch_agreed(chain.chain, &calls, MAX_RECEIPT_BYTES).await {
        Ok(answers) => based(tx, head, answers, chain),
        Err(RpcError::AnswerTooLarge { cap }) => {
            let Some(block) = block else {
                return Err(unavailable(RpcError::AnswerTooLarge { cap }));
            };
            // the cap applies to the raw answer, before the transform keeps the header: a
            // block's, its transaction hashes with it
            let mut header_answer =
                rpc::rpc_batch_agreed(chain.chain, &[header], rpc::MAX_BLOCK_ANSWER_BYTES)
                    .await
                    .map_err(unavailable)?;
            let header = header_answer
                .pop()
                .ok_or_else(|| PoolError::Unavailable("no head answer".to_string()))?
                .map_err(unavailable)?;
            // each page its own agreed outcall at the IC's own cap, so a griefer must bloat one
            // page past 2 MB (zero-value transfers to the canister, orders with long memos),
            // not the whole receipt past 512 KiB
            // every page read whole, or no proof: a receipt judged without a page it needs
            // records a wrong outcome for good (before, a page too large was left out)
            let mut pages = Vec::new();
            for filter in proof_log_filters(chain, block) {
                let calls = [("eth_getLogs", json!([filter]), Keep::Whole)];
                let mut answers = rpc::rpc_batch_agreed(chain.chain, &calls, MAX_LOG_PAGE_BYTES)
                    .await
                    .map_err(|error| match error {
                        RpcError::AnswerTooLarge { cap } => PoolError::BadArrival(format!(
                            "a log page of block {block} is larger than the {cap} bytes the IC \
                             answers: held for a human"
                        )),
                        error => unavailable(error),
                    })?;
                pages.push(
                    answers
                        .pop()
                        .ok_or_else(|| PoolError::Unavailable("no log answer".to_string()))?
                        .map_err(unavailable)?,
                );
            }
            based_on_logs(tx, block, head, &pages, &header, chain)
        }
        Err(error) => Err(unavailable(error)),
    }
}

/// The most one page of a receipt rebuilt from its block's logs may be: the IC's own cap on an
/// outcall's answer.
const MAX_LOG_PAGE_BYTES: u64 = 2_000_000;

/// The `eth_getLogs` filters of `block` that hold every log a pool arrival's proof reads on
/// the pool chain, each read in its own outcall at the IC's own cap: the
/// USDC transfers to the canister minted (CCTP), from the Runner, from the SpokePool, and from
/// anyone (a relayer's fill, a solver's); and the logs of CCTP's MessageTransmitter, the
/// Runner, Swapic, Eco's Portal and Across's SpokePool, each its own.
pub fn proof_log_filters(chain: &PoolChain, block: BlockNumber) -> Vec<Value> {
    let at = format!("0x{:x}", block.get());
    let to_canister = |from: Option<EvmAddress>| {
        json!({
            "address": chain.usdc.to_string(),
            "topics": [
                hex0x(&topics::transfer()),
                from.map(|from| hex0x(&from.to_word())),
                hex0x(&chain.canister.to_word()),
            ],
            "fromBlock": at,
            "toBlock": at,
        })
    };
    let logs_of = |emitter: EvmAddress| {
        json!({
            "address": emitter.to_string(),
            "fromBlock": at,
            "toBlock": at,
        })
    };
    let spoke_pool = chain.across.as_ref().map(|across| across.spoke_pool);
    let mut filters = vec![
        to_canister(Some(EvmAddress::ZERO)),
        to_canister(Some(chain.runner)),
    ];
    filters.extend(spoke_pool.map(|spoke| to_canister(Some(spoke))));
    filters.push(to_canister(None));
    filters.extend([chain.transmitter, chain.runner, chain.swapic].map(logs_of));
    filters.extend(chain.eco_portal.map(logs_of));
    filters.extend(spoke_pool.map(logs_of));
    filters
}

/// `tx`'s receipt in `block` as far as a proof reads it, from the agreed `eth_getLogs`
/// answers of [`proof_log_filters`], pure: its logs among them (any a reorg removed left out),
/// in their order, and a success, since a transaction that reverted leaves no log at all.
/// None of its logs there: not this block's, or it moved nothing a proof reads.
pub fn receipt_from_logs(
    tx: TxHash,
    block: BlockNumber,
    answers: &[Value],
) -> Result<Receipt, PoolError> {
    let tx_text = hex0x(tx.as_ref());
    let mut logs = Vec::new();
    for answer in answers {
        let page = answer
            .as_array()
            .ok_or_else(|| PoolError::Unavailable("a log answer is not a list".to_string()))?;
        for log in page {
            let ours = log
                .get("transactionHash")
                .and_then(Value::as_str)
                .is_some_and(|hash| hash.eq_ignore_ascii_case(&tx_text));
            let removed = log.get("removed").and_then(Value::as_bool) == Some(true);
            let in_block = log
                .get("blockNumber")
                .and_then(Value::as_str)
                .and_then(parse_block_number)
                == Some(block);
            if ours && !removed && in_block {
                logs.push(Log::parse(log, None).ok_or_else(|| {
                    PoolError::BadArrival("a log of the transaction does not read".to_string())
                })?);
            }
        }
    }
    if logs.is_empty() {
        return Err(PoolError::BadArrival(format!(
            "the transaction left no log a proof reads in block {block}"
        )));
    }
    logs.sort_by_key(|log| log.index);
    logs.dedup_by_key(|log| log.index);
    Ok(Receipt {
        tx,
        block,
        success: true,
        logs,
    })
}

/// [`based`] on the agreed `pages` of [`proof_log_filters`] and the agreed `header` of the
/// block named from `head`: the receipt they rebuild, its depth counted from that agreed block.
pub fn based_on_logs(
    tx: TxHash,
    block: BlockNumber,
    head: BlockNumber,
    pages: &[Value],
    header: &Value,
    chain: &PoolChain,
) -> Result<Receipt, PoolError> {
    let named = named_block(head);
    if crate::agreed::Header::parse(header).map(|header| header.number) != Some(named) {
        return Err(PoolError::Unavailable(
            "the head is not a block every node sees yet".to_string(),
        ));
    }
    let receipt = receipt_from_logs(tx, block, pages)?;
    let largest = receipt
        .transfers_to(chain)
        .into_iter()
        .map(|(_, _, amount)| amount)
        .max()
        .unwrap_or(TokenAmount::ZERO);
    deep_enough(receipt.block, named, chain.chain, largest)?;
    Ok(receipt)
}

/// What the agreed `answers` (a receipt of `tx` and the header of the block named from `head`)
/// show `tx` moved of `token` to `to`, pure: the depth counted from a block every node saw, as
/// [`based`] counts it, and the sum of the transfers of a receipt that succeeded.
pub fn agreed_transfer(
    tx: TxHash,
    head: BlockNumber,
    answers: Vec<Result<Value, RpcError>>,
    token: EvmAddress,
    to: EvmAddress,
    depth: BlockDepth,
) -> Result<TransferRead, PoolError> {
    let named = named_block(head);
    let receipt = agreed_receipt(tx, named, answers)?;
    if !types::tx::is_confirmed(receipt.block, named, depth) {
        return Ok(TransferRead::NotYet);
    }
    if !receipt.success {
        return Ok(TransferRead::Reverted);
    }
    let amount = receipt
        .transfers_of(token, to)
        .into_iter()
        .fold(TokenAmount::ZERO, |sum, (_, _, value)| {
            sum.checked_add(value).unwrap_or(TokenAmount::MAX)
        });
    if amount == TokenAmount::ZERO {
        return Ok(TransferRead::NoTransfer);
    }
    Ok(TransferRead::Landed {
        amount,
        block: receipt.block,
    })
}

/// [`crate::evm_reads::transfer_to`] made by every node of the subnet and agreed on, the way
/// [`read_base`] reads a pool arrival: for a transfer whose receipt decides money alone, with
/// no one node's or one provider's word behind it.
pub async fn read_transfer(
    chain: ChainId,
    tx: TxHash,
    token: EvmAddress,
    to: EvmAddress,
    depth: BlockDepth,
) -> Result<TransferRead, PoolError> {
    let head = rpc::head(chain)
        .await
        .map_err(|failure| PoolError::Unavailable(format!("the head: {failure:?}")))?;
    let calls = [
        (
            "eth_getTransactionReceipt",
            json!([hex0x(tx.as_ref())]),
            Keep::Receipt,
        ),
        (
            "eth_getBlockByNumber",
            json!([format!("0x{:x}", named_block(head).get()), false]),
            Keep::Header,
        ),
    ];
    let answers = rpc::rpc_batch_agreed(chain, &calls, MAX_RECEIPT_BYTES)
        .await
        .map_err(unavailable)?;
    agreed_transfer(tx, head, answers, token, to, depth)
}

/// The receipt at `block` is at the pool chain's crediting depth under `head`, or, when its
/// largest transfer to the canister (`largest`) is a large deposit, at the large deposits'
/// depth: not deep yet is asked again, never refused for good.
pub fn deep_enough(
    block: BlockNumber,
    head: BlockNumber,
    chain: ChainId,
    largest: TokenAmount,
) -> Result<(), PoolError> {
    let depth = crate::tx::credit_confirmations(&config::get(), chain)
        .map_err(|_| PoolError::Closed("the pool chain has no depth configured".to_string()))?;
    let needed = match pool_store::ledger()
        .settings
        .map(|settings| settings.large_deposit())
    {
        Some((above, large)) if largest > above => large.max(depth),
        _ => depth,
    };
    if types::tx::is_confirmed(block, head, needed) {
        return Ok(());
    }
    let have = head
        .get()
        .checked_sub(block.get())
        .map_or(0, |behind| behind.saturating_add(1));
    Err(PoolError::NotDeep {
        needed: needed.get().max(1),
        have,
    })
}

/// The source chain's receipt of `tx`, read by every node and agreed on.
pub(crate) async fn read_source(chain: ChainId, tx: TxHash) -> Result<Receipt, PoolError> {
    let calls = [(
        "eth_getTransactionReceipt",
        json!([hex0x(tx.as_ref())]),
        Keep::Receipt,
    )];
    let mut answers = rpc::rpc_batch_agreed(chain, &calls, MAX_RECEIPT_BYTES)
        .await
        .map_err(unavailable)?;
    let receipt = answers
        .pop()
        .ok_or_else(|| PoolError::Unavailable("no receipt answer".to_string()))?
        .map_err(unavailable)?;
    if receipt.is_null() {
        return Err(PoolError::Unavailable(
            "the source transaction has no receipt".to_string(),
        ));
    }
    Receipt::parse(&receipt)
        .filter(|receipt| receipt.tx == tx)
        .ok_or_else(|| PoolError::BadArrival("the source receipt does not read".to_string()))
}

/// The reads of Eco's Portal a refund's proof makes, so a test hands in a fake.
#[allow(async_fn_in_trait)]
pub trait FillReads {
    /// What the destination Portal says of an intent's fill, at a block past its route's
    /// deadline.
    async fn fill(
        &self,
        chain: ChainId,
        intent: [u8; 32],
        route_deadline: u64,
    ) -> Result<types::eco::Fill, String>;
}

/// The destination Portals themselves.
pub struct LivePortal;

impl FillReads for LivePortal {
    async fn fill(
        &self,
        chain: ChainId,
        intent: [u8; 32],
        route_deadline: u64,
    ) -> Result<types::eco::Fill, String> {
        crate::pool::eco::fill(chain, intent, route_deadline).await
    }
}

/// The destination of the intent a refund names, and the time its fill is read past: a
/// paid payout's chain, read past what the queue reads its fill past
/// (`queue::fill_read_after`, one rule for both, so a payout found unfilled is always matched
/// by its refund), or Ethereum for an open Base to ICP move's (its Eco route delivers
/// there), read past its route's deadline, or its order's deadline and the longest route the
/// canister signs when the route does not parse. None for an intent neither took.
pub fn refund_destination<S: Store>(
    state: &State<S>,
    intent: &[u8; 32],
) -> Option<(ChainId, Option<u64>)> {
    if let Some(id) = state.store().payout_by_intent(&PoolRef::new(*intent)) {
        return state.store().pool_payout(id).map(|payout| {
            (
                payout.terms.dst_chain,
                Some(crate::pool::queue::fill_read_after(&payout)),
            )
        });
    }
    crate::pool::rebalance::open_moves(state)
        .into_iter()
        .find(|item| {
            item.intent == Some(*intent) && item.direction == types::pool::MoveDirection::BaseToIcp
        })
        .map(|item| {
            (
                ChainId::ETHEREUM,
                item.order.as_ref().map(crate::pool::eco::fill_read_after),
            )
        })
}

/// An Eco refund reopens a payout or a move only once the canister read the intent's
/// destination Portal itself and it shows the intent never filled (a HIGH of the
/// collected list): open at a block past its route's deadline, every node agreeing (M-03,
/// L-03), or cancelled. A refund of an intent the destination shows filled is
/// held for a human; one whose fill was not read waits for a read that comes back. A refund
/// that names no intent a payout or a move took is left to the fold's own rule.
pub async fn prove_refunds(
    mut found: Vec<Found>,
    reads: &impl FillReads,
    now: Timestamp,
) -> Vec<Found> {
    for one in found.iter_mut() {
        let Proof::Refund { intents } = &one.proof else {
            continue;
        };
        let mut proven = Vec::new();
        let (mut known, mut filled, mut unread, mut unreadable) = (false, false, None, false);
        let mut early: Option<u64> = None;
        for intent in intents.clone() {
            let Some((destination, deadline)) =
                read_state(|state| refund_destination(state, &intent))
            else {
                continue;
            };
            known = true;
            // only a move that pinned no order has no time to read past, and never will
            let Some(deadline) = deadline else {
                unreadable = true;
                continue;
            };
            // read only once a block every node agrees on can be past the deadline, the
            // payouts' own rule (`agreed::fill_wait`): before it the read is too early
            let ready = deadline.saturating_add(crate::agreed::fill_wait_on(destination).as_secs());
            if now.as_secs().get() < ready {
                early = Some(early.map_or(ready, |earlier| earlier.max(ready)));
                continue;
            }
            match reads.fill(destination, intent, deadline).await {
                Ok(types::eco::Fill::Open | types::eco::Fill::Cancelled) => proven.push(intent),
                Ok(types::eco::Fill::Filled) => filled = true,
                Err(why) => unread = Some(why),
            }
        }
        if !known {
            continue;
        }
        one.proof = if !proven.is_empty() {
            Proof::Refund { intents: proven }
        } else if let (Some(why), false) = (unread, filled) {
            Proof::Unproven {
                why: format!("an Eco refund whose intent's fill was not read: {why}"),
            }
        } else if let (Some(from), false) = (early, filled) {
            Proof::TooEarly { from }
        } else if unreadable && !filled {
            Proof::Orphan {
                payer: None,
                why: "an Eco refund of a move's intent whose move pinned no order: held for a \
                      human"
                    .to_string(),
            }
        } else {
            Proof::Orphan {
                payer: None,
                why: "an Eco refund of an intent its destination shows filled: held for a human"
                    .to_string(),
            }
        };
    }
    found
}

/// Reads `base_tx` on the pool chain (and `source` for an Eco arrival) and proves every
/// transfer to the canister in it, recording nothing: what a move's arrival reads.
pub async fn read_found(
    base_tx: TxHash,
    block: Option<BlockNumber>,
    source: Option<(ChainId, TxHash)>,
) -> Result<Vec<Found>, PoolError> {
    let chain = pool_chain().await?;
    let base = read_base_at(&chain, base_tx, block).await?;
    found_in(&chain, &base, source).await
}

/// Every transfer to the canister in `base` proven, `source` read for an Eco arrival.
async fn found_in(
    chain: &PoolChain,
    base: &Receipt,
    source: Option<(ChainId, TxHash)>,
) -> Result<Vec<Found>, PoolError> {
    let source = if needs_source(base, chain) {
        let (src_chain, src_tx) = source
            .ok_or_else(|| PoolError::BadArrival(NoArrival::NeedsSource.why().to_string()))?;
        let at = config::with(|config| {
            config.evm_chains.get(src_chain).map(|evm| SourceChain {
                chain: src_chain,
                swapic: evm.swapic,
                eco_portal: config.eco_portal,
                usdc: evm.usdc,
                runner: evm.runner,
                across: evm.across,
            })
        })
        .ok_or_else(|| {
            PoolError::BadArrival("the source chain is not one Swapic runs on".to_string())
        })?;
        Some((read_source(src_chain, src_tx).await?, at))
    } else {
        None
    };
    let found = find(
        base,
        source.as_ref().map(|(receipt, at)| (receipt, at)),
        chain,
    )
    .map_err(|no| PoolError::BadArrival(no.why().to_string()))?;
    Ok(prove_refunds(found, &LivePortal, pool::now()).await)
}

/// Reads `base_tx` on the pool chain (and `source` for an Eco arrival), proves every
/// transfer to the canister in it, and records them on `given`'s terms.
pub async fn read_and_record(
    base_tx: TxHash,
    block: Option<BlockNumber>,
    source: Option<(ChainId, TxHash)>,
    given: &Given,
) -> Result<Recorded, PoolError> {
    let found = read_found(base_tx, block, source).await?;
    // after the last read: the credited set, the pool's guard and the append are in this
    // one message
    pool::require_running()?;
    Ok(record(
        &found,
        &Judge::of(std::slice::from_ref(given)),
        pool::now(),
    ))
}

/// Whether the canister holds a transfer of `base_tx` awaiting the terms under `r#ref`, its
/// 24 hours not past.
fn awaits_terms(base_tx: TxHash, r#ref: PoolRef, now: Timestamp) -> bool {
    read_state(|state| {
        state
            .store()
            .pool_orphans()
            .into_iter()
            .any(|(key, orphan)| {
                key.tx == base_tx
                    && matches!(orphan.status, OrphanStatus::AwaitingTerms { r#ref: awaited, until }
                    if awaited == r#ref && now <= until)
            })
    })
}

/// Anyone's door (the watcher, or the user's app as a backup): the body of
/// `note_pool_arrival`. The canister trusts only the chain and the fingerprint: the terms
/// credit only the transfer whose proof carries the ref they commit to.
pub async fn note(arrival: PoolArrival) -> Result<PoolArrivalOutcome, PoolError> {
    pool::require_running()?;
    let base_tx = TxHash::new(
        settlement_api::types::pool::bytes32("base_tx", &arrival.base_tx)
            .map_err(PoolError::from)?,
    );
    let source = if arrival.src_tx.is_empty() {
        None
    } else {
        let tx = settlement_api::types::pool::bytes32("src_tx", &arrival.src_tx)
            .map_err(PoolError::from)?;
        Some((ChainId::new(arrival.src_chain), TxHash::new(tx)))
    };
    // no deposit's memo is longer, and nothing is read for one that is
    if arrival
        .memo
        .as_ref()
        .is_some_and(|memo| memo.len() > types::pool::memo::MAX_MEMO_BYTES)
    {
        return Err(PoolError::BadArrival(format!(
            "a memo is at most {} bytes",
            types::pool::memo::MAX_MEMO_BYTES
        )));
    }
    let src_chain = ChainId::new(arrival.src_chain);
    // the reporter's word for where `base_tx` is: read only when its receipt is too large,
    // and only its logs of that block prove anything
    let block = arrival.base_block.map(BlockNumber::new);
    let handed = arrival.memo.is_some();
    // every check that needs no outcall comes first, the memo's decoding among them
    let given = arrival
        .memo
        .as_ref()
        .map(|memo| given_of(memo, src_chain))
        .transpose()?;
    // terms in hand and the pool closed: not now (audit C13), before any read is paid for;
    // the reporter asks again, and the same report credits it once the pool reopens
    if given.is_some() {
        if let Some(reason) = pool::pool_closed() {
            return Err(PoolError::Closed(reason));
        }
    }
    // the cost guard, before any outcall: a report bringing the terms of a transfer the
    // canister already awaits in `base_tx` is one a stranger cannot make without a real
    // transfer, so it never waits behind the shared minute (audit C16)
    let now = pool::now();
    let awaited = given
        .as_ref()
        .is_some_and(|given| awaits_terms(base_tx, given.r#ref, now));
    pool::report_guard::admit(base_tx, now, awaited)?;
    let recorded = match given {
        Some(given) => read_and_record(base_tx, block, source, &given).await?,
        // no memo handed over: the chain's own, or the transfer awaits its terms
        None => read_memo_and_record(base_tx, block, source, src_chain).await?,
    };
    let credited = recorded
        .mine
        .iter()
        .find(|outcome| matches!(outcome, PoolArrivalOutcome::Credited { .. }));
    if let Some(outcome) = credited.or(recorded.mine.first()) {
        return Ok(outcome.clone());
    }
    // no memo anywhere: what was recorded of the receipt, its deposits awaiting their terms
    if !handed && !recorded.carried {
        if let Some(outcome) = recorded.outcomes.first() {
            return Ok(outcome.clone());
        }
    }
    if !recorded.carried {
        return Err(PoolError::BadArrival(
            recorded
                .not
                .first()
                .cloned()
                .unwrap_or_else(|| "no transfer in the receipt carries the terms' ref".to_string()),
        ));
    }
    match recorded.not.first() {
        Some(why) => Err(PoolError::BadArrival(why.clone())),
        None => Err(PoolError::AlreadyCredited),
    }
}
