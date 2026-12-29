//! The interface a chain's harness implements, and the vocabulary the suite
//! speaks through it. Nothing here names a chain: whatever differs between
//! chains (how a call is encoded, how an adapter reports a refusal) is the
//! harness's to translate into these terms.

use anoma_rm_risc0::Digest;
use anoma_rm_risc0::aggregation_instance::{AggregationInstance, delta_projective};
use anoma_rm_risc0::delta_proof::DeltaInstance;
use sha3::{Digest as _, Keccak256};

use crate::commitment_tree::FrontierCommitmentTree;
use crate::transaction::Transaction;
use crate::witness::ActionWitnesses;

/// What a protocol adapter did with a transaction it was asked to settle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// It settled it, emitting these events in this order.
    Settled(Vec<Event>),
    Refused(Refusal),
}

/// The deletion criterion of a blob a protocol adapter keeps: it emits the
/// blob as a payload event when it settles the resource carrying it
/// (pa-evm's `DeletionCriterion.Never`, the Solana adapter's
/// `DELETION_CRITERION_NEVER`).
pub const DELETION_CRITERION_NEVER: u32 = 1;

/// An event a protocol adapter emits when it settles a transaction: pa-evm's
/// settlement events, which the Solana adapter mirrors, with only what every
/// chain gives the same way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// A forwarder returned the output its call expected. What it was called
    /// with and returned are in its chain's encoding, so they are not here.
    ForwarderCallExecuted,
    /// A blob of a settled resource's app data the adapter keeps
    /// ([`DELETION_CRITERION_NEVER`]): the resource's tag, the blob's index
    /// in its payload, and the blob's bytes.
    Payload {
        kind: PayloadKind,
        tag: Digest,
        index: u32,
        blob: Vec<u8>,
    },
    /// An action settled.
    ActionExecuted {
        action_tree_root: Digest,
        nullifiers: Vec<Digest>,
        consumed_logic_refs: Vec<Digest>,
        commitments: Vec<Digest>,
        created_logic_refs: Vec<Digest>,
    },
    /// The transaction's commitments made this the latest root.
    CommitmentTreeRootAdded { root: Digest },
    /// The transaction settled; its id is [`transaction_id`]'s.
    TransactionExecuted { transaction_id: Digest },
}

/// The id of the transaction whose aggregation instance is `instance`, which
/// its [`Event::TransactionExecuted`] carries, the hash its delta proof signs:
/// the keccak hash of its action tree roots, in order (the instance's delta
/// message), then the x and the y coordinate of the sum of its actions' deltas.
///
/// # Panics
///
/// If the deltas have no sum with coordinates (a delta is off the curve, or
/// they cancel): no delta proof verifies then, so no adapter settles it.
pub fn transaction_id(instance: &AggregationInstance) -> Digest {
    let deltas: Vec<_> = instance
        .actions
        .iter()
        .map(|action| delta_projective(action).expect("a delta is on the curve"))
        .collect();
    let delta =
        DeltaInstance::new(&deltas, instance.delta_msg()).expect("the deltas do not cancel");
    let point = delta.verifying_key.to_encoded_point(false);
    // Uncompressed SEC1: the 0x04 tag, then the big-endian x and y.
    let id = Keccak256::new()
        .chain_update(&delta.message)
        .chain_update(&point.as_bytes()[1..]);
    Digest::from_bytes(id.finalize().into())
}

/// Which payload of a resource's app data a [`Event::Payload`] blob is from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PayloadKind {
    Resource,
    Discovery,
    External,
    Application,
}

/// Why a protocol adapter refused to settle a transaction: the protocol's
/// reasons, which every chain's adapter checks. A harness decodes its
/// adapter's error into one; an error it cannot decode is not a refusal but a
/// failure of the harness.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The adapter is paused.
    Paused,
    /// A resource's logic ref is on the adapter's denylist for its side:
    /// the one for consumed resources or the one for created resources.
    DeniedLogicRef,
    /// A consumed resource names a commitment tree root the adapter never
    /// stored.
    UnknownRoot,
    /// A consumed resource's nullifier is already spent.
    NullifierSpent,
    /// The transaction's kind tree root is neither the one the adapter
    /// stores nor the empty table's.
    UnacceptedKindTreeRoot,
    /// The aggregation proof does not prove the transaction's actions under
    /// the adapter's compliance verifying key and the transaction's kind tree root.
    InvalidAggregationProof,
    /// An external call returned other than the output its proof expects.
    ExternalCallOutputMismatch,
}

/// An external call the suite makes, to one of the example programs every
/// chain's harness provides.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExternalCall {
    /// Asks the block-time forwarder how `time`, in seconds since the Unix
    /// epoch, compares with the block's, expecting `expected`.
    BlockTime { time: u32, expected: TimeComparison },
}

/// How a block-time forwarder finds the time it is asked about compared with
/// the block's: the byte both chains' example forwarders return (`LT`, `EQ`
/// and `GT` in pa-evm's `BlockTimeForwarder.TimeComparison` and the Solana
/// adapter's `block_time_forwarder`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TimeComparison {
    Before = 0,
    At = 1,
    After = 2,
}

/// A logic ref to add to one of a protocol adapter's denylists: the one for
/// consumed resources when `consumed`, else the one for created resources,
/// as both chains' adapters take it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DeniedLogicRef {
    pub logic_ref: Digest,
    pub consumed: bool,
}

/// A protocol adapter on one chain, with a prover for it.
#[allow(async_fn_in_trait)]
pub trait Environment {
    /// Protocol adapter.
    type ProtocolAdapter: ProtocolAdapter;

    /// Transaction prover.
    type Prover: Prover;

    /// Get a reference to the tx prover.
    fn prover(&self) -> &Self::Prover;

    /// Get a reference to the protocol adapter.
    fn protocol_adapter(&self) -> &Self::ProtocolAdapter;

    /// Get a mut reference to the protocol adapter.
    fn protocol_adapter_mut(&mut self) -> &mut Self::ProtocolAdapter;

    /// The external payload blob of `call`, in this chain's encoding. The
    /// program it calls is ready for the call once this returns.
    async fn external_call(&mut self, call: ExternalCall) -> anyhow::Result<Vec<u32>>;
}

/// Protocol adapter abstraction.
#[allow(async_fn_in_trait)]
pub trait ProtocolAdapter {
    /// Asks the adapter to settle `transaction`, adding its commitments and
    /// nullifiers to the commitment tree and nullifier set. A refusal is an
    /// [`Outcome`]; an error means the harness could not ask, or could not
    /// decode the adapter's answer.
    async fn settle(&mut self, transaction: Transaction) -> anyhow::Result<Outcome>;

    /// The commitment tree as the adapter stores it now, read from the
    /// chain: its commitment count and sides.
    async fn commitment_tree(&self) -> anyhow::Result<FrontierCommitmentTree>;

    /// The latest commitment tree root the adapter stores, read from the
    /// chain.
    async fn latest_root(&self) -> anyhow::Result<Digest>;

    /// As the adapter's owner, makes `root` the kind tree root
    /// it stores: from then on a transaction settles when proven against that
    /// table or against the empty one.
    async fn set_kind_tree_root(&mut self, root: Digest) -> anyhow::Result<()>;

    /// As the adapter's owner, pauses settlement.
    async fn pause(&mut self) -> anyhow::Result<()>;

    /// As the adapter's owner, resumes settlement.
    async fn unpause(&mut self) -> anyhow::Result<()>;

    /// As the adapter's owner, adds each of `logic_refs` to its denylist:
    /// the adapter refuses any transaction consuming a resource whose logic
    /// ref is on the one for consumed resources, or creating one whose logic
    /// ref is on the one for created resources. The adapter refuses the zero
    /// logic ref and one already on its denylist.
    async fn deny_logic_refs(&mut self, logic_refs: &[DeniedLogicRef]) -> anyhow::Result<()>;
}

/// Transaction prover.
#[allow(async_fn_in_trait)]
pub trait Prover {
    /// Prove an ARM transaction.
    ///
    /// Invalid witnesses will result in an error.
    async fn prove(&self, actions: &[ActionWitnesses]) -> anyhow::Result<Transaction>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use anoma_rm_risc0::aggregation_instance::ActionAggregated;

    /// secp256k1's generator G and 2G, as uncompressed SEC1 without the tag.
    const G: &str = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798\
                     483ada7726a3c4655da4fbfc0e1108a8fd17b448a68554199c47d08ffb10d4b8";
    const TWO_G: &str = "c6047f9441ed7d6d3045406e95c07cd85c778e4b8cef3ca7abac09b95c709ee5\
                         1ae168fea63dc339a3c58419466ceaeef7f632653266d0e1236431a950cfe52a";

    fn action(root: u8, delta: &str) -> ActionAggregated {
        // The instance's words hold the big-endian coordinate's bytes in order.
        let words = |hex: &str| -> [u32; 8] {
            std::array::from_fn(|i| u32::from_str_radix(&hex[8 * i..][..8], 16).unwrap().to_be())
        };
        ActionAggregated {
            resource_instances: vec![],
            delta_x: words(&delta[..64]),
            delta_y: words(&delta[64..]),
            action_tree_root: Digest::from_bytes([root; 32]),
        }
    }

    /// The id of two actions is keccak256 of their roots, then 3G, the sum of
    /// their deltas G and 2G (computed independently, with noble).
    #[test]
    fn the_transaction_id_is_the_keccak_of_the_action_tree_roots_and_the_delta() {
        let instance = AggregationInstance {
            compliance_vk: Digest::default(),
            kind_tree_root: Digest::default(),
            actions: vec![action(0x11, G), action(0x22, TWO_G)],
        };
        assert_eq!(
            transaction_id(&instance).to_string(),
            "340bb3634485895ba48fd10949c6ab0e563822125ac0145816fdc78bd98d5953"
        );
    }
}
