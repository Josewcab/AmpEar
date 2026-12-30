> **Language:** [Español](DISCOVER_ALGORITHM.md) | **English** · **Project:** [AmpEar](README.en.md) · **Author:** Jose Cabrera (*AmaruDev*)

# Zero-Account Seed-Anchored Music Radio Algorithm (*Selfish Seed Radio*)

**Technical specification and architecture note for AmpEar's `Discover` engine (`ALGO_VERSION = v3`)**

---

## Abstract

Most song-seeded radio engines rely on long-term user listening histories, proprietary deep-learning embeddings, or naive random walks over "related artists" graphs. When designing a **zero-account, zero-cookie, zero-telemetry** (*local-first*) music radio engine, naive graph traversal suffers from four well-documented failure modes:

1. **Transitive semantic drift:** if seed artist $A$ links to $B$ and $B$ links to $F$, assuming transitivity ($A \to B \to F \implies A \sim F$) causes the station to drift into unrelated genres within 2–3 hops.
2. **Mega-hub gravity & single-viral-hit distortion:** artists with hundreds of millions of monthly listeners — or a single atypical viral global hit — dominate open co-listening graphs and drown out cohesive mid-sized scenes.
3. **Taxonomic dilution & metadata noise:** broad umbrella labels (`pop`, `rock`, `latin`) and sprawling encyclopedic genre lists (8+ genres per artist) create backdoors for unrelated acts sharing a single marginal tag.
4. **Catalog pollution:** live recordings, acoustic alternates, karaoke uploads, club remixes, and off-scene guest features degrade listening continuity even when the selected artist is a strong stylistic match.

This document specifies the deterministic Rust architecture implemented in AmpEar ([`seed_graph.rs`](src-tauri/src/seed_graph.rs), [`discover_ranker.rs`](src-tauri/src/discover_ranker.rs), [`artist_radio.rs`](src-tauri/src/artist_radio.rs), [`tag_providers.rs`](src-tauri/src/tag_providers.rs), and [`listenbrainz.rs`](src-tauri/src/listenbrainz.rs)) to address all four failure modes **without user accounts, behavioral profiling, or neural recommenders**.

---

## 1. High-Level Pipeline Architecture

The engine decouples recommendation into **five independent layers**, avoiding opaque monolithic heuristics that conflate graph topology, genre ontology, popularity, and probabilistic sampling:

```mermaid
flowchart TD
    S["Immutable Seed A (initial track / artist)"] --> T["1. Multi-Source Taxonomic Consensus (Wikidata P136/P434 · MusicBrainz · iTunes · Peers)"]
    S --> G["2. Selfish Seed Graph (SeedAnchoredGraph · Direct Validation X -> A)"]
    S --> LB["Optional Anonymous Co-Listening Signal (ListenBrainz Labs · <= Top 15)"]

    T --> P["Station Tag Profile (own_tags vs. neighborhood_tags · anti-dilution)"]
    G --> R["3. Depth-Free Agnostic Artist Ranker: Score(x) = G(x) + A(x) + C(x) + S(x)"]
    P --> R
    LB --> R

    R --> E["4. Intrinsic Eligibility Gate + Smooth Exponential Rank Sampler w(i)"]
    E --> K["5. Clean Studio Track Selector (weights 5-4-3-2-1 · Alt-Version & External-Collab Demotion)"]
    K --> OUT["Cohesive Radio Queue + Local Snapshot (discover_pool.json)"]
```

---

## 2. The "Selfish Seed" Graph (`SeedAnchoredGraph`)

Implementation: [`src-tauri/src/seed_graph.rs`](src-tauri/src/seed_graph.rs)

The root cause of drift in multi-hop artist graphs is that musical similarity is **non-transitive**. To explore multi-depth neighborhoods ($d_2, d_3, \dots$) without abandoning the original scene, `SeedAnchoredGraph` strictly separates two kinds of edges:

* **Discovery edges ($u \to v$):** used exclusively to surface candidate artists for inspection.
* **Seed validation ($x \to A$):** admission criterion evaluated directly against the immutable seed $A$.

### Seven Formal Graph Invariants

1. **Seed immutability:** core identity $A$ (`seed_key`, `seed_browse_id`) never mutates during the graph's lifetime.
2. **Non-transitivity:** $A \to B$ and $B \to F$ **never** substitute for a direct link to $A$. Every node discovered at depth $\ge 2$ enters strictly as `Pending` (`~A?`).
3. **Direct validation against $A$:** each candidate $x$ is validated by testing whether $x$'s own outgoing related-artist list points directly back to $A$ ($x \to A$).
4. **Hard pruning of unlinked nodes (`NoDirectEdge`):** a validated candidate lacking a direct back-link to $A$ transitions to `NoDirectEdge` (`~Ax`) and is **never expanded further**, terminating drift chains immediately.
5. **Idempotency:** already validated nodes (`validated_nodes`) are never processed twice. At most **one bounded cross-region retry** (`retry_alternate_region_once`) is allowed for a `NoDirectEdge` node to absorb regional carousel rotation without risking cycles.
6. **Arbitrary multi-depth exploration:** accepted nodes at depth $d$ may surface new `Pending` candidates at depth $d+1$.
7. **Depth invariance:** the validation criterion against $A$ is identical at depth $d_2$, $d_3$, or $d_k$; discovery depth never relaxes or alters acceptance.

### Pure Enrichment Metadata (`SeedGraphNodeMeta`)

The graph remains decoupled from genre taxonomy and ranking, exposing pure metadata to downstream consumers:

| Relationship to Seed $A$ | Badge | Status | Bonus $S_{\text{graph}}$ | Meaning |
| :--- | :---: | :--- | :---: | :--- |
| Reciprocal direct bond ($A \leftrightarrow x$) | `A<->` | `Accepted` | `+18` | Bidirectional similarity confirmed on both sides |
| Verified back-link ($x \to A$, any depth) | `->A` | `Accepted` | `+14` | Discovered at depth $\ge 2$ but points directly back to $A$ |
| Direct level-1 neighbor ($A \to x$) | `A->` | `Accepted` | `+6` | Outgoing neighbor from $A$ not yet confirmed reciprocal |
| Unvalidated candidate | `~A?` | `Pending` | `+5` | Neutral: network budgets never penalize unprobed nodes |
| Validated without direct edge | `~Ax` | `NoDirectEdge` | `0` | Zero bonus and excluded from all further expansion |

---

## 3. Multi-Source Taxonomic Consensus & Anti-Dilution

Implementation: [`src-tauri/src/tag_providers.rs`](src-tauri/src/tag_providers.rs) and [`src-tauri/src/discover_ranker.rs`](src-tauri/src/discover_ranker.rs)

### 3.1 Zero-Account Metadata Fusion

No single open music ontology is complete or noise-free. AmpEar fuses normalized votes from independent public sources under strict timeouts, response-size caps, and zero cookies:

* **Wikidata:** `P136` (*genre*) and `P434` (*MusicBrainz artist ID*), backed by a global genre-QID label cache and bounded concurrency (`Semaphore(3)`).
* **MusicBrainz:** quick + deep artist/recording tag queries with strict sanitization against SEO spam and non-musical tags.
* **iTunes Search API:** primary catalog genre and earliest release decade.
* **Catalog peer consensus:** normalized genre frequencies aggregated across verified direct neighbors of the seed.
* **ListenBrainz Labs (optional, silently degradable):** anonymous community session-based collaborative filtering, accepted only when meeting a density floor (`MIN_LB_NEIGHBORS = 8`) and capped strictly at Top 15 (`LB_TOP_INJECT_LIMIT = 15`) to prevent long-tail collapse toward global mainstream hubs.

### 3.2 `own_tags` vs. `neighborhood_tags` Separation (`StationTagProfile`)

Blending a seed's own genres with neighbor-only tags corrupts station identity (e.g. allowing neighbors of a *thrash metal* band to promote generic `hard rock` to primary status). `build_station_tag_profile` enforces strict separation:

* **`own_tags`:** explicit user manual tags + the seed's own specific genres (`P136`), anchored by an **immutable Primary #1 tag**.
* **`neighborhood_tags`:** peer-consensus genres absent from the seed, weighted by a smooth ramp:

$$w_{\text{nbr}}(\text{frac}) = \operatorname{clamp}\!\left(\frac{\text{frac} - 0.30}{0.20},\; 0,\; 1\right)$$

**Structural safeguards:**
* **Bounded sparse-seed promotion:** when a seed has $< 2$ specific own tags in Wikidata, at most **1** specific neighborhood tag with $\text{frac} > 0.50$ sharing a `GenreFamily` with an own tag may be promoted.
* **Foreign umbrella pruning:** once $\ge 1$ specific subgenre exists, umbrella tags outside the primary tag's genre family are pruned from `own_tags`.
* **Sprawling-list tail guard (`len >= 5`):** for artists with $\ge 5$ Wikidata genres, only indices `0..3` form `core_tags`; matches at index $\ge 3$ are downgraded to **tail matches** (capped at `72`, never `Primary`, no multi-subgenre bonus).
* **Order-independent `foreign_specific_ratio`:** fraction of an artist's specific genres falling outside the seed's genre families, invariant to Wikidata claim ordering.

---

## 4. Pure Agnostic Artist Ranker (*Depth-Free*) & Viral Correction

Implementation: [`src-tauri/src/artist_radio.rs`](src-tauri/src/artist_radio.rs)

Final artist ranking is strictly **depth-free**: discovery depth never inflates or penalizes an artist. Every candidate is evaluated on four transparent additive components (`AgnosticScoreBreakdown`):

$$\text{Score}(x) = G(x) + A(x) + C(x) + S(x)$$

### 4.1 Genre Affinity $G(x)$ & Structural Gates

| Fit Class (`ArtistStyleFit`) | Base Points | Criterion |
| :--- | :---: | :--- |
| `Primary` | `100` (`+10` if $\ge 2$ specific own tags in core) | Core match on manual tag or immutable Primary `#1` |
| `Secondary` (specific) | `96` (`+10` if $\ge 2$ specific own tags in core) | Core match on another specific own subgenre |
| `Secondary` (umbrella / implicit / tail) | `72` | Same-family umbrella match or tail match (index $\ge 3$) |
| `Compatible` | $\max(42_{\text{family}},\; \lfloor 42 \cdot w_{\text{nbr}} \rceil)$ | Shared genre family or weighted neighborhood match |
| `Unknown` | `16` (`64` for `A->`, `72` for `A<->`) | Missing Wikidata `P136` (neutral floor for direct seed neighbors only) |
| `Clash` | `-999` (excluded) | Mutually incompatible genre families |

Three deterministic anti-distortion gates operate on $G(x)$:
1. **Foreign-majority demotion:** if $\text{foreign\_specific\_ratio} > 0.5$ with zero relational shield (no seed bond, no ListenBrainz, and $C(x) < 7$), then $G(x) \leftarrow \min(G(x), 42)$ and the artist is flagged `foreign_demoted`.
2. **Proven unlinked ceiling:** if validated as `~Ax`, absent from ListenBrainz, and $C(x) = 0$, then $G(x) \leftarrow \min(G(x), 72)$. A bare genre label alone cannot outrank seed-anchored peers.
3. **Dual-source "2 of 3" promotion:** `Compatible` or `Secondary` artists with $G(x) < 88$ backed by `A<->` or at least 2 of 3 independent signals (`seed bond`, `ListenBrainz`, `C(x) >= 9`) are promoted to $G(x) = 88$ (never applied to `Clash` or unanchored `Unknown`).

### 4.2 Smooth Logarithmic Audience $A(x)$ & Single-Viral-Hit Scaling

$$A(x) = \operatorname{round}\!\left(12 \cdot \operatorname{clamp}\!\left(\log_{10}(\text{aud}(x)) - 4.0,\; 0.0,\; 4.2\right)\right) \in [0, 50]$$

This scale is **strictly monotonic** (`50k -> 8`, `1.2M -> 25`, `13.5M -> 38`, `>= 160M -> 50`): it keeps established scene pillars above tiny acts without letting a 150M-listener megastar overpower stylistic coherence.

**Same-unit viral-single audience correction (`correct_viral_audience`):** whenever $\text{aud}(x) > \text{aud}(A)$ and $\ge 5$ top tracks have play counts, single-hit viral distortion is scaled strictly within the **same unit** (never mixing cumulative track plays with monthly listeners) using the artist's internal Top-5 concentration:

$$\text{dom} = \frac{\text{top}_1}{\sum_{k=1}^{5} \text{top}_k}, \qquad t = \operatorname{clamp}\!\left(\frac{\text{dom} - 0.50}{0.20},\; 0,\; 1\right)$$

$$\text{factor} = 1 - t \cdot \left(1 - \operatorname{clamp}\!\left(\frac{\operatorname{median}(\text{top}_{2..5})}{\text{top}_1},\; 0.25,\; 1.0\right)\right), \qquad \text{aud}'(x) = \operatorname{round}(\text{aud}(x) \cdot \text{factor})$$

In parallel, the **hub outlier guard (`is_hub_outlier`)** rejects ListenBrainz-only global hubs with $\text{aud}(x) > 3 \cdot \text{aud}(A)$ (for $\text{aud}(A) \ge 100{,}000$) unless they match the seed's real own genres directly.

### 4.3 Diminishing-Returns Weighted Peer Consensus $C(x)$

To prevent echo chambers formed by fringe clusters, each recommender $u$'s vote is weighted by its own stylistic fit and graph bond (`recommender_vote_weight`):

$$w_{\text{vote}}(u) = w_{\text{style}}(u) \cdot m_{\text{graph}}(u)$$

with $w_{\text{style}} \in \{1.0,\; 0.90,\; 0.55,\; 0.25,\; 0.10\}$ and $m_{\text{graph}} \in \{1.25\text{ for }A\!\leftrightarrow\!u,\; 1.10\text{ for }A\!\to\!u\text{ or }u\!\to\!A,\; 1.0\}$. The aggregated weight $W_{\text{cons}}$ is compressed logarithmically:

$$C(x) = \operatorname{clamp}\!\left(\operatorname{round}\!\left(12 \cdot \frac{\ln(1 + W_{\text{cons}})}{\ln 6}\right),\; 0,\; 12\right)$$

### 4.4 Shared-Cap Seed Bond $S(x)$

$$S(x) = \min\!\left(30,\; S_{\text{graph}}(x) + S_{\text{global\_inter}}(x) + S_{\text{LB}}(x) + B_{\text{cross}}(x)\right)$$

A shared ceiling of `30` prevents double-counting correlated signals across sources while awarding a bounded cross-source confirmation bonus ($B_{\text{cross}} = +4$).

---

## 5. Smooth Exponential Radio Sampling & Clean Track Curation

### 5.1 Intrinsic Eligibility Gate & Continuous Rank Sampler

Before rank indexing, `is_radio_eligible_artist` enforces a hard intrinsic gate: `foreign_demoted`, `Clash`, unanchored `Compatible`, and unanchored `Unknown` receive exact weight $0$ regardless of rank, preventing fringe noise from inflating small tail buckets.

Over the $N$ eligible artists in frozen agnostic rank order ($i = 0, 1, \dots, N-1$), hard bucket cliffs (60/30/10) are replaced by a **strictly monotonic exponential weight over a 30-track sliding repetition window** (`smooth_rank_weight`):

$$w(i) = \frac{\exp\!\left(-\dfrac{i}{\max(8.0,\; 0.30 \cdot N)}\right)}{1 + 0.5 \cdot \text{played\_last\_30}(i)}$$

* At $N = 50$, this continuous curve naturally yields ~**57% Top-12 pillars / ~33% mid-tier / ~10% discovery tail**, without boundary cliffs between adjacent ranks (`#12` vs. `#13`).
* The $\tau \ge 8.0$ floor prevents over-concentration on smaller pools ($N \approx 15$).
* **Adaptive recency cooldown** avoids back-to-back artist repetition without starving small pools:

$$\text{cooldown}(N) = \min\!\left(5,\; \left\lfloor \frac{N}{3} \right\rfloor\right)$$

### 5.2 Clean Studio Track Selection & External Collaborator Demotion

Once an artist is sampled, `pick_weighted_fresh_song_filtered` draws from their Top 5 remaining fresh tracks with gentle weights $[5, 4, 3, 2, 1]$ (via a zero-dependency `xorshift64*` PRNG) while scanning the full loaded catalog (up to 45 songs) with two hygiene filters:

1. **Alt-version demotion (`has_alt_version_marker`):** pushes live, acoustic, karaoke, sped-up, slowed, club remix, and interview tracks behind studio recordings (automatically disabled if the seed itself is an alternate version), while respecting a clean studio suffix allowlist (*Remastered*, *Radio Edit*, *Album Version*).
2. **External collaborator demotion:** if a track credits a co-artist outside the active station pool, it is moved behind clean tracks whenever $\ge 3$ clean solo/in-pool songs exist — preventing out-of-genre guest features from breaking station mood while keeping in-pool duets intact.

### 5.3 Bounded Collection & Deterministic Local Persistence

Background pool collection terminates cleanly (`decide_collector_close`) on whichever bound triggers first: 70 verified candidates (pruned to a final pool of 50 with at most 10 unvalidated ListenBrainz-only entries), a 25-second wall-clock deadline, or frontier exhaustion (at most 64 probed artists or 3 empty waves). The finalized pool is persisted atomically to `data/discover_pool.json` (`ALGO_VERSION`-gated, 7-day TTL, 2 MB read cap, symlink-safe), allowing AmpEar to resume the station in `0 ms` across restarts.

---

## 6. Design Trade-Offs & Known Limitations

An honest engineering specification documents its boundaries explicitly:

* **Open-metadata coverage on emerging acts:** brand-new or hyper-local artists absent from Wikidata and MusicBrainz gracefully degrade to direct catalog neighbors + lexical filtering, trading pool depth for zero fabricated genre claims.
* **No cross-session behavioral personalization by design:** under a strict *Zero-Account / Zero-Profiling* contract, two users seeding from the same track experience the same scene distribution (varying only by weighted sampling and session-level manual `+ tag` pills).
* **Regional carousel rotation in public catalogs:** public related-artist lists vary slightly by region; the single cross-region retry (`retry_alternate_region_once`) reduces false negatives without guaranteeing global completeness.
* **Cold-start vs. amortized cost:** fast-start delivers initial tracks in ~1–5 s while background waves complete the 50-artist pool (~15–20 s), subsequently amortized to `0 ms` via in-memory caching (45 min) and local disk persistence (7 days).

---

## 7. Reproducible Verification (Code-to-Spec Traceability)

Every invariant and scoring rule in this specification is verified by deterministic offline unit tests via `cd src-tauri && cargo test`:

| Property / Mechanism | Module | Verification Test |
| :--- | :--- | :--- |
| All 7 invariants of `SeedAnchoredGraph` | [`seed_graph.rs`](src-tauri/src/seed_graph.rs) | `enforces_all_seven_seed_anchored_graph_properties` |
| `own` vs. `neighborhood` separation, LB gate & `T1..T5` queues | [`artist_radio.rs`](src-tauri/src/artist_radio.rs) | `enforces_own_vs_neighborhood_lb_gate_graph_promotion_queue_tiers_and_deadlines` |
| Smooth logarithmic audience & depth-free agnostic ranker | [`artist_radio.rs`](src-tauri/src/artist_radio.rs) | `smooth_audience_and_agnostic_ranker_are_honest_and_depth_free` |
| Style hierarchy & `Clash` rejection | [`artist_radio.rs`](src-tauri/src/artist_radio.rs) | `evaluates_artist_style_hierarchy_and_rejects_clashes` |
| Smooth exponential sampling, adaptive cooldown & Top-5 rotation | [`artist_radio.rs`](src-tauri/src/artist_radio.rs) | `weighted_tier_selector_balances_60_30_10_respects_cooldown_and_rotates_top5_hits` |
| External-collaborator & alt-version demotion | [`artist_radio.rs`](src-tauri/src/artist_radio.rs) | `parses_co_artists_and_demotes_external_collabs_and_alt_versions` |
| Multi-source consensus matrix & anti-dilution | [`discover_ranker.rs`](src-tauri/src/discover_ranker.rs) | `multi_source_consensus_matrix_surfaces_balada_and_pop_latino_over_single_source_rock` |
| Canonical taxonomy & SEO noise blocking | [`discover_ranker.rs`](src-tauri/src/discover_ranker.rs) | `canonical_taxonomy_blocks_labels_acronyms_and_artists_while_keeping_real_genres` |
| Version-gated persistent pool round-trip | [`artist_radio.rs`](src-tauri/src/artist_radio.rs) | `persisted_discover_pool_round_trip_preserves_artist_metadata` |

---

## Citing This Work

If you reference this architecture, its graph invariants, or its Rust implementation in a project, paper, or technical study, please cite the repository using [`CITATION.cff`](CITATION.cff) (GitHub's **"Cite this repository"** button):

```bibtex
@software{cabrera_ampear_2026,
  author  = {Cabrera, Jose (AmaruDev)},
  title   = {AmpEar: Zero-Account Seed-Anchored Music Discovery Engine and Retro Desktop Audio Player},
  year    = {2026},
  version = {1.0.0},
  url     = {https://github.com/Josewcab/AmpEar},
  license = {GPL-3.0-or-later}
}
```
