//! Deterministic watch-party host election and graceful host migration helpers.
//!
//! When the active watch-party host drops or leaves voluntarily, every surviving peer
//! runs [`elect_next_host`] (or constructs a [`HostMigrationPlan`]) over the known room
//! membership to deterministically agree on the next host without requiring a central
//! coordinator or extra consensus round trips.
//!
//! ## Election Priority Order (lowest tuple wins)
//! 1. **NAT Reachability**: Non-symmetric mappings are strictly preferred over symmetric NAT:
//!    [`NatMapping::Open`] (0) < [`NatMapping::EndpointIndependent`] (1) <
//!    [`NatMapping::Unknown`] (2) < [`NatMapping::Symmetric`] (3).
//! 2. **Lowest RTT**: Peers with lower measured round-trip time (`rtt_ms`) are preferred.
//! 3. **Lowest `client_id`**: Strictly monotonic host-assigned client IDs break ties
//!    deterministically across all peers regardless of input order.
//!
//! Candidates with `client_id == 0` (reserved for the outgoing host) are excluded.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use crate::nat::NatMapping;
use crate::transport::ClientSession;
use crate::wire::PeerStatusPayload;

/// Candidate peer eligible for host election during graceful host migration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostCandidate {
    /// Host-assigned unique peer identifier (`0` is reserved for the current host and ignored).
    pub client_id: u32,
    /// Display username of the peer.
    pub username: String,
    /// Known UDP endpoint of the peer, if advertised or observed.
    pub addr: Option<SocketAddr>,
    /// Measured round-trip time in milliseconds.
    pub rtt_ms: u64,
    /// Classified NAT mapping of the peer (non-symmetric mappings are preferred).
    pub nat_mapping: NatMapping,
    /// Whether the peer currently has media loaded.
    pub has_media: bool,
}

impl HostCandidate {
    /// Constructs a new [`HostCandidate`].
    pub fn new(
        client_id: u32,
        username: impl Into<String>,
        addr: Option<SocketAddr>,
        rtt_ms: u64,
        nat_mapping: NatMapping,
        has_media: bool,
    ) -> Self {
        Self {
            client_id,
            username: username.into(),
            addr,
            rtt_ms,
            nat_mapping,
            has_media,
        }
    }

    /// Constructs a [`HostCandidate`] from a tracked [`ClientSession`] and its classified [`NatMapping`].
    pub fn from_session(session: &ClientSession, nat_mapping: NatMapping) -> Self {
        Self {
            client_id: session.client_id,
            username: session.username.clone(),
            addr: Some(session.addr),
            rtt_ms: session.rtt_ms,
            nat_mapping,
            has_media: session.has_media,
        }
    }

    /// Constructs a [`HostCandidate`] from a relayed [`PeerStatusPayload`] carrying
    /// host-observed endpoint metadata (`observed_addr`, `rtt_ms`, `nat_tier`).
    pub fn from_peer_status(status: &PeerStatusPayload) -> Self {
        Self {
            client_id: status.client_id,
            username: status.username.clone(),
            addr: status.observed_addr,
            rtt_ms: u64::from(status.rtt_ms),
            nat_mapping: nat_mapping_from_tier(status.nat_tier),
            has_media: status.has_media,
        }
    }

    /// Returns the deterministic election ranking key `(nat_tier, rtt_ms, client_id)`.
    #[inline]
    pub fn election_key(&self) -> (u8, u64, u32) {
        (nat_election_tier(self.nat_mapping), self.rtt_ms, self.client_id)
    }
}

/// Maps a [`NatMapping`] to its election priority tier (smaller = more preferred).
///
/// Non-symmetric NATs (`Open`, `EndpointIndependent`, `Unknown`) always rank ahead
/// of [`NatMapping::Symmetric`], which cannot accept hole-punched inbound traffic.
#[inline]
pub fn nat_election_tier(mapping: NatMapping) -> u8 {
    match mapping {
        NatMapping::Open => 0,
        NatMapping::EndpointIndependent => 1,
        NatMapping::Unknown => 2,
        NatMapping::Symmetric => 3,
    }
}

/// Converts a wire-encoded NAT election tier back into a [`NatMapping`].
#[inline]
pub fn nat_mapping_from_tier(tier: u8) -> NatMapping {
    match tier {
        0 => NatMapping::Open,
        1 => NatMapping::EndpointIndependent,
        3 => NatMapping::Symmetric,
        _ => NatMapping::Unknown,
    }
}

/// Deterministically elects the next watch-party host from a slice of candidate peers.
///
/// Priority (smallest tuple wins):
/// 1. Non-symmetric NAT (`Open` < `EndpointIndependent` < `Unknown` < `Symmetric`)
/// 2. Lowest RTT (`rtt_ms`)
/// 3. Lowest `client_id`
///
/// Returns `None` if `peers` contains no eligible candidates (`client_id > 0`).
pub fn elect_next_host(peers: &[HostCandidate]) -> Option<u32> {
    peers
        .iter()
        .filter(|c| c.client_id != 0)
        .min_by_key(|c| c.election_key())
        .map(|c| c.client_id)
}

/// Reason a watch-party host migration was triggered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostMigrationReason {
    /// The previous host stopped responding past the silence timeout or closed abruptly.
    HostDropped,
    /// The previous host voluntarily handed off authority before leaving.
    VoluntaryHandoff,
}

/// Snapshot of authoritative media timeline state carried across a host migration.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MigrationTimelineSnapshot {
    /// Media presentation timestamp in milliseconds at handoff.
    pub ref_media_pts_ms: u64,
    /// Commanded playback speed multiplier (e.g. `1.0`).
    pub target_speed: f64,
    /// Whether playback was paused at the moment of handoff.
    pub is_paused: bool,
    /// Last observed room state sequence number; the new host starts at `last_room_sequence + 1`.
    pub last_room_sequence: u64,
}

impl Default for MigrationTimelineSnapshot {
    fn default() -> Self {
        Self {
            ref_media_pts_ms: 0,
            target_speed: 1.0,
            is_paused: true,
            last_room_sequence: 0,
        }
    }
}

/// Deterministic ordered succession plan for migrating host duties when the current host drops.
#[derive(Debug, Clone, PartialEq)]
pub struct HostMigrationPlan {
    /// Previous host's epoch identifier, if known from `HelloAck`.
    pub previous_host_epoch: Option<u32>,
    /// Why host migration was initiated.
    pub reason: HostMigrationReason,
    /// Eligible peers ordered best-first by `(nat_tier, rtt_ms, client_id)`.
    pub succession_order: Vec<HostCandidate>,
    /// Index into `succession_order` currently nominated as the target host.
    pub active_index: usize,
    /// Media timeline state to preserve across promotion.
    pub timeline: MigrationTimelineSnapshot,
}

impl HostMigrationPlan {
    /// Builds a deterministic [`HostMigrationPlan`] from the provided candidate pool.
    ///
    /// Excludes `client_id == 0`, deduplicates repeated `client_id` entries (retaining the
    /// best-ranked entry), and sorts the succession list identically to [`elect_next_host`].
    pub fn new(
        previous_host_epoch: Option<u32>,
        reason: HostMigrationReason,
        candidates: &[HostCandidate],
        timeline: MigrationTimelineSnapshot,
    ) -> Self {
        // Deduplicate by client_id while keeping the best-ranked observation for each peer.
        let mut deduped: BTreeMap<u32, HostCandidate> = BTreeMap::new();
        for cand in candidates.iter().filter(|c| c.client_id != 0) {
            match deduped.get(&cand.client_id) {
                Some(existing) if existing.election_key() <= cand.election_key() => {}
                _ => {
                    deduped.insert(cand.client_id, cand.clone());
                }
            }
        }

        let mut succession_order: Vec<HostCandidate> = deduped.into_values().collect();
        succession_order.sort_by_key(HostCandidate::election_key);

        Self {
            previous_host_epoch,
            reason,
            succession_order,
            active_index: 0,
            timeline,
        }
    }

    /// Returns the currently nominated host candidate, or `None` if all candidates are exhausted.
    pub fn current_nominee(&self) -> Option<&HostCandidate> {
        self.succession_order.get(self.active_index)
    }

    /// Returns the `client_id` of the currently nominated host, if any.
    pub fn elected_host_id(&self) -> Option<u32> {
        self.current_nominee().map(|c| c.client_id)
    }

    /// Returns `true` if `local_client_id` is the currently nominated host.
    pub fn is_local_elected(&self, local_client_id: u32) -> bool {
        local_client_id != 0 && self.elected_host_id() == Some(local_client_id)
    }

    /// Returns the number of candidates remaining (including the current nominee).
    pub fn remaining_candidates(&self) -> usize {
        self.succession_order.len().saturating_sub(self.active_index)
    }

    /// Advances to the next fallback candidate if the current nominee failed to take over.
    ///
    /// Returns the new nominee, or `None` if the succession list is exhausted.
    pub fn advance_fallback(&mut self) -> Option<&HostCandidate> {
        if self.active_index < self.succession_order.len() {
            self.active_index += 1;
        }
        self.current_nominee()
    }

    /// Evaluates the plan from the perspective of `local_client_id`, producing the concrete
    /// [`HostMigrationEvent`] the local node should execute.
    pub fn evaluate_for_local(&self, local_client_id: u32) -> HostMigrationEvent {
        let Some(nominee) = self.current_nominee() else {
            return HostMigrationEvent::MigrationExhausted {
                reason: self.reason,
            };
        };

        if nominee.client_id == local_client_id {
            let remaining_peers = self
                .succession_order
                .iter()
                .skip(self.active_index + 1)
                .cloned()
                .collect();
            HostMigrationEvent::PromoteToHost {
                new_host_client_id: nominee.client_id,
                new_host_username: nominee.username.clone(),
                timeline: self.timeline,
                remaining_peers,
            }
        } else {
            HostMigrationEvent::ReconnectToNewHost {
                new_host_client_id: nominee.client_id,
                new_host_username: nominee.username.clone(),
                new_host_addr: nominee.addr,
                timeline: self.timeline,
            }
        }
    }
}

/// Concrete migration action emitted for a peer when evaluating a [`HostMigrationPlan`].
#[derive(Debug, Clone, PartialEq)]
pub enum HostMigrationEvent {
    /// This peer won the deterministic election and should promote itself to host.
    PromoteToHost {
        /// Client ID of the newly promoted host.
        new_host_client_id: u32,
        /// Username of the newly promoted host.
        new_host_username: String,
        /// Timeline snapshot used to seed the new [`crate::HostServer`].
        timeline: MigrationTimelineSnapshot,
        /// Surviving peers expected to reconnect to this host.
        remaining_peers: Vec<HostCandidate>,
    },
    /// Another peer won the election; this client should migrate its connection to the new host.
    ReconnectToNewHost {
        /// Client ID of the elected new host.
        new_host_client_id: u32,
        /// Username of the elected new host.
        new_host_username: String,
        /// Known UDP endpoint of the new host, if advertised.
        new_host_addr: Option<SocketAddr>,
        /// Timeline snapshot held while reconnecting.
        timeline: MigrationTimelineSnapshot,
    },
    /// No eligible candidates remain to host the watch party.
    MigrationExhausted {
        /// Original reason migration was initiated.
        reason: HostMigrationReason,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(id: u32, rtt_ms: u64, nat: NatMapping) -> HostCandidate {
        HostCandidate::new(
            id,
            format!("Peer{}", id),
            Some(format!("127.0.0.1:{}", 5000 + id).parse().unwrap()),
            rtt_ms,
            nat,
            true,
        )
    }

    #[test]
    fn test_elect_next_host_prefers_non_symmetric_nat_then_rtt_then_client_id() {
        // Empty and host-only lists yield None
        assert_eq!(elect_next_host(&[]), None);
        assert_eq!(elect_next_host(&[cand(0, 5, NatMapping::Open)]), None);

        // Non-symmetric NAT beats lower RTT symmetric NAT
        let peers = vec![
            cand(1, 5, NatMapping::Symmetric),
            cand(7, 90, NatMapping::EndpointIndependent),
            cand(3, 120, NatMapping::Open),
        ];
        assert_eq!(elect_next_host(&peers), Some(3)); // Open beats EndpointIndependent beats Symmetric

        // Within same NAT tier, lowest RTT wins
        let peers_rtt = vec![
            cand(2, 60, NatMapping::EndpointIndependent),
            cand(9, 25, NatMapping::EndpointIndependent),
            cand(5, 45, NatMapping::EndpointIndependent),
        ];
        assert_eq!(elect_next_host(&peers_rtt), Some(9));

        // Within same NAT tier and RTT, lowest client_id breaks ties deterministically
        let peers_tie = vec![
            cand(12, 30, NatMapping::EndpointIndependent),
            cand(4, 30, NatMapping::EndpointIndependent),
            cand(8, 30, NatMapping::EndpointIndependent),
        ];
        assert_eq!(elect_next_host(&peers_tie), Some(4));

        // Graceful fallback when all remaining peers are Symmetric NAT
        let all_sym = vec![
            cand(6, 40, NatMapping::Symmetric),
            cand(2, 40, NatMapping::Symmetric),
            cand(9, 20, NatMapping::Symmetric),
        ];
        assert_eq!(elect_next_host(&all_sym), Some(9));
    }

    #[test]
    fn test_elect_next_host_is_permutation_invariant() {
        let a = cand(1, 50, NatMapping::Symmetric);
        let b = cand(4, 35, NatMapping::EndpointIndependent);
        let c = cand(2, 35, NatMapping::EndpointIndependent);
        let d = cand(8, 10, NatMapping::Unknown);

        let perms = [
            vec![a.clone(), b.clone(), c.clone(), d.clone()],
            vec![d.clone(), c.clone(), b.clone(), a.clone()],
            vec![b.clone(), a.clone(), d.clone(), c.clone()],
            vec![c.clone(), d.clone(), a.clone(), b.clone()],
        ];
        for p in &perms {
            assert_eq!(elect_next_host(p), Some(2));
        }
    }

    #[test]
    fn test_host_migration_plan_promotion_reconnect_and_fallback() {
        let timeline = MigrationTimelineSnapshot {
            ref_media_pts_ms: 42_500,
            target_speed: 1.0,
            is_paused: false,
            last_room_sequence: 99,
        };
        let peers = vec![
            cand(0, 1, NatMapping::Open), // ignored host id
            cand(5, 80, NatMapping::Symmetric),
            cand(3, 20, NatMapping::EndpointIndependent),
            cand(2, 40, NatMapping::Open),
            cand(2, 60, NatMapping::Open), // duplicate client_id deduplicated
        ];

        let mut plan = HostMigrationPlan::new(
            Some(0xBEEF),
            HostMigrationReason::HostDropped,
            &peers,
            timeline,
        );

        assert_eq!(plan.remaining_candidates(), 3);
        assert_eq!(plan.elected_host_id(), Some(2));
        assert!(plan.is_local_elected(2));
        assert!(!plan.is_local_elected(3));

        // Peer 2 sees PromoteToHost with remaining peers [3, 5]
        match plan.evaluate_for_local(2) {
            HostMigrationEvent::PromoteToHost {
                new_host_client_id,
                remaining_peers,
                timeline: tl,
                ..
            } => {
                assert_eq!(new_host_client_id, 2);
                assert_eq!(tl.ref_media_pts_ms, 42_500);
                let ids: Vec<u32> = remaining_peers.iter().map(|p| p.client_id).collect();
                assert_eq!(ids, vec![3, 5]);
            }
            other => panic!("expected PromoteToHost, got {:?}", other),
        }

        // Peer 3 sees ReconnectToNewHost targeting Peer 2
        match plan.evaluate_for_local(3) {
            HostMigrationEvent::ReconnectToNewHost {
                new_host_client_id,
                new_host_addr,
                ..
            } => {
                assert_eq!(new_host_client_id, 2);
                assert_eq!(new_host_addr, Some("127.0.0.1:5002".parse().unwrap()));
            }
            other => panic!("expected ReconnectToNewHost, got {:?}", other),
        }

        // If Peer 2 fails to take over, fallback elects Peer 3, then Peer 5, then Exhausted
        assert_eq!(plan.advance_fallback().map(|c| c.client_id), Some(3));
        assert!(plan.is_local_elected(3));
        assert_eq!(plan.advance_fallback().map(|c| c.client_id), Some(5));
        assert!(plan.advance_fallback().is_none());
        assert_eq!(
            plan.evaluate_for_local(5),
            HostMigrationEvent::MigrationExhausted {
                reason: HostMigrationReason::HostDropped,
            }
        );
    }
}
