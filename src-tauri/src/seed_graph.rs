//! Decoupled **Seed-Anchored Artist Graph** (`SeedAnchoredGraph`).
//!
//! Explores artist relationships across multiple depths while keeping the initial seed (`A`)
//! immutable and separating:
//! - **Discovery edges** (`A -> B -> F`): used strictly to find candidate artists.
//! - **Seed validation** (`F -> A`): required for a candidate to be accepted into the graph.
//!
//! Guarantees:
//! 1. The seed remains immutable throughout the graph's lifetime.
//! 2. Transitivity (`A -> B` and `B -> F`) is NEVER accepted as a substitute for a direct link to `A`.
//! 3. Every candidate is validated directly against `A`.
//! 4. Discarded artists do not become accepted nodes and are never expanded further.
//! 5. Already validated/expanded artists are never processed twice.
//! 6. Exploration can proceed across arbitrary depths (`d1`, `d2`, `d3`, ...).
//! 7. Discovery depth never relaxes or alters the validation criterion against `A`.
//!
//! This module is intentionally decoupled from Wikidata, song selection, and playlist ranking:
//! consumers simply read `SeedGraphNodeMeta` as enrichment metadata.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum NodeStatus {
    Seed,
    #[default]
    Pending,
    Accepted,
    /// Validated against immutable seed `A` with NO direct link `X -> A`.
    /// Excluded from graph expansion, while external pools may still retain the artist without bonus.
    NoDirectEdge,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphNeighbor {
    pub key: String,
    pub browse_id: String,
    pub name: String,
}

/// Pure metadata exposed by `SeedAnchoredGraph` for any artist node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SeedGraphNodeMeta {
    pub status: NodeStatus,
    /// `A -> X`: artist appeared directly in the seed's related artists.
    pub direct_from_seed: bool,
    /// `X -> A`: verified direct link from this artist's own related list back to immutable seed `A`.
    pub back_links_to_seed: bool,
    /// `A <-> X`: bidirectional direct relationship with immutable seed `A`.
    pub mutual_with_seed: bool,
    /// Depth at which this node was first discovered (informational only; does NOT alter validation).
    pub discovery_depth: u8,
}

impl SeedGraphNodeMeta {
    /// Additive enrichment bonus for external rankers:
    /// - Mutual direct relation (`A <-> X`): `+18`
    /// - Verified back-link (`X -> A`, any depth): `+14`
    /// - Direct level-1 relation (`A -> X`, not yet mutual): `+6`
    /// - Unvalidated (`Pending`, `~A?`): `+5` neutral (never penalized by validation budget)
    /// - Validated with NO direct link (`NoDirectEdge`, `~Ax`): `0`
    pub fn bonus_score(self) -> i32 {
        if self.mutual_with_seed {
            18
        } else if self.back_links_to_seed {
            14
        } else if self.direct_from_seed {
            6
        } else if self.status == NodeStatus::Pending {
            5
        } else {
            0
        }
    }

    pub fn short_badge(self) -> &'static str {
        if self.mutual_with_seed {
            "A<->"
        } else if self.back_links_to_seed {
            "->A"
        } else if self.direct_from_seed {
            "A->"
        } else if self.status == NodeStatus::NoDirectEdge {
            "~Ax"
        } else if self.status == NodeStatus::Pending {
            "~A?"
        } else {
            ""
        }
    }
}

#[derive(Debug, Clone)]
struct GraphNode {
    browse_id: String,
    name: String,
    meta: SeedGraphNodeMeta,
}

#[derive(Debug, Clone)]
pub struct SeedAnchoredGraph {
    seed_key: String,
    seed_browse_id: String,
    nodes: HashMap<String, GraphNode>,
    /// Conceptual separation: edges used ONLY to discover candidates (`from -> to`).
    discovery_edges: HashSet<(String, String)>,
    /// Nodes whose outgoing related-artists list has already been validated against `A`.
    validated_nodes: HashSet<String>,
    /// Nodes that already used their single cross-region retry (prevents infinite loops).
    retried_nodes: HashSet<String>,
}

impl SeedAnchoredGraph {
    pub fn new(seed_key: String, seed_browse_id: String, seed_name: String) -> Self {
        let mut nodes = HashMap::new();
        nodes.insert(
            seed_key.clone(),
            GraphNode {
                browse_id: seed_browse_id.clone(),
                name: seed_name,
                meta: SeedGraphNodeMeta {
                    status: NodeStatus::Seed,
                    direct_from_seed: false,
                    back_links_to_seed: false,
                    mutual_with_seed: false,
                    discovery_depth: 0,
                },
            },
        );
        Self {
            seed_key,
            seed_browse_id,
            nodes,
            discovery_edges: HashSet::new(),
            validated_nodes: HashSet::new(),
            retried_nodes: HashSet::new(),
        }
    }

    #[allow(dead_code)]
    pub fn seed_key(&self) -> &str {
        &self.seed_key
    }

    #[allow(dead_code)]
    pub fn seed_browse_id(&self) -> &str {
        &self.seed_browse_id
    }

    fn matches_seed(&self, neighbor: &GraphNeighbor) -> bool {
        (!self.seed_browse_id.is_empty() && neighbor.browse_id == self.seed_browse_id)
            || (!self.seed_key.is_empty() && neighbor.key == self.seed_key)
    }

    /// Step 1 (Initialization): ingests direct related artists of immutable seed `A` (`A -> B, C, D`).
    /// Direct level-1 neighbors are accepted with `direct_from_seed = true`; their back-link `B -> A`
    /// can still be recorded later via `record_node_neighbors` to upgrade them to `mutual_with_seed`.
    pub fn ingest_seed_neighbors(&mut self, neighbors: &[GraphNeighbor]) {
        for nb in neighbors {
            if nb.key.is_empty() || self.matches_seed(nb) {
                continue;
            }
            self.discovery_edges
                .insert((self.seed_key.clone(), nb.key.clone()));
            let entry = self
                .nodes
                .entry(nb.key.clone())
                .or_insert_with(|| GraphNode {
                    browse_id: nb.browse_id.clone(),
                    name: nb.name.clone(),
                    meta: SeedGraphNodeMeta {
                        status: NodeStatus::Accepted,
                        direct_from_seed: true,
                        back_links_to_seed: false,
                        mutual_with_seed: false,
                        discovery_depth: 1,
                    },
                });
            entry.meta.direct_from_seed = true;
            entry.meta.status = NodeStatus::Accepted;
            if entry.meta.discovery_depth == 0 || entry.meta.discovery_depth > 1 {
                entry.meta.discovery_depth = 1;
            }
            if entry.meta.back_links_to_seed {
                entry.meta.mutual_with_seed = true;
            }
        }
    }

    /// Steps 2–4 (Exploration & Validation against immutable seed `A`):
    /// Given an artist's own outgoing related-artists list (`neighbors`):
    /// - Validates directly against `A` (`X -> A`), ignoring depth and never assuming transitivity.
    /// - Marks `Accepted` if `direct_from_seed || back_links_to_seed`, otherwise `Discarded`.
    /// - Only `Accepted` nodes contribute new `Pending` discovery candidates (`depth + 1`).
    /// - Idempotent: never re-processes a node already in `validated_nodes`.
    pub fn record_node_neighbors(
        &mut self,
        node_key: &str,
        node_browse_id: &str,
        node_name: &str,
        neighbors: &[GraphNeighbor],
    ) -> NodeStatus {
        if node_key.is_empty() || node_key == self.seed_key {
            return NodeStatus::Seed;
        }
        if self.validated_nodes.contains(node_key) {
            return self
                .nodes
                .get(node_key)
                .map(|n| n.meta.status)
                .unwrap_or(NodeStatus::NoDirectEdge);
        }
        self.validated_nodes.insert(node_key.to_string());

        let has_back_link = neighbors.iter().any(|nb| self.matches_seed(nb));

        let (final_status, node_depth) = {
            let entry = self
                .nodes
                .entry(node_key.to_string())
                .or_insert_with(|| GraphNode {
                    browse_id: node_browse_id.to_string(),
                    name: node_name.to_string(),
                    meta: SeedGraphNodeMeta {
                        status: NodeStatus::Pending,
                        direct_from_seed: false,
                        back_links_to_seed: false,
                        mutual_with_seed: false,
                        discovery_depth: 2,
                    },
                });
            entry.meta.back_links_to_seed = has_back_link;
            entry.meta.mutual_with_seed = entry.meta.direct_from_seed && has_back_link;
            entry.meta.status = if entry.meta.direct_from_seed || has_back_link {
                NodeStatus::Accepted
            } else {
                NodeStatus::NoDirectEdge
            };
            (entry.meta.status, entry.meta.discovery_depth)
        };

        // Property 4: Discarded nodes are NEVER expanded to discover further candidates.
        if final_status != NodeStatus::Accepted {
            return final_status;
        }

        let next_depth = node_depth.saturating_add(1);
        for nb in neighbors {
            if nb.key.is_empty() || self.matches_seed(nb) || nb.key == node_key {
                continue;
            }
            self.discovery_edges
                .insert((node_key.to_string(), nb.key.clone()));
            self.nodes
                .entry(nb.key.clone())
                .or_insert_with(|| GraphNode {
                    browse_id: nb.browse_id.clone(),
                    name: nb.name.clone(),
                    meta: SeedGraphNodeMeta {
                        status: NodeStatus::Pending,
                        direct_from_seed: false,
                        back_links_to_seed: false,
                        mutual_with_seed: false,
                        discovery_depth: next_depth,
                    },
                });
        }

        final_status
    }

    pub fn is_validated(&self, key: &str) -> bool {
        key == self.seed_key || self.validated_nodes.contains(key)
    }

    /// Single cross-region retry (e.g. `US` after `ES` returned `NoDirectEdge` for a ListenBrainz
    /// artist due to carousel rotation). Allowed strictly **once** per node; upgrades `NoDirectEdge`
    /// to `Accepted` (`->A`) if the alternate region contains a direct link back to immutable seed `A`.
    pub fn retry_alternate_region_once(
        &mut self,
        node_key: &str,
        neighbors: &[GraphNeighbor],
    ) -> NodeStatus {
        if node_key.is_empty() || node_key == self.seed_key {
            return NodeStatus::Seed;
        }
        let current = self
            .nodes
            .get(node_key)
            .map(|n| n.meta.status)
            .unwrap_or(NodeStatus::Pending);
        if current != NodeStatus::NoDirectEdge || !self.retried_nodes.insert(node_key.to_string()) {
            return current;
        }
        let has_back_link = neighbors.iter().any(|nb| self.matches_seed(nb));
        if !has_back_link {
            return NodeStatus::NoDirectEdge;
        }
        if let Some(entry) = self.nodes.get_mut(node_key) {
            entry.meta.back_links_to_seed = true;
            entry.meta.mutual_with_seed = entry.meta.direct_from_seed;
            entry.meta.status = NodeStatus::Accepted;
        }
        NodeStatus::Accepted
    }

    #[cfg(test)]
    pub fn has_retried(&self, key: &str) -> bool {
        self.retried_nodes.contains(key)
    }

    pub fn metadata_for(&self, key: &str) -> Option<SeedGraphNodeMeta> {
        self.nodes.get(key).map(|n| n.meta)
    }

    pub fn accepted_count(&self) -> usize {
        self.nodes
            .values()
            .filter(|n| n.meta.status == NodeStatus::Accepted)
            .count()
    }

    pub fn no_edge_count(&self) -> usize {
        self.nodes
            .values()
            .filter(|n| n.meta.status == NodeStatus::NoDirectEdge)
            .count()
    }

    #[allow(dead_code)]
    pub fn pending_candidates(&self, limit: usize) -> Vec<GraphNeighbor> {
        let mut out: Vec<(u8, GraphNeighbor)> = self
            .nodes
            .iter()
            .filter(|(k, n)| {
                n.meta.status == NodeStatus::Pending && !self.validated_nodes.contains(*k)
            })
            .map(|(k, n)| {
                (
                    n.meta.discovery_depth,
                    GraphNeighbor {
                        key: k.clone(),
                        browse_id: n.browse_id.clone(),
                        name: n.name.clone(),
                    },
                )
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.name.cmp(&b.1.name)));
        out.into_iter().take(limit).map(|(_, nb)| nb).collect()
    }

    #[allow(dead_code)]
    pub fn discovery_edge_count(&self) -> usize {
        self.discovery_edges.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nb(key: &str, bid: &str, name: &str) -> GraphNeighbor {
        GraphNeighbor {
            key: key.to_string(),
            browse_id: bid.to_string(),
            name: name.to_string(),
        }
    }

    #[test]
    fn enforces_all_seven_seed_anchored_graph_properties() {
        // Seed A = System Of A Down (immutable core)
        let mut g = SeedAnchoredGraph::new(
            "systemofadown".into(),
            "UCseedA000001".into(),
            "System Of A Down".into(),
        );
        assert_eq!(g.seed_key(), "systemofadown");

        // Step 1: A -> B (Deftones), C (Limp Bizkit), D (Stone Sour)
        g.ingest_seed_neighbors(&[
            nb("deftones", "UCdeftones001", "Deftones"),
            nb("limpbizkit", "UClimpbiz0001", "Limp Bizkit"),
            nb("stonesour", "UCstonesour01", "Stone Sour"),
        ]);
        assert_eq!(g.accepted_count(), 3);
        let b_meta = g.metadata_for("deftones").expect("B exists");
        assert_eq!(b_meta.status, NodeStatus::Accepted);
        assert!(b_meta.direct_from_seed);
        assert!(!b_meta.mutual_with_seed);
        assert_eq!(b_meta.bonus_score(), 6);

        // Step 2: Expand B (Deftones) -> links back to A, and discovers F (Spin Doctors) & I (Korn)
        let b_status = g.record_node_neighbors(
            "deftones",
            "UCdeftones001",
            "Deftones",
            &[
                nb("systemofadown", "UCseedA000001", "System Of A Down"),
                nb("spindoctors", "UCspindoc0001", "Spin Doctors"),
                nb("korn", "UCkorn0000001", "Korn"),
            ],
        );
        assert_eq!(b_status, NodeStatus::Accepted);
        let b_after = g.metadata_for("deftones").unwrap();
        assert!(b_after.mutual_with_seed);
        assert_eq!(b_after.bonus_score(), 18);
        assert_eq!(b_after.short_badge(), "A<->");

        // Property 2: No transitivity — F and I are strictly Pending (~A?, +5 neutral) until validated
        assert_eq!(g.metadata_for("spindoctors").unwrap().status, NodeStatus::Pending);
        assert_eq!(g.metadata_for("spindoctors").unwrap().bonus_score(), 5);
        assert_eq!(g.metadata_for("spindoctors").unwrap().short_badge(), "~A?");
        assert_eq!(g.metadata_for("korn").unwrap().status, NodeStatus::Pending);
        assert_eq!(g.pending_candidates(10).len(), 2);

        // Step 3a: Validate F (Spin Doctors) against A -> NO direct link to A -> NoDirectEdge (~Ax, 0)!
        let f_status = g.record_node_neighbors(
            "spindoctors",
            "UCspindoc0001",
            "Spin Doctors",
            &[nb("ginblossoms", "UCginblos0001", "Gin Blossoms")],
        );
        assert_eq!(f_status, NodeStatus::NoDirectEdge);
        assert_eq!(g.no_edge_count(), 1);
        assert_eq!(g.metadata_for("spindoctors").unwrap().bonus_score(), 0);
        assert_eq!(g.metadata_for("spindoctors").unwrap().short_badge(), "~Ax");
        // Property 4: Discarded node F MUST NOT expand (Gin Blossoms must NOT enter graph)
        assert!(g.metadata_for("ginblossoms").is_none());

        // Step 3b: Validate I (Korn) against A -> HAS direct link I -> A -> Accepted!
        let i_status = g.record_node_neighbors(
            "korn",
            "UCkorn0000001",
            "Korn",
            &[
                nb("systemofadown", "UCseedA000001", "System Of A Down"),
                nb("mudvayne", "UCmudvayne001", "Mudvayne"),
            ],
        );
        assert_eq!(i_status, NodeStatus::Accepted);
        let i_meta = g.metadata_for("korn").unwrap();
        assert!(i_meta.back_links_to_seed);
        assert!(!i_meta.direct_from_seed);
        assert_eq!(i_meta.discovery_depth, 2);
        assert_eq!(i_meta.bonus_score(), 14);
        assert_eq!(i_meta.short_badge(), "->A");

        // Step 4 (Multi-depth): I (depth 2) discovered Mudvayne (depth 3); depth 3 uses the EXACT
        // same direct validation criterion against immutable seed A!
        assert_eq!(g.metadata_for("mudvayne").unwrap().status, NodeStatus::Pending);
        assert_eq!(g.metadata_for("mudvayne").unwrap().discovery_depth, 3);
        let m_status = g.record_node_neighbors(
            "mudvayne",
            "UCmudvayne001",
            "Mudvayne",
            &[nb("systemofadown", "UCseedA000001", "System Of A Down")],
        );
        assert_eq!(m_status, NodeStatus::Accepted);
        assert_eq!(g.metadata_for("mudvayne").unwrap().bonus_score(), 14);

        // Property 5: Re-processing an already validated node is a no-op
        let edges_before = g.discovery_edge_count();
        let repeat = g.record_node_neighbors(
            "spindoctors",
            "UCspindoc0001",
            "Spin Doctors",
            &[nb("systemofadown", "UCseedA000001", "System Of A Down")],
        );
        assert_eq!(repeat, NodeStatus::NoDirectEdge);
        assert_eq!(g.discovery_edge_count(), edges_before);

        // Property 1: Seed remained immutable throughout
        assert_eq!(g.seed_key(), "systemofadown");
        assert_eq!(g.seed_browse_id(), "UCseedA000001");

        // Single cross-region retry: allowed at most ONCE on NoDirectEdge
        let first_retry = g.retry_alternate_region_once(
            "spindoctors",
            &[nb("otherband", "UCother000001", "Other Band")],
        );
        assert_eq!(first_retry, NodeStatus::NoDirectEdge);
        assert!(g.has_retried("spindoctors"));
        // Second retry is a strict no-op even if the payload later mentions A
        let second_retry = g.retry_alternate_region_once(
            "spindoctors",
            &[nb("systemofadown", "UCseedA000001", "System Of A Down")],
        );
        assert_eq!(second_retry, NodeStatus::NoDirectEdge);

        // Positive first cross-region retry (e.g. Megadeth ES ~Ax -> US ->A) upgrades cleanly once
        g.record_node_neighbors("megadeth", "UCmega0000001", "Megadeth", &[]);
        assert_eq!(g.metadata_for("megadeth").unwrap().status, NodeStatus::NoDirectEdge);
        let mega_retry = g.retry_alternate_region_once(
            "megadeth",
            &[nb("systemofadown", "UCseedA000001", "System Of A Down")],
        );
        assert_eq!(mega_retry, NodeStatus::Accepted);
        assert_eq!(g.metadata_for("megadeth").unwrap().short_badge(), "->A");
        assert_eq!(g.metadata_for("megadeth").unwrap().bonus_score(), 14);
    }
}
