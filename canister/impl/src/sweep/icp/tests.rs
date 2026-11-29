use super::*;

fn ask(asset: SweepAsset) -> IcpSweepAsk {
    IcpSweepAsk {
        asset,
        to: IcpAccount {
            owner: Principal::from_slice(&[7; 10]),
            subaccount: None,
        },
        amount: TokenAmount::from(1_000_u32),
        created_at: Timestamp::from_nanos(1),
    }
}

/// C17 of the review (2026-11-29): a sweep whose transfer was never answered is asked again
/// hourly, and a second sweep of the same asset meanwhile could send twice what the canister
/// may spare, the rest out of what users' swaps hold. A second sweep of that asset waits; one
/// of another asset goes on.
#[test]
fn a_sweep_waits_for_an_unanswered_one_of_its_asset() {
    let asks = std::collections::BTreeMap::from([(4, ask(SweepAsset::Icp))]);
    assert_eq!(pending(&asks, SweepAsset::Icp), Some(4));
    assert_eq!(pending(&asks, SweepAsset::CkEth), None);
    assert_eq!(pending(&Default::default(), SweepAsset::Icp), None);
}

/// The hourly retry of a lost sweep asks nothing while the canister is halted or its asset
/// holds users' money, as the door asks nothing then.
#[test]
fn a_lost_sweep_is_not_asked_again_while_halted_or_busy() {
    assert_eq!(retry_held(false, None), None);
    assert!(retry_held(true, None).is_some());
    assert_eq!(
        retry_held(false, Some("users' ICP is held".to_string())),
        Some("users' ICP is held".to_string())
    );
}
