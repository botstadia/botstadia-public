//! The ETH an enclave's SubmitKey needs for the work it takes, judged the
//! same by the enclave, which takes no session it couldn't pay for, and by
//! the keeper, which tops it up before that (TRUST.md#submitting-results).

/// The gas a session's anchor and result take, each alone in its batch, with
/// room to spare: a full batch of 40 takes about 2.5 million
/// (TRUST.md#submitting-results).
const SESSION_GAS: u128 = 600_000;

/// The ETH (wei) `sessions` need at `price`, at the fee a first send offers
/// (twice the network's).
pub fn needs(price: u128, sessions: usize) -> u128 {
    price
        .saturating_mul(2)
        .saturating_mul(SESSION_GAS)
        .saturating_mul(sessions as u128)
}
