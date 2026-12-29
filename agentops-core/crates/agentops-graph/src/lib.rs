//! Domain entities (`Node`, `Edge`, `NodeKind`, `EdgeRelation`) and the
//! `GraphStore` port (trait only — the SQLite adapter lives in `sqlite.rs`,
//! kept deliberately separate per the hexagonal architecture guide, matching
//! the pattern `docbrain-graph` already established this rebuild).
//!
//! **Repo-scoping is required on every method, no exceptions.** `main`'s
//! `GraphStore` only required `repo` on `find_node`; `get_node`,
//! `nodes_by_kind`, `edges_from`/`edges_to`, and `all_nodes`/`all_edges` were
//! global/id-based, relying on callers to filter by repo themselves (one
//! caller needed a dedicated regression test just to guard this by
//! convention). Every real deployment today opens one SQLite file per repo,
//! so this isn't defending against an active bug — it's the same reason
//! `DocbrainStore` is a trait at all: a light-tier per-repo-file adapter and
//! a hypothetical future shared/multi-tenant adapter should both be
//! implementable behind this exact port without redesigning call sites.

mod sqlite;
pub mod community;
pub mod similarity;

pub use community::{detect_hotspots, node_degrees, Hotspot};
pub use sqlite::SqliteGraphStore;

use std::collections::HashMap;

use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NodeKind {
    Symbol,
    File,
    Gotcha,
    Decision,
    Definition,
    Note,
    /// One `agentops-docgen::DocSection` indexed as its own searchable node
    /// (Initiative 2, CLS-inspired retrieval plan) -- the "gist"/cortical
    /// tier: `content` is the section's blocks flattened to plain text,
    /// `name` is the section title, `path` is `"doc_section:{section.id}"`
    /// (stable across regenerations, same pseudo-path idiom
    /// `agentops-notes` already uses for vault notes: `"vault:{source_path}"`).
    /// Connected to the underlying nodes it covers via `EdgeRelation::Covers`
    /// -- deliberately its own relation, not `Documents`: that relation's
    /// existing sole consumer (`agentops-docgen::sectioned::documenting_summary`)
    /// assumes every `Documents` edge's source is a `Definition` node whose
    /// `content` is a one-liner explanation, and would misread a
    /// `DocSection`'s much longer flattened text the same way.
    DocSection,
    /// Captured output of a client's own tool call (shell, `gh`, etc.),
    /// written by `agentops-cli hook-capture`'s Claude Code `PostToolUse`
    /// hook when that output exceeds `agentops_mcp::budget::DEFAULT_CHAR_BUDGET`
    /// -- same "give it a stable node id, let nodes_fts/search_hybrid/
    /// fetch_content reach it" treatment `DocSection` already established,
    /// applied to session-wide tool output instead of generated docs.
    /// `path` is `"tool_output:{session_id}:{n}"`, `name` is the tool name.
    ToolOutput,
}

impl NodeKind {
    pub fn as_db_str(&self) -> &'static str {
        match self {
            NodeKind::Symbol => "symbol",
            NodeKind::File => "file",
            NodeKind::Gotcha => "gotcha",
            NodeKind::Decision => "decision",
            NodeKind::Definition => "definition",
            NodeKind::Note => "note",
            NodeKind::DocSection => "doc_section",
            NodeKind::ToolOutput => "tool_output",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "file" => NodeKind::File,
            "gotcha" => NodeKind::Gotcha,
            "decision" => NodeKind::Decision,
            "definition" => NodeKind::Definition,
            "note" => NodeKind::Note,
            "doc_section" => NodeKind::DocSection,
            "tool_output" => NodeKind::ToolOutput,
            _ => NodeKind::Symbol,
        }
    }

    /// Strict, case-insensitive parse of a caller-supplied kind filter
    /// (`as_db_str` names): `None` for anything unknown, unlike
    /// `from_db_str`'s fallback. The one parser every kind filter uses, so
    /// a new variant cannot again be left out of some of them (finding F19).
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.to_ascii_lowercase();
        [NodeKind::Symbol, NodeKind::File, NodeKind::Gotcha, NodeKind::Decision, NodeKind::Definition, NodeKind::Note, NodeKind::DocSection, NodeKind::ToolOutput].into_iter().find(|k| k.as_db_str() == s)
    }
}

/// Curation state for a `Gotcha` node's `prominence` field -- same
/// as_db_str/from_db_str-backed-TEXT-column pattern as `TaskStatus`.
/// Curation never removes/hides a gotcha (it's permanent knowledge an
/// agent needs to keep seeing) -- `Reduced` only lowers how prominently it
/// ranks, always paired with a `curation_reason` explaining why. `Pinned`
/// ranks at full weight *and* is additionally eligible for
/// `GraphStore::nodes_pinned` -- the sticky-context feature that
/// auto-injects a human-curated standing directive into every
/// `SessionStart`/`UserPromptSubmit` hook, rather than relying on an agent
/// to remember to call `list_gotchas` on its own. Stored as free `TEXT`
/// with no CHECK constraint in either backend (confirmed: only `NodeKind`/
/// `EdgeRelation` got a CHECK), so adding this variant needs no SQL
/// migration -- only these Rust match arms, plus every other exhaustive
/// match on this enum across the workspace (let `cargo build`'s
/// non-exhaustive-match errors be the checklist; never add a wildcard arm
/// here, since that's the whole safety net for not missing a call site).
/// `NeedsReview` (milestone 2, ADR 0050) holds a memory nobody could
/// classify with confidence, e.g. an unclassifiable MEMORY.md entry: it
/// ranks like `Reduced` in search and is marked there, never reaches
/// recall (seeds, pins, briefings), and waits in the Gotchas workspace for
/// a person to set its kind and accept or reduce it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeProminence {
    Full,
    Reduced,
    Pinned,
    NeedsReview,
}

impl NodeProminence {
    pub fn as_db_str(&self) -> &'static str {
        match self {
            NodeProminence::Full => "full",
            NodeProminence::Reduced => "reduced",
            NodeProminence::Pinned => "pinned",
            NodeProminence::NeedsReview => "needs_review",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "reduced" => NodeProminence::Reduced,
            "pinned" => NodeProminence::Pinned,
            "needs_review" => NodeProminence::NeedsReview,
            _ => NodeProminence::Full,
        }
    }

    /// Whether this state must carry a non-empty `curation_reason`: a
    /// lowered or unsettled memory always says why.
    pub fn requires_reason(&self) -> bool {
        match self {
            NodeProminence::Reduced | NodeProminence::NeedsReview => true,
            NodeProminence::Full | NodeProminence::Pinned => false,
        }
    }

    /// Whether recall (prompt seeds, subagent seeds, pins, briefings) may
    /// show this node. Search and `list_gotchas` still list it, marked.
    pub fn recallable(&self) -> bool {
        match self {
            NodeProminence::NeedsReview => false,
            NodeProminence::Full | NodeProminence::Reduced | NodeProminence::Pinned => true,
        }
    }
}

/// How a lowered or unsettled node is labelled wherever it's listed
/// (`⚠ <label> — <reason>`), or `None` for `Full`/`Pinned`.
pub fn prominence_label(prominence: NodeProminence) -> Option<&'static str> {
    match prominence {
        NodeProminence::Reduced => Some("reduced prominence"),
        NodeProminence::NeedsReview => Some("needs review"),
        NodeProminence::Full | NodeProminence::Pinned => None,
    }
}

/// What kind of truth a memory holds, which decides where recall may show
/// it (milestone 3b revision 2, ADR 0054). Orthogonal to prominence:
/// prominence is a person's curation, the class is what the memory is.
/// `Progress` records where the work stands ("X shipped", a session or
/// milestone summary, a plan, requirements); it goes stale as later builds
/// land and was most of work-time recall's noise, so recall never shows
/// it. `Temporal` holds until `class_until`. Every class
/// stays in search and `list_gotchas`; none is a resolved or hidden state
/// (decision 54003). Stored as free TEXT like `NodeProminence`, so an
/// unknown value reads as `Durable`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum MemoryClass {
    #[default]
    Durable,
    Progress,
    Experimental,
    Temporal,
}

impl MemoryClass {
    pub fn as_db_str(&self) -> &'static str {
        match self {
            MemoryClass::Durable => "durable",
            MemoryClass::Progress => "progress",
            MemoryClass::Experimental => "experimental",
            MemoryClass::Temporal => "temporal",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            // "status" is the name revision 2 first shipped with.
            "progress" | "status" => MemoryClass::Progress,
            "experimental" => MemoryClass::Experimental,
            "temporal" => MemoryClass::Temporal,
            _ => MemoryClass::Durable,
        }
    }

    /// Whether recall may show a memory of this class. `today` and `until`
    /// are UTC `YYYY-MM-DD`; a temporal memory is shown while
    /// `today < until`, so one superseded today (`until = today`) is gone
    /// at once. A progress memory never is, from any cue: the labels
    /// scored even the ones `Affects`-linked to the opened file 2 and 4
    /// out of 10 (2026-10-22).
    pub fn recallable_at(&self, today: &str, until: Option<&str>) -> bool {
        match self {
            MemoryClass::Durable | MemoryClass::Experimental => true,
            MemoryClass::Progress => false,
            MemoryClass::Temporal => until.is_none_or(|u| today < u),
        }
    }

    /// The text label a pointer carries for this class, or `None`.
    pub fn label(&self) -> Option<&'static str> {
        match self {
            MemoryClass::Experimental => Some("experimental"),
            MemoryClass::Durable | MemoryClass::Progress | MemoryClass::Temporal => None,
        }
    }
}

/// How a memory came to be (H1). `Legacy`: it existed before provenance
/// was recorded and `classify-origins` found no evidence of its writer.
/// Stored as free TEXT; an unknown value reads as `Legacy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Origin {
    Agent,
    Consolidation,
    Import,
    Legacy,
}

impl Origin {
    pub fn as_db_str(&self) -> &'static str {
        match self {
            Origin::Agent => "agent",
            Origin::Consolidation => "consolidation",
            Origin::Import => "import",
            Origin::Legacy => "legacy",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "agent" => Origin::Agent,
            "consolidation" => Origin::Consolidation,
            "import" => Origin::Import,
            _ => Origin::Legacy,
        }
    }
}

/// Who wrote a memory and in which session (H1). Every field is `None`
/// until set, and `set_provenance` only ever fills a `None`: the first
/// writer's record stands, so a re-save, re-import or reclassification
/// never rewrites it. The model isn't stored; it is the session's, read
/// from `session_usage`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    pub agent: Option<String>,
    pub session: Option<String>,
    pub origin: Option<Origin>,
}

/// Today's date in UTC as `YYYY-MM-DD`, the form `class_until` is stored
/// and compared in.
pub fn utc_today() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    civil_date((secs / 86_400) as i64)
}

/// `YYYY-MM-DD` for a count of days since 1970-01-01 (Hinnant's
/// days-to-civil; no date crate is in the workspace).
pub fn civil_date(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Ranking-only multiplier for a `Reduced`-prominence node's relevance
/// score -- 1.0 (no change) for `Full`/`Pinned`. Never apply this to a
/// value that's also displayed as a "real" number (raw cosine similarity,
/// BM25/RRF fused score, KNN distance) -- multiply a copy used only as a
/// sort key, so the number shown to a human or agent stays truthful.
pub fn prominence_rank_multiplier(prominence: NodeProminence) -> f64 {
    match prominence {
        NodeProminence::Full => 1.0,
        NodeProminence::Reduced => 0.1,
        NodeProminence::Pinned => 1.0,
        NodeProminence::NeedsReview => 0.1,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EdgeRelation {
    DependsOn,
    Documents,
    /// A note (`Gotcha`/`Decision`) affects a symbol — directed **from the
    /// note to the symbol**. `agentops-docgen` queries `edges_from(note_id)`
    /// to badge a symbol with "N known gotcha(s) apply"; reversing this
    /// direction silently breaks that badging with no error anywhere.
    Affects,
    /// A symbol references another symbol defined in the **same file** —
    /// directed **from the referencing symbol to the referenced one**.
    /// Detected via same-file identifier matching (AST-precise where
    /// tree-sitter parsed the file, word-boundary text matching as a
    /// fallback where it didn't) — not real call-graph analysis, and never
    /// cross-file. See `agentops_scanner::resolve_same_file_symbol_references`.
    ///
    /// **Plastic, like `Affects` (Initiative 1, CLS-inspired retrieval
    /// plan) — no longer purely deterministic-and-replaced.** Earlier in
    /// this codebase's history, every `References` edge was deleted and
    /// recreated at `weight: 1.0` on every scan that touched its source
    /// symbol, on the reasoning that a same-file reference is a
    /// deterministic structural fact with no "relevance" to accumulate.
    /// That's been superseded: a reference re-confirmed on a later rescan
    /// now reinforces its existing edge (`reinforce_edge`, same as a
    /// repeat-matched `Affects` edge) instead of resetting to `1.0`, and a
    /// reference whose target genuinely disappeared is pruned via
    /// `delete_edge` rather than the whole per-symbol set being wiped and
    /// rebuilt. See `agentops-mcp::scan::persist`'s References block and
    /// `REFERENCES_EDGE_HALF_LIFE_DAYS` (its own half-life, not
    /// `AFFECTS_EDGE_HALF_LIFE_DAYS` — same per-relation-semantics
    /// convention as everything else on this enum, not an oversight).
    References,
    /// A `NodeKind::DocSection` covers a `Symbol`/`File` it documents —
    /// directed **from the section to the covered node** (Initiative 2,
    /// CLS-inspired retrieval plan). Deliberately its own relation, not
    /// `Documents`: `Documents`' sole existing consumer
    /// (`agentops-docgen::sectioned::documenting_summary`) assumes every
    /// `Documents` edge's source is a `Definition` node whose `content` is a
    /// one-liner explanation, and would misread a `DocSection`'s much
    /// longer flattened section text the same way if this reused it.
    /// `search_gist_then_detail` (`agentops-retrieval`) walks a matched
    /// section's outgoing `Covers` edges to scope its second, detail-tier
    /// search pass.
    Covers,
    /// Two memories (gotcha, decision or note) whose embeddings are close
    /// (milestone 2, ADR 0051). Stored in both directions, so a hop works
    /// from either end. **Plastic**: created and reinforced at write time
    /// only (`similarity::link_similar`), decays with
    /// `SIMILAR_TO_EDGE_HALF_LIFE_DAYS`, and is only followed, never
    /// computed, in hooks (`agentops_retrieval::recall_seed`).
    SimilarTo,
}

impl EdgeRelation {
    pub fn as_db_str(&self) -> &'static str {
        match self {
            EdgeRelation::DependsOn => "depends_on",
            EdgeRelation::Documents => "documents",
            EdgeRelation::Affects => "affects",
            EdgeRelation::References => "references",
            EdgeRelation::Covers => "covers",
            EdgeRelation::SimilarTo => "similar_to",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "documents" => EdgeRelation::Documents,
            "affects" => EdgeRelation::Affects,
            "references" => EdgeRelation::References,
            "covers" => EdgeRelation::Covers,
            "similar_to" => EdgeRelation::SimilarTo,
            "depends_on" => EdgeRelation::DependsOn,
            other => {
                // Kept as a fallback, since old rows may hold retired names,
                // but no longer silent.
                eprintln!("warning: unknown edge relation {other:?} in the store; reading it as depends_on");
                EdgeRelation::DependsOn
            }
        }
    }
}

/// One node: a symbol, a file, or a note (`Gotcha`/`Decision`/`Note`) —
/// `Gotcha`/`Decision` carry a title in `name` and rendered body in
/// `content` (an implicit contract `agentops-docgen` depends on).
///
/// `container` disambiguates same-named symbols within one file (e.g.
/// `impl Foo { fn new() }` and `impl Bar { fn new() }` in the same Rust
/// file, or two classes in one TS file both defining `render`) — confirmed
/// via live testing to be a real collision otherwise: `name` alone is kept
/// bare (not `Foo::new`) so `agentops-notes`' word-boundary matching against
/// freeform note text (which references bare identifiers, not qualified
/// ones) keeps working unchanged.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Node {
    pub id: i64,
    pub kind: NodeKind,
    pub repo: String,
    pub path: Option<String>,
    pub name: Option<String>,
    pub container: Option<String>,
    pub start_line: Option<i64>,
    pub end_line: Option<i64>,
    pub content: Option<String>,
    /// Curation state for a `Gotcha` node (meaningless but harmless on other
    /// kinds) -- all three default per the column's own SQL default (not
    /// set via `NewNode`/`add_node`), moved via the dedicated `set_curation`
    /// mutator only. Never touched by `upsert_node`/rescans, so a curated
    /// gotcha's prominence/reason survives every future scan.
    pub curated: bool,
    pub prominence: NodeProminence,
    /// `Some` (non-empty) iff `prominence.requires_reason()` (`Reduced` or
    /// `NeedsReview`) -- why this gotcha's
    /// prominence was lowered, shown alongside it everywhere it surfaces
    /// (dashboard, MCP tools, docgen, prompts) so the demotion is never a
    /// silent, unexplained downranking.
    pub curation_reason: Option<String>,
    /// When this node was last inserted or updated (Initiative 3,
    /// CLS-inspired retrieval plan) -- feeds `search_hybrid`'s recency
    /// ranking via the same `effective_weight`/`age_days` decay already
    /// used for edge plasticity. `Option` because `PostgresGraphStore`
    /// doesn't populate it yet (see `schema.sql`'s own note on why) and
    /// deliberately returns `None` rather than a wrong/stale value —
    /// `None` makes recency ranking a no-op there, not a crash or a lie.
    pub last_touched_at: Option<String>,
    /// What kind of truth this memory holds (`MemoryClass`), and for a
    /// `Temporal` one the UTC date it stops being recalled. Like curation,
    /// set only through `set_memory_class`, never by `upsert_node`, so a
    /// rescan keeps it.
    pub memory_class: MemoryClass,
    pub class_until: Option<String>,
    /// The hosts (client hostnames, `normalize_host`d) this memory is tied
    /// to, or `None` for everywhere (milestone 4). An error cue on another
    /// host skips it; other recall shows it, labelled. Set only through
    /// `set_memory_scope`, never by `upsert_node`, like the class.
    pub applies_to: Option<Vec<String>>,
    /// Who wrote this memory (H1). Set only through `set_provenance`, never
    /// by `upsert_node`, like the class; `#[serde(default)]` so JSON from
    /// an older server still parses.
    #[serde(default)]
    pub provenance: Provenance,
}

/// A single Core Modules grouping for the Documentation Viewer -- either
/// LLM-labeled (`agentops-llm::group_core_modules`) or a directory-name
/// heuristic fallback (`agentops-docgen::sectioned::build_doc_page`).
/// Deliberately just data, and deliberately living here rather than in
/// either producer/consumer crate: `agentops-docgen` and `agentops-llm`
/// both depend on `agentops-graph` already but must not depend on each
/// other (docgen stays network-free; llm stays scan/rank-free), so this
/// crate is the one place both can share the type without creating a
/// cycle.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModuleLabel {
    pub label: String,
    pub file_paths: Vec<String>,
}

/// Fields needed to add a node; `id` is assigned by the store.
#[derive(Debug, Clone)]
pub struct NewNode {
    pub kind: NodeKind,
    pub repo: String,
    pub path: Option<String>,
    pub name: Option<String>,
    pub container: Option<String>,
    pub start_line: Option<i64>,
    pub end_line: Option<i64>,
    pub content: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Edge {
    pub id: i64,
    pub repo: String,
    pub src_id: i64,
    pub dst_id: i64,
    pub relation: EdgeRelation,
    /// Starts at `1.0`, bumped by `reinforce_edge` each time the same
    /// `(note, symbol)` pair (`Affects`) or the same same-file reference
    /// (`References`, Initiative 1) is re-matched/re-confirmed (e.g. on
    /// every rescan) — see `effective_weight`/`effective_edge_weight` for
    /// how this decays with age at read time. `DependsOn` edges are fully
    /// replaced every scan (via `delete_edges_from` and a fresh
    /// `add_edge`), so their weight is always freshly `1.0` — that's
    /// correct, not a bug: a file-level dependency is a deterministic
    /// structural fact, not something that should accumulate "relevance."
    pub weight: f64,
    pub updated_at: String,
}

/// Half-life, in days, `effective_weight` decays an `Affects` edge's weight
/// over — a deliberate first-pass constant, not configurable yet.
pub const AFFECTS_EDGE_HALF_LIFE_DAYS: f64 = 30.0;

/// Half-life, in days, a `References` edge's weight decays over (Initiative
/// 1, CLS-inspired retrieval plan) — deliberately longer than `Affects`'
/// 30 days: a same-file symbol reference is a passively-reconfirmed
/// structural fact re-observed by every rescan that still finds it, not a
/// deliberate human action the way manually re-adding a note is, so it
/// shouldn't decay to irrelevance on the same timescale.
pub const REFERENCES_EDGE_HALF_LIFE_DAYS: f64 = 90.0;

/// Half-life, in days, of a `SimilarTo` edge (milestone 2): the same as
/// `References`, since an association between two memories should outlast
/// a single burst of work.
pub const SIMILAR_TO_EDGE_HALF_LIFE_DAYS: f64 = REFERENCES_EDGE_HALF_LIFE_DAYS;

/// Decay is a pure function applied at read time, not a stored/background
/// value — sidesteps needing any scheduler/background-job infrastructure
/// (none exists in this project) for something that only matters when an
/// edge is actually being read/ranked. Defaults to `Affects`' half-life —
/// existing callers (`note_score`, `rank_notes_by_weight`) only ever rank
/// `Affects` edges, so this signature stays unchanged; a caller that must
/// handle a mix of relations (e.g. `agentops-retrieval`'s Personalized
/// PageRank, which spreads activation over both `Affects` and
/// `References`) should use `effective_edge_weight` instead, which picks
/// the right half-life per edge.
pub fn effective_weight(weight: f64, age_days: f64) -> f64 {
    effective_weight_with_half_life(weight, age_days, AFFECTS_EDGE_HALF_LIFE_DAYS)
}

/// Same decay curve as `effective_weight`, but with an explicit half-life
/// rather than always assuming `Affects`' 30 days.
pub fn effective_weight_with_half_life(weight: f64, age_days: f64, half_life_days: f64) -> f64 {
    weight * 0.5_f64.powf(age_days / half_life_days)
}

/// Applies the correct half-life for `edge.relation` -- the single place
/// that knows which `*_HALF_LIFE_DAYS` constant governs which relation, so
/// a caller ranking/spreading over a mix of edge relations doesn't have to
/// duplicate that mapping itself.
pub fn effective_edge_weight(edge: &Edge) -> f64 {
    let half_life = match edge.relation {
        EdgeRelation::References => REFERENCES_EDGE_HALF_LIFE_DAYS,
        EdgeRelation::SimilarTo => SIMILAR_TO_EDGE_HALF_LIFE_DAYS,
        // `Covers` edges are fully replaced on every doc regeneration (like
        // `DependsOn`), not reinforced -- there's no "repeat confirmation"
        // signal to decay, so the specific half-life picked here is moot in
        // practice; bucketed with the other non-`References` relations for
        // an exhaustive match rather than inventing an unused third constant.
        EdgeRelation::DependsOn | EdgeRelation::Documents | EdgeRelation::Affects | EdgeRelation::Covers => AFFECTS_EDGE_HALF_LIFE_DAYS,
    };
    effective_weight_with_half_life(edge.weight, age_days(&edge.updated_at), half_life)
}

/// Parses an `Edge.updated_at`/`Node`-adjacent timestamp string into "days
/// since then, as of now" — a pure, dependency-free function shared by both
/// backends so ranking is computed identically rather than one adapter
/// doing it in SQL and the other in Rust. Deliberately tolerant of format
/// differences between the two backends' timestamp text representations:
/// SQLite's `CURRENT_TIMESTAMP` produces `"YYYY-MM-DD HH:MM:SS"`; Postgres's
/// `updated_at::text` cast (the same convention `scan_history.started_at`
/// already uses) produces `"YYYY-MM-DD HH:MM:SS[.ffffff][+TZ]"` — both share
/// the same first 19 characters, which is all that's parsed; anything after
/// that (fractional seconds, timezone offset) is ignored, since day-level
/// precision is all `effective_weight`'s 30-day half-life needs.
pub fn age_days(timestamp: &str) -> f64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs_f64();
    match parse_unix_seconds(timestamp) {
        Some(then) => ((now - then) / 86_400.0).max(0.0),
        // An unparseable/missing timestamp is treated as "very old" (fully
        // decayed) rather than "brand new" — a safe default that ranks it
        // last instead of accidentally floating an unreinforced edge to
        // the top.
        None => f64::MAX,
    }
}

fn parse_unix_seconds(timestamp: &str) -> Option<f64> {
    let prefix = timestamp.get(0..19)?;
    let (date, time) = prefix.split_once(' ')?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;
    let mut time_parts = time.split(':');
    let hour: i64 = time_parts.next()?.parse().ok()?;
    let minute: i64 = time_parts.next()?.parse().ok()?;
    let second: i64 = time_parts.next()?.parse().ok()?;

    // Howard Hinnant's `days_from_civil` — a well-known, dependency-free
    // Gregorian civil-date-to-days algorithm, correct for any proleptic
    // Gregorian date without pulling in a date/time crate for one function.
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days_since_epoch = era * 146_097 + doe - 719_468;

    Some((days_since_epoch * 86_400 + hour * 3600 + minute * 60 + second) as f64)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScanChange {
    Added,
    Changed,
    Removed,
}

impl ScanChange {
    pub fn as_db_str(&self) -> &'static str {
        match self {
            ScanChange::Added => "added",
            ScanChange::Changed => "changed",
            ScanChange::Removed => "removed",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "changed" => ScanChange::Changed,
            "removed" => ScanChange::Removed,
            _ => ScanChange::Added,
        }
    }
}

/// One row of scan-history detail. `node_id` is deliberately not enforced
/// as a foreign key by the adapter — a `Removed` entry's node is already
/// deleted by the time this is read back; a real FK would make removed-node
/// history unreadable or block the delete outright.
#[derive(Debug, Clone)]
pub struct NewScanHistoryEntry {
    pub node_id: i64,
    pub kind: NodeKind,
    pub path: Option<String>,
    pub name: Option<String>,
    pub change: ScanChange,
}

#[derive(Debug, Clone)]
pub struct ScanHistoryEntry {
    pub id: i64,
    pub scan_id: i64,
    pub node_id: i64,
    pub kind: NodeKind,
    pub path: Option<String>,
    pub name: Option<String>,
    pub change: ScanChange,
}

/// One completed scan. Aggregate counts are derived from `entries` at
/// insert time, not stored/maintained independently.
#[derive(Debug, Clone)]
pub struct ScanHistory {
    pub id: i64,
    pub repo: String,
    pub started_at: String,
    pub files_added: i64,
    pub files_changed: i64,
    pub files_removed: i64,
    pub symbols_added: i64,
    pub symbols_changed: i64,
    pub symbols_removed: i64,
    pub notes_added: i64,
}

/// A repo-level snapshot cache — "what does this repo's graph currently
/// think matters most" — deliberately *not* a history table (that's
/// `node_versions`/bi-temporal versioning's job for node content). One row
/// per repo, upserted in place on every `refresh_repo_state`, not
/// append-only.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepoState {
    pub repo: String,
    pub updated_at: String,
    pub last_scan_id: Option<i64>,
    pub top_gotcha_ids: Vec<i64>,
    pub top_decision_ids: Vec<i64>,
}

/// One version of a node's content over time — bi-temporal history.
/// `node_id` is deliberately not a hard FK, same reasoning as
/// `NewScanHistoryEntry`: history must survive the node's own eventual
/// pruning. `valid_until: None` means this is the currently-open version.
#[derive(Debug, Clone)]
pub struct NodeVersion {
    pub id: i64,
    pub node_id: i64,
    pub content: Option<String>,
    pub start_line: Option<i64>,
    pub end_line: Option<i64>,
    pub valid_from: String,
    pub valid_until: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskStatus {
    Todo,
    InProgress,
    InReview,
    Done,
    Cancelled,
}

impl TaskStatus {
    pub fn as_db_str(&self) -> &'static str {
        match self {
            TaskStatus::Todo => "todo",
            TaskStatus::InProgress => "in_progress",
            TaskStatus::InReview => "in_review",
            TaskStatus::Done => "done",
            TaskStatus::Cancelled => "cancelled",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "in_progress" => TaskStatus::InProgress,
            "in_review" => TaskStatus::InReview,
            "done" => TaskStatus::Done,
            "cancelled" => TaskStatus::Cancelled,
            _ => TaskStatus::Todo,
        }
    }
}

/// Module 7 (1.0 roadmap): AgentOps's own native task state, not just an
/// activity tag.
/// `external_source`/`external_id` are both `None` for a native task;
/// `Some("linear")`/`Some(<issue id>)` for one pulled from Linear —
/// `(external_source, external_id)` is the natural key a Linear-sync upsert
/// keys on. `session_id` is Module 6's correlation id: once set, every
/// `session_events` row under it is transitively this task's own activity
/// feed via `get_task_activity`.
#[derive(Debug, Clone)]
pub struct NewTask {
    pub repo: String,
    pub title: String,
    pub description: Option<String>,
    pub status: TaskStatus,
    pub priority: Option<String>,
    pub assignee: Option<String>,
    pub external_source: Option<String>,
    pub external_id: Option<String>,
    pub session_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Task {
    pub id: i64,
    pub repo: String,
    pub title: String,
    pub description: Option<String>,
    pub status: TaskStatus,
    pub priority: Option<String>,
    pub assignee: Option<String>,
    pub external_source: Option<String>,
    pub external_id: Option<String>,
    pub session_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// Links a task to the symbol/file/gotcha/decision it touches —
/// `(task_id, node_id, relation)` is a natural key: re-linking the same
/// pair is a no-op, not a duplicate row.
#[derive(Debug, Clone)]
pub struct TaskLink {
    pub task_id: i64,
    pub node_id: i64,
    pub relation: String,
}

/// The most `search_lexical_ties` returns, as a multiple of `top_k`: a
/// word so common that more memories tie can't flood a recall pool.
pub const LEXICAL_TIES_MAX_FACTOR: usize = 3;

/// A consolidation proposal (milestone 4, ADR 0056): a needs-review memory
/// an LLM wrote from `source_ids`, applied only when a person accepts it.
/// A rejected one keeps its row, with the digest of its sources' text, so
/// the same unchanged sources aren't proposed again.
/// What `claim_hook_reply` found for a hook event's idempotency key (H3):
/// a key not seen before (the caller runs the event), one whose first call
/// is still running, or one already answered, with the reply it stored.
#[derive(Debug, Clone, PartialEq)]
pub enum HookClaim {
    New,
    Pending,
    Done(Option<String>),
}

/// A session handed to another agent (H4). `receipt_id` is the node that
/// holds the frozen session guide and `content_hash` its SHA-256, which the
/// incoming session presents back. `to_session` is set once, when the
/// incoming session binds the receipt. Unbound handoffs expire after
/// [`HANDOFF_TTL_HOURS`]; a cancelled or expired one stops refusing the
/// outgoing session's writes.
#[derive(Debug, Clone, PartialEq)]
pub struct Handoff {
    pub receipt_id: i64,
    pub from_session: String,
    pub from_agent: String,
    pub to_agent: String,
    pub to_session: Option<String>,
    pub content_hash: String,
    pub reason: Option<String>,
    /// Whether an LLM filled the rejected approaches, constraints and
    /// blockers. False when no key was set.
    pub llm_fields: bool,
    pub created_at: String,
    pub cancelled: bool,
    /// Unbound, uncancelled and older than `HANDOFF_TTL_HOURS`: it no longer
    /// refuses the outgoing session and can't be bound. Computed by the
    /// store; ignored by `record_handoff`.
    pub expired: bool,
    /// Why the session was handed off, so the router (H5a) can branch on it.
    pub trigger: HandoffTrigger,
}

/// Why a handoff happened (H5a). `Manual` is a person or agent asking; the
/// router records `Quota` or `Billing` when an agent hit that limit. Stored
/// as TEXT; a row from before the column reads as `Manual`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffTrigger {
    #[default]
    Manual,
    Quota,
    Billing,
}

impl HandoffTrigger {
    pub fn as_db_str(&self) -> &'static str {
        match self {
            HandoffTrigger::Manual => "manual",
            HandoffTrigger::Quota => "quota",
            HandoffTrigger::Billing => "billing",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "quota" => HandoffTrigger::Quota,
            "billing" => HandoffTrigger::Billing,
            _ => HandoffTrigger::Manual,
        }
    }
}

/// How long an unbound handoff waits for its incoming session.
pub const HANDOFF_TTL_HOURS: u32 = 24;

/// A plan stored in AgentOps (Super plan mode, ADR 0060): milestones, each
/// with phases, each phase with a contract. Rows are soft-keyed like
/// `session_handoffs`; times are unix seconds on both stores.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub id: i64,
    pub title: String,
    pub goal: String,
    /// The plan's decided items, as text.
    pub decided: Vec<String>,
    pub created_session: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub milestones: Vec<Milestone>,
    /// Decision notes linked to the plan, the approval notes included.
    pub links: Vec<PlanLink>,
}

/// A plan's milestone. `rev` goes up on every edit to it or its phases'
/// contracts; it is approved while `approved_rev` equals `rev`, so an
/// approved contract can't change without falling back to unapproved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Milestone {
    pub id: i64,
    pub position: i64,
    pub title: String,
    pub goal: String,
    pub rev: i64,
    pub approved_rev: Option<i64>,
    pub approved_at: Option<i64>,
    pub approved_by: Option<String>,
    pub approved_session: Option<String>,
    pub phases: Vec<Phase>,
}

impl Milestone {
    pub fn approved(&self) -> bool {
        self.approved_rev == Some(self.rev)
    }
}

/// A milestone's phase. `contract` is JSON text, whose shape
/// `agentops_mcp::plans` owns; status and result are execution state and
/// don't change the milestone's `rev`. The shas are git refs the executor
/// reports (SPM2 2.2, ADR 0061): the base it started from, the branch head
/// the author approved for merging (and who approved it), and the merge
/// commit recorded when the phase moved to done.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Phase {
    pub id: i64,
    pub position: i64,
    pub title: String,
    pub contract: String,
    pub status: PhaseStatus,
    pub result: Option<String>,
    pub updated_at: i64,
    #[serde(default)]
    pub base_sha: Option<String>,
    #[serde(default)]
    pub merge_approved_sha: Option<String>,
    #[serde(default)]
    pub merge_approved_by: Option<String>,
    #[serde(default)]
    pub merged_sha: Option<String>,
}

/// The git refs a phase move carries (ADR 0061). A move to running records
/// `base_sha` when given; a move to done needs `head_sha` equal to the
/// stored merge approval and a `merged_sha`, which it records. Both are
/// caller-asserted: the store can't see git.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PhaseRefs<'a> {
    pub base_sha: Option<&'a str>,
    pub head_sha: Option<&'a str>,
    pub merged_sha: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanLink {
    pub node_id: i64,
    pub relation: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PhaseStatus {
    #[default]
    Pending,
    Running,
    InReview,
    Done,
    Failed,
}

impl PhaseStatus {
    pub fn as_db_str(&self) -> &'static str {
        match self {
            PhaseStatus::Pending => "pending",
            PhaseStatus::Running => "running",
            PhaseStatus::InReview => "in_review",
            PhaseStatus::Done => "done",
            PhaseStatus::Failed => "failed",
        }
    }

    pub fn from_db_str(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => PhaseStatus::Pending,
            "running" => PhaseStatus::Running,
            "in_review" => PhaseStatus::InReview,
            "done" => PhaseStatus::Done,
            "failed" => PhaseStatus::Failed,
            _ => return None,
        })
    }
}

/// A milestone for `create_plan`.
#[derive(Debug, Clone, PartialEq)]
pub struct NewMilestone {
    pub title: String,
    pub goal: String,
    pub phases: Vec<NewPhase>,
}

/// A phase for `create_plan` or `set_phase`; `contract` is validated JSON.
#[derive(Debug, Clone, PartialEq)]
pub struct NewPhase {
    pub title: String,
    pub contract: String,
}

/// What `set_phase` did.
#[derive(Debug, Clone, PartialEq)]
pub enum PhaseEdit {
    /// Written (the phase's id); the milestone's `rev` went up.
    Written(i64),
    /// A running or in-review phase's contract can't change.
    Locked(PhaseStatus),
    /// No such phase or milestone in this repo.
    Missing,
}

/// What `move_phase` did.
#[derive(Debug, Clone, PartialEq)]
pub enum PhaseMove {
    /// Moved; the contract and `rev` it was approved at, for the executor
    /// to freeze.
    Moved { contract: String, rev: i64 },
    /// Refused: the phase is in this status, not one the move starts from.
    From(PhaseStatus),
    /// Refused: the move needs the milestone approved at its current `rev`.
    NotApproved,
    /// Refused: a move to done needs a stored merge approval for exactly
    /// the given `head_sha`, and a `merged_sha`. `approved` is the head the
    /// stored approval names, if any (a result written with the move
    /// clears it first).
    Unmerged { approved: Option<String> },
    Missing,
}

/// The merge rule both stores' `move_phase` apply once the status and
/// milestone checks pass (ADR 0061). A move to running or a result write
/// clears the merge approval, so the approval only ever covers the state
/// the author saw. A move to done needs `head_sha` equal to the approval
/// still standing and a `merged_sha`; else `Unmerged`. Returns what the
/// write sets: the base sha (moves to running), the merged sha (done), and
/// whether to clear the approval.
pub fn merge_check<'a>(to: PhaseStatus, result: Option<&str>, merge_approved: Option<String>, refs: &PhaseRefs<'a>) -> std::result::Result<(Option<&'a str>, Option<&'a str>, bool), PhaseMove> {
    let clear = to == PhaseStatus::Running || result.is_some();
    if to == PhaseStatus::Done {
        let approved = merge_approved.filter(|_| !clear);
        if approved.is_none() || refs.head_sha != approved.as_deref() || refs.merged_sha.is_none_or(str::is_empty) {
            return Err(PhaseMove::Unmerged { approved });
        }
    }
    let base = refs.base_sha.filter(|_| to == PhaseStatus::Running);
    let merged = refs.merged_sha.filter(|_| to == PhaseStatus::Done);
    Ok((base, merged, clear))
}

/// Now, in unix seconds: plan rows' clock on both stores.
pub fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or_default()
}

/// One plan's rows, in the order both stores read them.
pub type PlanRows = (Vec<Plan>, Vec<(i64, Milestone)>, Vec<(i64, Phase)>, Vec<(i64, PlanLink)>);

/// Puts plans read as flat rows back together: milestones under their
/// plan, phases under their milestone, links under their plan, each in
/// the order given.
pub fn assemble_plans((mut plans, milestones, phases, links): PlanRows) -> Vec<Plan> {
    let mut by_milestone: HashMap<i64, Vec<Phase>> = HashMap::new();
    for (milestone_id, phase) in phases {
        by_milestone.entry(milestone_id).or_default().push(phase);
    }
    for plan in &mut plans {
        plan.milestones = milestones.iter().filter(|(p, _)| *p == plan.id).map(|(_, m)| Milestone { phases: by_milestone.remove(&m.id).unwrap_or_default(), ..m.clone() }).collect();
        plan.links = links.iter().filter(|(p, _)| *p == plan.id).map(|(_, l)| l.clone()).collect();
    }
    plans
}

/// Session ids `recall-eval` and `work-recall-eval` record under: not real
/// work, so usage statistics and session search leave them out (gotcha
/// 112998).
pub const EVAL_SESSION_PREFIX: &str = "recall-eval-";

/// Where a repo is in its life (H6). Only `set_repo_lifecycle` changes it,
/// never a scan. `Sunset` and `Deprecated` are labels; `Archived` freezes
/// the repo: nothing scans into it. A repo with no row is `Active`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepoLifecycle {
    #[default]
    Active,
    Sunset,
    Deprecated,
    Archived,
}

impl RepoLifecycle {
    pub fn as_db_str(&self) -> &'static str {
        match self {
            RepoLifecycle::Active => "active",
            RepoLifecycle::Sunset => "sunset",
            RepoLifecycle::Deprecated => "deprecated",
            RepoLifecycle::Archived => "archived",
        }
    }

    /// `None` for anything else, so a tool can refuse a typo.
    pub fn from_db_str(s: &str) -> Option<Self> {
        match s {
            "active" => Some(RepoLifecycle::Active),
            "sunset" => Some(RepoLifecycle::Sunset),
            "deprecated" => Some(RepoLifecycle::Deprecated),
            "archived" => Some(RepoLifecycle::Archived),
            _ => None,
        }
    }
}

/// A repo's `repo_lifecycle` row. `dismissed_at` is when its inactivity
/// notice was last dismissed.
#[derive(Debug, Clone, PartialEq)]
pub struct RepoLifecycleRow {
    pub state: RepoLifecycle,
    pub changed_at: String,
    pub reason: Option<String>,
    pub dismissed_at: Option<String>,
}

/// When a snippet was last saved, installed or checked (H8e), kept by
/// name in the personal repo. An install or a check runs in the CLI with no
/// session, so it can't be a session event; the name survives a
/// migrate-graph, which renumbers the snippet's node.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SnippetUse {
    pub name: String,
    pub last_saved_at: Option<String>,
    pub last_installed_at: Option<String>,
    pub last_checked_at: Option<String>,
    /// The repo the last install ran in.
    pub installed_from_repo: Option<String>,
}

/// A person's reaction to a code-review finding, keyed by the finding's
/// fingerprint so it holds across runs, entry points and stores. Finding
/// state lives here, never on a `Gotcha` node (gotchas are curated, not
/// resolved: decision 54003).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReviewState {
    pub fingerprint: String,
    /// `decision`, `gotcha`, ...; empty when the reaction came in without it.
    pub category: String,
    /// `accepted`, `dismissed` or `resolved`.
    pub state: String,
    pub reason: Option<String>,
    pub updated_at: Option<String>,
}

pub const REVIEW_STATES: &[&str] = &["accepted", "dismissed", "resolved"];

/// One use `record_snippet_use` stamps with the current time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SnippetUseKind<'a> {
    Saved,
    Installed { from_repo: &'a str },
    Checked,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConsolidationProposal {
    pub proposal_id: i64,
    pub source_ids: Vec<i64>,
    pub sources_digest: String,
    /// `proposed`, `accepted` or `rejected`.
    pub state: String,
    pub created_at: String,
}

/// One memory shown in one context of a session (`recall_shown`,
/// milestone 4): `context` is a subagent's id or `main#<n>`, `source` how
/// it was shown.
#[derive(Debug, Clone, PartialEq)]
pub struct RecallShown {
    pub session_id: String,
    pub context: String,
    pub node_id: i64,
    pub source: String,
    pub shown_at: String,
}

/// One notable action tagged with a caller-supplied `session_id` —
/// Module 6's cross-tool session correlation. Not scan-scoped (unlike
/// `ScanHistoryEntry`, which only exists inside one `scan_repo` call): any
/// write tool (`scan_repo`, `add_note`, `ingest_notes`, `explain_symbol`)
/// records one `"activity"`-kind row per call when the caller passes the
/// same `session_id` across calls, regardless of tool or repo-write-type,
/// so `get_session` can return one correlated feed spanning multiple
/// MCP/REST clients working the same session.
///
/// `node_id`/`event_kind` (Module 8, usage/knowledge-reuse tracking): a
/// read tool (`list_gotchas`/`get_symbol`/`related_context`/
/// `semantic_search`) that actually returned an existing node records a
/// `"hit"`-kind row instead, with `node_id` set to the node it reused when
/// there's a single clear one (`None` for a multi-result listing) — this is
/// what makes "knowledge was reused" queryable directly instead of parsed
/// out of `description`'s free text. `event_kind` defaults to `"activity"`
/// for every pre-existing row/caller.
#[derive(Debug, Clone)]
pub struct SessionEvent {
    pub id: i64,
    pub repo: String,
    pub session_id: String,
    pub tool_name: String,
    pub description: String,
    pub node_id: Option<i64>,
    pub event_kind: String,
    pub created_at: String,
    /// The Claude Code subagent the event came from (the hook payload's
    /// `agent_id`); `None` for the main session. Work-time recall keeps its
    /// shown set and activation per context (milestone 3b).
    pub agent_id: Option<String>,
}

/// One local coding session's token/cost usage for one `(repo, session_id,
/// model)` — Module 8's usage-tracking half. Named distinctly from
/// `agentops-llm`'s own (unrelated) `Usage` type, which is a single LLM
/// API call's prompt/completion token count, not a whole session's.
/// `session_id` here is Claude Code's own session UUID (the JSONL
/// filename), *not* necessarily the same string a caller passes as
/// `session_id` to an MCP tool call (`SessionEvent::session_id`) — see
/// `agentops-api::usage`'s heuristic join for why those two can't be
/// assumed equal.
/// Suffix on `session_id` marking a row as one session's *subagent* usage
/// (Claude Code's `<session>/subagents/agent-*.jsonl`), aggregated
/// separately from the parent's own row so the main/subagent split stays
/// visible. A suffix rather than a separate column because subagents often
/// run on the same model as their parent, and `(repo, session_id, model)`
/// is the table's unique key.
pub const SUBAGENT_SESSION_SUFFIX: &str = "#subagents";

#[derive(Debug, Clone)]
pub struct NewSessionUsage {
    pub repo: String,
    pub session_id: String,
    pub model: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub cost_estimate_usd: f64,
    /// Largest single-request context (input + cache read + cache write)
    /// seen in this bucket — how big the conversation got, as opposed to
    /// the cumulative totals above. Never add it to them.
    pub peak_context_tokens: i64,
    pub session_started_at: String,
    pub session_ended_at: String,
}

#[derive(Debug, Clone)]
pub struct SessionUsage {
    pub id: i64,
    pub repo: String,
    pub session_id: String,
    pub model: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub cost_estimate_usd: f64,
    pub peak_context_tokens: i64,
    pub session_started_at: String,
    pub session_ended_at: String,
    pub recorded_at: String,
}

/// One simulated session reset (see `agentops-cli usage report`): what the
/// session's summed context would have been had it reset to baseline +
/// handoff whenever context passed `threshold`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ResetSim {
    pub threshold: i64,
    pub resets: usize,
    pub simulated_tokens: i64,
    /// `1 - simulated / actual`; an upper bound (re-exploration after a
    /// reset isn't modelled).
    pub savings: f64,
}

/// Where one session's tokens went -- both the store input and the wire
/// type of `POST /repos/{id}/usage/sync`'s `reports`. `source` is
/// `"transcript"` (exact, parsed from a local transcript) or `"agent"`
/// (self-reported via the `report_usage` MCP tool, an estimate). A
/// transcript row is never overwritten by an agent one.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct NewSessionReport {
    /// Set by whoever stores the report, never trusted from the wire.
    #[serde(default)]
    pub repo: String,
    pub session_id: String,
    pub source: String,
    pub agent: String,
    #[serde(default)]
    pub calls: i64,
    #[serde(default)]
    pub tasks: i64,
    #[serde(default)]
    pub baseline_tokens: i64,
    #[serde(default)]
    pub peak_context: i64,
    #[serde(default)]
    pub total_context_tokens: i64,
    #[serde(default)]
    pub output_tokens: i64,
    #[serde(default)]
    pub compactions: i64,
    /// Re-read cost per category: calibrated tokens x calls carrying them.
    #[serde(default)]
    pub categories: std::collections::BTreeMap<String, i64>,
    #[serde(default)]
    pub resets: Vec<ResetSim>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SessionReport {
    #[serde(flatten)]
    pub report: NewSessionReport,
    pub recorded_at: String,
}

/// One AgentOps-initiated LLM API call — the server's *own* model spend
/// (`explain_symbol`, note classification, docgen module grouping, ...),
/// as opposed to `SessionUsage`'s coding-agent session totals. Append-only,
/// one row per call, failures included (`success: false`, zero tokens), so
/// a 429-heavy provider shows up as such rather than looking free.
/// `cost_estimate_usd` is `None` whenever the model has no known rate
/// (free tiers, unrecognized ids) — never a guessed default.
#[derive(Debug, Clone)]
pub struct NewLlmUsage {
    pub repo: String,
    pub operation: String,
    pub provider: String,
    pub model: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost_estimate_usd: Option<f64>,
    pub latency_ms: i64,
    pub success: bool,
    pub error_kind: Option<String>,
}

#[derive(Debug, Clone)]
pub struct LlmUsage {
    pub id: i64,
    pub repo: String,
    pub operation: String,
    pub provider: String,
    pub model: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost_estimate_usd: Option<f64>,
    pub latency_ms: i64,
    pub success: bool,
    pub error_kind: Option<String>,
    pub recorded_at: String,
}

/// The codebase graph port. One adapter today (`SqliteGraphStore`); the
/// trait boundary is what lets a future adapter (Postgres-backed, shared
/// across repos) exist without touching any use-case or MCP-handler code.
pub trait GraphStore {
    /// `PostgresGraphStore` enforces this trait's own natural-key identity
    /// rule (`repo, kind, path, name, container`) at the schema level via a
    /// unique index (`idx_nodes_natural_key`) — a direct `add_node` call for
    /// a node whose natural key collides with an existing row now fails
    /// loudly there instead of silently creating a duplicate. Not a concern
    /// for any current call site (every one already goes through
    /// `upsert_node`, which checks first), but worth knowing before adding a
    /// new one that calls `add_node` directly.
    fn add_node(&self, node: NewNode) -> Result<i64>;
    fn get_node(&self, repo: &str, id: i64) -> Result<Option<Node>>;
    fn nodes_by_kind(&self, repo: &str, kind: NodeKind) -> Result<Vec<Node>>;
    /// Every node whose `path` is exactly `path` (repo-relative): a file's
    /// `File` node and the symbols defined in it. Work-time recall starts
    /// from these to reach the notes that `Affects` a file's symbols.
    fn nodes_in_file(&self, repo: &str, path: &str) -> Result<Vec<Node>>;
    /// Nodes of `kinds` whose content contains `needle` (case-insensitive,
    /// a plain substring, not a full-text query), up to `limit`, by id.
    /// Work-time recall uses it to find memories that mention a file's
    /// path, where `search_lexical` would split the path into words (and
    /// the two stores combine those differently).
    fn nodes_mentioning(&self, repo: &str, needle: &str, kinds: &[NodeKind], limit: usize) -> Result<Vec<Node>>;
    /// How many `File` nodes are named `basename` (the path's last segment),
    /// so a bare `lib.rs` counts as a mention only when it's unique.
    fn count_files_named(&self, repo: &str, basename: &str) -> Result<usize>;
    /// All nodes across every kind with `prominence == Pinned` in `repo` --
    /// backs the sticky-pin "always inject" context feature. Unlike
    /// `nodes_by_kind`, this is kind-agnostic: a pinned node can be a
    /// `Gotcha`, `Decision`, `Note`, or any other kind a human chose to
    /// keep permanently visible.
    fn nodes_pinned(&self, repo: &str) -> Result<Vec<Node>>;
    fn all_nodes(&self, repo: &str) -> Result<Vec<Node>>;
    /// Natural-key lookup — identity is `(repo, kind, path, name,
    /// container)`, `NULL` path/name/container compared with `IS` so two
    /// nodes both missing a value (e.g. two `File` nodes with no `name`)
    /// don't spuriously match each other via `=`.
    fn find_node(&self, repo: &str, kind: NodeKind, path: Option<&str>, name: Option<&str>, container: Option<&str>) -> Result<Option<Node>>;
    /// Updates in place, preserving `id` — so edges into/out of this node
    /// (e.g. a `Gotcha`'s `Affects` edge) survive a rescan.
    fn update_node(&self, repo: &str, id: i64, start_line: Option<i64>, end_line: Option<i64>, content: Option<String>) -> Result<()>;
    /// Marks a node curated and sets its prominence in one call -- there's
    /// no standalone "mark curated but change nothing" action, since
    /// choosing a prominence *is* the curation act. `reason` should be
    /// `Some` (non-empty) when `prominence` is `Reduced`, `None` when
    /// `Full` -- enforced by the API layer, not the store. A separate
    /// mutator, not a new `update_node` parameter, so `upsert_node`
    /// (called by every rescan/note-ingest) never touches it: a gotcha's
    /// curation survives every future rescan the same way an embedding does.
    /// `NeedsReview` leaves `curated` false: no person has looked at the
    /// node yet, which is the point of the state.
    fn set_curation(&self, repo: &str, node_id: i64, prominence: NodeProminence, reason: Option<&str>) -> Result<()>;
    /// Sets a memory's class and, for `Temporal`, the date it ends. A
    /// separate mutator for the same reason as `set_curation`: every
    /// rescan and note ingest goes through `upsert_node`, which must never
    /// reset it.
    fn set_memory_class(&self, repo: &str, node_id: i64, class: MemoryClass, until: Option<&str>) -> Result<()>;
    /// Sets the hosts a memory is tied to; `None` (or an empty list) ties
    /// it to none, so it shows everywhere. Kept across rescans, like the class.
    fn set_memory_scope(&self, repo: &str, node_id: i64, hosts: Option<&[String]>) -> Result<()>;
    /// Fills a memory's provenance (H1): each `Some` field is written only
    /// where the column is still NULL, so the first writer's record stands.
    /// Kept across rescans, like the class. Errors on an unknown id.
    fn set_provenance(&self, repo: &str, node_id: i64, provenance: &Provenance) -> Result<()>;
    /// Changes a node's kind in place (id, edges, embedding and curation
    /// kept): the Gotchas workspace's "set kind" on a `NeedsReview` memory.
    /// A vault-backed note's file must be rewritten to the same kind by the
    /// caller, or the next ingest recreates a node of the old kind.
    fn set_node_kind(&self, repo: &str, node_id: i64, kind: NodeKind) -> Result<()>;
    /// Changes a node's `path` and `name` in place: its natural key. Id,
    /// edges, content (with its tags), curation and embedding are kept.
    /// The caller checks no other node holds the new key (there's no
    /// unique index on it) and moves a vault-backed note's file to match,
    /// or the next ingest recreates the node under its old key.
    fn rename_node(&self, repo: &str, node_id: i64, path: Option<&str>, name: &str) -> Result<()>;
    fn delete_nodes(&self, repo: &str, ids: &[i64]) -> Result<()>;

    fn add_edge(&self, repo: &str, src_id: i64, dst_id: i64, relation: EdgeRelation) -> Result<i64>;
    fn edges_from(&self, repo: &str, src_id: i64) -> Result<Vec<Edge>>;
    fn edges_to(&self, repo: &str, dst_id: i64) -> Result<Vec<Edge>>;
    fn all_edges(&self, repo: &str) -> Result<Vec<Edge>>;
    fn delete_edges_from(&self, repo: &str, src_id: i64, relation: EdgeRelation) -> Result<()>;
    /// Deletes exactly one edge by id -- unlike `delete_edges_from`'s bulk
    /// "every edge of this relation from this source" semantics, needed for
    /// selective pruning where some edges from the same source must survive
    /// (reinforced) while others are dropped in the same pass (a
    /// `References` edge whose target reference disappeared this scan --
    /// see `agentops-mcp::scan::persist`, Initiative 1 of the CLS-inspired
    /// retrieval plan). A no-op, not an error, if `edge_id` doesn't exist or
    /// belongs to a different repo.
    fn delete_edge(&self, repo: &str, edge_id: i64) -> Result<()>;
    /// Bumps `edge_id`'s weight (capped), always. Bumps `updated_at` to now
    /// only when `bump_confirmed_at` is true — called instead of `add_edge`
    /// when `connect_many` finds the target edge already exists, so repeat
    /// matches strengthen a relationship instead of being silently skipped.
    ///
    /// `bump_confirmed_at` must be `false` for the automatic every-scan
    /// note re-match (Module B, `agentops_notes::ingest_vault` called from
    /// `scan::persist`) and `true` only for an explicit, human-initiated
    /// reinforcement (re-adding the same note via `add_note`). Otherwise
    /// `updated_at` would be refreshed to "now" on every single rescan
    /// regardless of whether the target symbol's content actually changed
    /// — a real bug caught while wiring up bi-temporal staleness surfacing
    /// (`tool_get_symbol`): the automatic rematch made every gotcha look
    /// freshly confirmed immediately after any edit, permanently defeating
    /// the "has this symbol changed since the note was last confirmed
    /// relevant" comparison against `node_history`.
    fn reinforce_edge(&self, repo: &str, edge_id: i64, bump_confirmed_at: bool) -> Result<()>;

    fn record_scan(&self, repo: &str, entries: &[NewScanHistoryEntry]) -> Result<i64>;
    fn latest_scan(&self, repo: &str) -> Result<Option<ScanHistory>>;
    fn list_scans(&self, repo: &str) -> Result<Vec<ScanHistory>>;
    fn scan_entries(&self, scan_id: i64) -> Result<Vec<ScanHistoryEntry>>;

    /// Attaches (or replaces) `node_id`'s embedding — a separate step from
    /// node creation, not a `NewNode` field, so callers that never embed
    /// (most of `agentops-notes`) never need to know embeddings exist at
    /// all. Update-safe: a node's content (and thus embedding) can change
    /// across rescans while its id stays stable, so this must overwrite any
    /// existing embedding for `node_id`, not just insert-once. Mirrors
    /// `DocbrainStore::upsert_doc_node`'s "insert node, then a separate
    /// insert into the vector table" precedent, just as its own method
    /// rather than folded into `add_node`.
    fn set_embedding(&self, repo: &str, node_id: i64, embedding: &[f32]) -> Result<()>;
    /// Reads back `node_id`'s raw embedding, if it has one -- `None` covers
    /// both "node doesn't exist in this repo" and "exists but was never
    /// embedded", the same way `search_similar` already treats an
    /// unembedded node as simply absent from KNN results rather than an
    /// error. Needed by `agentops-embeddings-train` (Initiative 5,
    /// CLS-inspired retrieval plan) for hard-negative mining and
    /// query-time re-ranking, where a raw vector is needed for a
    /// *specific* node id rather than a KNN search's already-ranked list.
    fn get_embedding(&self, repo: &str, node_id: i64) -> Result<Option<Vec<f32>>>;
    /// KNN search — nearest first, `distance` as the score (lower = closer).
    /// `distance` is L2 on every store (Postgres converts its cosine
    /// distance), so for the normalized vectors written here cosine is
    /// `1 - distance^2 / 2` everywhere (gotcha 744217).
    /// `kind`, if given, restricts results to one `NodeKind` (e.g. only
    /// `Gotcha`/`Decision` for a "what do we already know" search, vs. only
    /// `Symbol` for "what code does this").
    fn search_similar(&self, repo: &str, embedding: &[f32], top_k: usize, kind: Option<NodeKind>) -> Result<Vec<(Node, f32)>>;

    /// Recomputes and upserts `repo`'s `RepoState` row from the current
    /// graph (top 5 `Gotcha`/`Decision` nodes by `effective_weight`, summed
    /// across their own outgoing `Affects` edges — see `rank_notes_by_weight`).
    /// Ranking is computed identically on both backends — in Rust, not in
    /// SQL — so the two adapters can never silently diverge on what "top"
    /// means.
    fn refresh_repo_state(&self, repo: &str) -> Result<RepoState>;
    /// Reads the cached snapshot without recomputing it. `None` means no
    /// scan with gotchas/decisions has ever refreshed it yet for this repo
    /// — a real, expected state for a repo scanned before this feature
    /// existed, not an error.
    fn get_repo_state(&self, repo: &str) -> Result<Option<RepoState>>;

    /// Upserts `repo`'s generated Documentation Viewer page as an
    /// already-serialized JSON blob (`agentops_docgen::DocPage`, serialized
    /// by the caller). Deliberately typed as a plain string rather than
    /// `&DocPage`: `agentops-docgen` depends on this crate for `GraphStore`,
    /// so the reverse dependency would be a cycle. The caller (`agentops-mcp`,
    /// which already depends on both `agentops-graph` and
    /// `agentops-docgen`) owns the typed value and the `serde_json::to_string`
    /// call; this trait only ever sees opaque text.
    fn save_doc_page(&self, repo: &str, generated_at: &str, content_json: &str) -> Result<()>;
    /// Reads back `(generated_at, content_json)` for `repo`, if a doc page
    /// has ever been generated for it. `None` is the expected state for a
    /// repo scanned before this feature existed, or before its first scan
    /// completes.
    fn get_doc_page(&self, repo: &str) -> Result<Option<(String, String)>>;

    /// Records `node_id`'s content as of now: closes whatever version was
    /// previously open for it (if any — a no-op for a brand-new node's
    /// first version) and opens a new one with `content`/`start_line`/
    /// `end_line`. Called from `persist()` for every `Added`/`Changed`
    /// symbol, right alongside the existing `scan_history_entries` write —
    /// same trigger, same `added`/`changed` classification, no new
    /// comparison logic. Always pass the *new*, post-upsert values, not the
    /// old ones: the old content is already durably captured in whatever
    /// version this call closes out.
    fn snapshot_node_version(&self, node_id: i64, content: Option<&str>, start_line: Option<i64>, end_line: Option<i64>) -> Result<()>;
    /// Closes `node_id`'s currently-open version with no replacement —
    /// called on `Removed` symbols, so `node_history` accurately shows "the
    /// last known content was valid until removal," not "still open
    /// forever" for a node that no longer exists.
    fn close_node_version(&self, node_id: i64) -> Result<()>;
    /// Every version of `node_id`, most recent first.
    fn node_history(&self, node_id: i64) -> Result<Vec<NodeVersion>>;
    /// The version that was valid at `timestamp` (`valid_from <= timestamp`
    /// and (`valid_until IS NULL` or `valid_until > timestamp`)) — `None` if
    /// `node_id` has no version history at all (e.g. scanned before this
    /// feature existed).
    fn node_as_of(&self, node_id: i64, timestamp: &str) -> Result<Option<NodeVersion>>;

    /// Records one `SessionEvent` row — see its doc comment. `repo`-scoped
    /// like everything else in this trait, but note `session_events` (unlike
    /// `session_id` returns) is queried by `(repo, session_id)` together:
    /// a session_id is only meaningful within one repo's activity feed.
    fn record_session_event(&self, repo: &str, session_id: &str, tool_name: &str, description: &str, node_id: Option<i64>, event_kind: &str) -> Result<i64> {
        self.record_session_event_in(repo, session_id, tool_name, description, node_id, event_kind, None)
    }
    /// `record_session_event` for one context: `agent_id` is the subagent
    /// the event came from, `None` for the main session.
    #[allow(clippy::too_many_arguments)]
    fn record_session_event_in(&self, repo: &str, session_id: &str, tool_name: &str, description: &str, node_id: Option<i64>, event_kind: &str, agent_id: Option<&str>) -> Result<i64>;
    /// Every event recorded under `session_id` in `repo`, oldest first —
    /// the correlated feed `get_session` renders.
    fn session_events(&self, repo: &str, session_id: &str) -> Result<Vec<SessionEvent>>;
    /// Claims `ids` as shown in one `context` of a session (milestone 4,
    /// F71): records each `(session_id, context, node_id)` not recorded yet
    /// and returns just those, in `ids`' order. Parallel hook calls in one
    /// context each get a disjoint share, so a memory is shown there once.
    /// `source` is how it was shown: `prompt_seed`, `subagent_seed`,
    /// `file_cue` or `error_cue`.
    fn claim_shown(&self, repo: &str, session_id: &str, context: &str, ids: &[i64], source: &str) -> Result<Vec<i64>>;
    /// The `claim_shown` rows of `repo`, oldest first: one session's, or
    /// every session's when `session_id` is `None`; with `since` (a date or
    /// timestamp, compared as text), only rows shown at or after it.
    fn recall_shown_rows(&self, repo: &str, session_id: Option<&str>, since: Option<&str>) -> Result<Vec<RecallShown>>;
    /// Records a new proposal, state `proposed`.
    fn record_proposal(&self, repo: &str, proposal_id: i64, source_ids: &[i64], sources_digest: &str) -> Result<()>;
    /// Every proposal of `repo`, oldest first, in any state.
    fn proposals(&self, repo: &str) -> Result<Vec<ConsolidationProposal>>;
    fn set_proposal_state(&self, repo: &str, proposal_id: i64, state: &str) -> Result<()>;
    /// Records that the model judged consolidation candidate `candidate_id`
    /// not worth a memory while its sources read as `sources_digest`.
    /// Replaces an earlier verdict on the same candidate.
    fn record_not_worth(&self, repo: &str, candidate_id: &str, sources_digest: &str) -> Result<()>;
    /// Every "not worth" verdict of `repo`: `(candidate_id, sources_digest)`.
    fn not_worth(&self, repo: &str) -> Result<Vec<(String, String)>>;
    /// Claims a hook event's idempotency key (H3), so a retried POST runs
    /// the event once: `New` records the key as pending and the caller runs
    /// the event; `Pending` and `Done` mean an earlier call has it. Keys
    /// older than a day are pruned first. Transient: `migrate-graph` never
    /// copies them.
    fn claim_hook_reply(&self, repo: &str, key: &str) -> Result<HookClaim>;
    /// Stores the reply (hook output JSON, `None` for none) for a key this
    /// caller claimed, so a retry gets the same answer.
    fn finish_hook_reply(&self, repo: &str, key: &str, output: Option<&str>) -> Result<()>;
    /// Drops a claimed key whose event failed, so a retry runs it again.
    fn release_hook_reply(&self, repo: &str, key: &str) -> Result<()>;
    /// Records a new, unbound handoff (H4), unless `from_session` already
    /// has an open one (`open_handoff_from`): false then, and nothing is
    /// written. The check and the insert are one atomic step, so two
    /// concurrent handoffs of a session leave one receipt. `expired` is
    /// ignored (it is computed). A new handoff passes no `to_session`, not
    /// `cancelled`, and an empty `created_at` (now); migrate-graph passes
    /// the original row, so a bound, cancelled or expired one stays so.
    fn record_handoff(&self, repo: &str, handoff: &Handoff) -> Result<bool>;
    /// Every handoff of `repo`, oldest first; with `session`, only those it
    /// handed off or received.
    fn handoffs(&self, repo: &str, session: Option<&str>) -> Result<Vec<Handoff>>;
    /// The handoff that keeps `session` from writing: one it handed off
    /// that is bound, or unbound and neither cancelled nor expired.
    fn open_handoff_from(&self, repo: &str, session: &str) -> Result<Option<Handoff>>;
    /// Binds an unbound, uncancelled, unexpired receipt to the incoming
    /// session. False when it isn't one; the caller checks the hash and
    /// agent first.
    fn bind_handoff(&self, repo: &str, receipt_id: i64, to_session: &str) -> Result<bool>;
    /// Cancels an unbound, unexpired handoff. False when it is bound,
    /// cancelled, expired or unknown.
    fn cancel_handoff(&self, repo: &str, receipt_id: i64) -> Result<bool>;
    /// Writes a plan with its milestones and phases in one transaction
    /// (ADR 0060): every milestone at `rev` 1, unapproved, every phase
    /// pending. The caller validated the contracts.
    fn create_plan(&self, repo: &str, title: &str, goal: &str, decided: &[String], session: Option<&str>, milestones: &[NewMilestone]) -> Result<i64>;
    /// `repo`'s plans, oldest first, whole; with `plan_id`, only that one.
    fn plans(&self, repo: &str, plan_id: Option<i64>) -> Result<Vec<Plan>>;
    /// Changes the plan's title, goal or decided items (each when `Some`).
    /// Every milestone's `rev` goes up, since what was approved changed.
    /// False when there is no such plan.
    fn update_plan(&self, repo: &str, plan_id: i64, title: Option<&str>, goal: Option<&str>, decided: Option<&[String]>) -> Result<bool>;
    /// Adds a milestone at the end (`milestone_id` `None`) or edits one,
    /// which raises its `rev`. `None` when the plan or milestone isn't
    /// this repo's.
    fn set_milestone(&self, repo: &str, plan_id: i64, milestone_id: Option<i64>, title: &str, goal: &str) -> Result<Option<i64>>;
    /// Adds a phase at the end of a milestone (`phase_id` `None`) or edits
    /// one's title and contract; either raises the milestone's `rev` in
    /// the same transaction. A running or in-review phase is `Locked`.
    fn set_phase(&self, repo: &str, milestone_id: i64, phase_id: Option<i64>, phase: &NewPhase) -> Result<PhaseEdit>;
    /// Moves a phase to `to` when its status is one of `from`, and, with
    /// `needs_approval`, only while its milestone is approved at the
    /// current `rev`: check and write in one transaction. `result`, when
    /// given, replaces the stored one. A move to running records
    /// `refs.base_sha` when given and clears the merge approval, as does
    /// any result write. A move to done is refused (`Unmerged`) unless
    /// `refs.head_sha` equals the stored merge approval and
    /// `refs.merged_sha` is given, which it then records (ADR 0061).
    fn move_phase(&self, repo: &str, phase_id: i64, from: &[PhaseStatus], to: PhaseStatus, needs_approval: bool, result: Option<&str>, refs: &PhaseRefs) -> Result<PhaseMove>;
    /// Records the author's merge approval of an in-review phase at
    /// `head_sha`, by `by`, in one conditional write: only while the phase
    /// is in review with exactly this stored `result` and `base_sha`, the
    /// ones the accepted merge rendering showed. False otherwise.
    fn approve_merge(&self, repo: &str, phase_id: i64, head_sha: &str, by: &str, result: Option<&str>, base_sha: Option<&str>) -> Result<bool>;
    /// Approves each `(milestone_id, rev)` of the plan, all or none: one
    /// transaction, a conditional write per milestone. Returns the ids that
    /// weren't at that `rev` (or aren't the plan's); empty means approved.
    fn approve_milestones(&self, repo: &str, plan_id: i64, revs: &[(i64, i64)], by: &str, session: Option<&str>) -> Result<Vec<i64>>;
    /// Links a node (a decision note) to the plan; a repeat is a no-op.
    fn link_plan(&self, repo: &str, plan_id: i64, node_id: i64, relation: &str) -> Result<()>;
    /// Writes a whole plan as read from another store (migrate-graph):
    /// new ids, every other column kept. Returns the new plan id.
    fn import_plan(&self, repo: &str, plan: &Plan) -> Result<i64>;
    /// `repo`'s lifecycle row; `None` when it was never set (active).
    fn repo_lifecycle(&self, repo: &str) -> Result<Option<RepoLifecycleRow>>;
    /// Sets the state and reason, `changed_at` now, keeping `dismissed_at`.
    fn set_repo_lifecycle(&self, repo: &str, state: RepoLifecycle, reason: Option<&str>) -> Result<()>;
    /// Records that `repo`'s inactivity notice was dismissed now.
    fn dismiss_inactive(&self, repo: &str) -> Result<()>;
    /// Writes a row as it was (migrate-graph).
    fn restore_repo_lifecycle(&self, repo: &str, row: &RepoLifecycleRow) -> Result<()>;
    /// Stamps one use of snippet `name` in `repo` (a personal repo) now,
    /// keeping its other dates (H8e).
    fn record_snippet_use(&self, repo: &str, name: &str, kind: SnippetUseKind) -> Result<()>;
    /// Every snippet use row in `repo`, by name.
    fn snippet_uses(&self, repo: &str) -> Result<Vec<SnippetUse>>;
    /// Writes a row as it was (migrate-graph).
    fn restore_snippet_use(&self, repo: &str, row: &SnippetUse) -> Result<()>;
    /// When each of `ids` was first inserted, as UTC `YYYY-MM-DD HH:MM:SS`, for
    /// the ones that know it:
    /// nodes inserted before this column existed have none (unknown, never
    /// "very old"). Read here rather than as a `Node` field so the Postgres
    /// `SELECT *` sites need no TIMESTAMPTZ plumbing (gotcha 53953).
    fn created_at(&self, repo: &str, ids: &[i64]) -> Result<HashMap<i64, String>>;
    /// Sets node `id`'s creation time as it was, `None` meaning unknown
    /// (migrate-graph: a copy must not take the copy's own time).
    fn set_created_at(&self, repo: &str, id: i64, at: Option<&str>) -> Result<()>;
    /// Records a reaction to review finding `row.fingerprint`, replacing an
    /// earlier one. An insert when the fingerprint was never seen here (a
    /// bare UPDATE would silently do nothing, gotcha 54091); an empty
    /// `category` keeps the stored one. Also migrate-graph's restore.
    fn set_review_state(&self, repo: &str, row: &ReviewState) -> Result<()>;
    /// Every review reaction in `repo`, by fingerprint.
    fn review_states(&self, repo: &str) -> Result<Vec<ReviewState>>;
    /// Every event recorded for `repo` across *every* session_id, optionally
    /// filtered to one `event_kind` ("hit" or "activity") — unlike
    /// `session_events` above, not scoped to one caller-chosen session_id.
    /// `agentops-api::usage`'s dashboard aggregation is the reason this
    /// exists: a "hit" event's freeform `session_id` can't be assumed to
    /// match any particular `session_usage` row's real Claude Code session
    /// UUID, so counting/joining usage has to start from "every hit in this
    /// repo," not "every hit in one session."
    fn session_events_for_repo(&self, repo: &str, event_kind: Option<&str>) -> Result<Vec<SessionEvent>>;
    /// Full-text search over `repo`'s session events (H8d, `search_sessions`):
    /// an event matches when its description holds every word of `query`.
    /// Both stores AND the words, unlike `search_lexical` (gotcha 79049).
    /// Best match first, ties newest first; eval sessions
    /// (`EVAL_SESSION_PREFIX`) are left out. Repo is filtered inside the
    /// query, before `limit` (gotcha 450208).
    fn search_session_events(&self, repo: &str, query: &str, limit: usize) -> Result<Vec<SessionEvent>>;

    /// Records (or, on a repeat call for the same `(repo, session_id,
    /// model)`, updates) one local coding session's token/cost usage —
    /// Module 8's usage-tracking half, sourced from `agentops-cli usage
    /// sync` parsing a local Claude Code JSONL transcript, not from any MCP
    /// tool call. Upsert, not insert: a session's JSONL file grows while
    /// the session is still active, so re-syncing it must replace the
    /// running total, not add a second row (see the `idx_session_usage_unique`
    /// unique index this keys on).
    fn upsert_session_usage(&self, usage: NewSessionUsage) -> Result<i64>;
    /// Every `SessionUsage` row for `repo`, most recently started first —
    /// the raw material `agentops-api::usage`'s heuristic join aggregates
    /// against `session_events`' `"hit"`-kind rows.
    fn session_usage_for_repo(&self, repo: &str) -> Result<Vec<SessionUsage>>;

    /// Upserts one session's token breakdown, keyed `(repo, session_id)`.
    /// `Ok(None)` when ignored: an `"agent"` report never replaces a
    /// `"transcript"` one.
    fn upsert_session_report(&self, report: NewSessionReport) -> Result<Option<i64>>;
    /// Every `SessionReport` for `repo`, most recently recorded first.
    fn session_reports_for_repo(&self, repo: &str) -> Result<Vec<SessionReport>>;

    /// Appends one `NewLlmUsage` row — plain insert, never an upsert (each
    /// call is its own row, unlike `upsert_session_usage`'s running total).
    fn record_llm_usage(&self, usage: NewLlmUsage) -> Result<i64>;
    /// Every `LlmUsage` row for `repo`, oldest first.
    fn llm_usage_for_repo(&self, repo: &str) -> Result<Vec<LlmUsage>>;

    /// Creates a native task. For a Linear-sourced task, prefer
    /// `upsert_external_task` instead, which is idempotent on
    /// `(external_source, external_id)` — this always inserts a new row.
    fn create_task(&self, task: NewTask) -> Result<i64>;
    fn get_task(&self, id: i64) -> Result<Option<Task>>;
    fn list_tasks(&self, repo: &str) -> Result<Vec<Task>>;
    fn update_task_status(&self, id: i64, status: TaskStatus) -> Result<()>;
    /// Inserts a task keyed on `(external_source, external_id)`, or updates
    /// the existing row in place if that pair already exists — the
    /// Linear-sync pull path calling this repeatedly must never duplicate
    /// an already-synced issue.
    fn upsert_external_task(&self, task: NewTask) -> Result<i64>;
    /// Idempotent: re-linking the same `(task_id, node_id, relation)` is a
    /// no-op, not a duplicate row.
    fn link_task(&self, task_id: i64, node_id: i64, relation: &str) -> Result<()>;
    fn task_links(&self, task_id: i64) -> Result<Vec<TaskLink>>;

    /// BM25-ranked full-text search over `name`/`content` (SQLite FTS5 /
    /// Postgres `tsvector`, adapter-specific). Kept automatically in sync
    /// with `nodes` at the database level (triggers), not by any Rust
    /// call site — see each adapter's migration for why. The returned
    /// score is **adapter-internal and ordering-only**: SQLite's `bm25()`
    /// is lower-is-better, Postgres's `ts_rank` is higher-is-better: do not
    /// compare scores across adapters or against `search_similar`'s cosine
    /// distance — the result `Vec` is already sorted best-first, which is
    /// the only thing `agentops-retrieval`'s fusion actually relies on.
    fn search_lexical(&self, repo: &str, query: &str, top_k: usize, kind: Option<NodeKind>) -> Result<Vec<(Node, f32)>>;
    /// `search_lexical`, plus every further hit tied with the `top_k`-th on
    /// rank, up to `LEXICAL_TIES_MAX_FACTOR` × `top_k` in all; ordered by
    /// rank, then id. Recall's per-keyword pools use it: cutting a tied
    /// block at `top_k` decided membership by row order, then by id, and
    /// cost recall cases either way (milestone 4, gotcha 349916).
    fn search_lexical_ties(&self, repo: &str, query: &str, top_k: usize, kind: Option<NodeKind>) -> Result<Vec<(Node, f32)>>;
    /// Cheap exact/substring name match, case-insensitive — an exact
    /// `name` match ranks first, then substring matches shortest-name
    /// first. Same "best-first, don't compare the score across sources"
    /// contract as `search_lexical`.
    fn search_exact(&self, repo: &str, query: &str, top_k: usize, kind: Option<NodeKind>) -> Result<Vec<(Node, f32)>>;

    // -- Batch primitives (Postgres pool/batching plan, Phase 2) --
    //
    // Every method below has a correct, loop-based default impl, so
    // `SqliteGraphStore` inherits working (if unbatched) behavior for free
    // -- only `PostgresGraphStore` overrides these with real multi-row SQL
    // (`UNNEST`-based), since it's the adapter that actually pays a network
    // round trip per call. `agentops-mcp::scan::persist` is the intended
    // caller: one call per phase (files, symbols, edges, ...) instead of one
    // per row, cutting a full scan from O(files×symbols) round trips to
    // O(files+symbols) against Postgres, with no behavior change against
    // SQLite.

    /// Batched `find_node`. `keys` are `(kind, path, name, container)`
    /// tuples; a key with no matching node is simply absent from the
    /// returned map (never an error) -- same "missing means not found, not
    /// found means missing" contract `find_node` itself has, just batched.
    ///
    /// **Correctness note for any real (non-default) override**: `find_node`
    /// compares `NULL` path/name/container with `IS`, not `=`, so two
    /// distinct nodes that both happen to have no `name` (e.g. two `File`
    /// nodes) never spuriously match each other. A naive `UNNEST` + `=` join
    /// does *not* preserve that -- any override must replicate the `IS`
    /// semantics exactly (`PostgresGraphStore`'s does, via `COALESCE`-based
    /// equality against the same natural-key shape `idx_nodes_natural_key`
    /// uses).
    fn find_nodes_batch(&self, repo: &str, keys: &[(NodeKind, Option<&str>, Option<&str>, Option<&str>)]) -> Result<HashMap<NaturalKey, Node>> {
        let mut out = HashMap::new();
        for &(kind, path, name, container) in keys {
            if let Some(node) = self.find_node(repo, kind, path, name, container)? {
                out.insert((kind, path.map(str::to_string), name.map(str::to_string), container.map(str::to_string)), node);
            }
        }
        Ok(out)
    }

    /// Batched natural-key upsert -- the batch analog of the free function
    /// `upsert_node`, not a batched version of `add_node` alone. Returns ids
    /// in the same order as `nodes`, so a caller can `zip` the two slices
    /// back together. Tolerates `nodes` containing two (or more) entries
    /// sharing the same natural key -- last-wins, matching what a
    /// sequential loop of `upsert_node` calls would do. This is not just a
    /// hypothetical edge case: confirmed live in production that
    /// `agentops-mcp::scan::persist`'s scanner can legitimately emit two
    /// `Symbol` entries with the same `(path, name, container)` for one
    /// file, and a naive `ON CONFLICT`-based override that assumes
    /// otherwise fails outright ("ON CONFLICT DO UPDATE command cannot
    /// affect row a second time" -- Postgres refuses to let one `INSERT`
    /// statement affect the same row twice via its conflict target). Any
    /// override must dedupe its own insert batch before executing (see
    /// `PostgresGraphStore`'s implementation for the pattern: dedupe the
    /// arrays fed to `INSERT`, but resolve returned ids against the *full*,
    /// non-deduped input so every original position still gets one back).
    ///
    /// The default impl duplicates (rather than calls) the free function
    /// `upsert_node`'s exact `find_node`-then-`update_node`/`add_node` logic
    /// -- it can't just delegate to that free function per item, since
    /// `upsert_node` takes `&dyn GraphStore` and coercing `&Self` to that
    /// inside a default method body would require a `Self: Sized` bound,
    /// which would exclude this method from `dyn GraphStore`'s vtable --
    /// and every real caller in this codebase holds its store as
    /// `Box<dyn GraphStore>`/`&dyn GraphStore`, never a concrete generic
    /// `S: GraphStore`. Calling `self.find_node(...)`/`self.add_node(...)`
    /// directly (ordinary trait-method calls, not a free-function argument
    /// needing unsizing) keeps this dyn-compatible like every other method
    /// here.
    fn upsert_nodes_batch(&self, nodes: &[NewNode]) -> Result<Vec<i64>> {
        nodes
            .iter()
            .map(|n| match self.find_node(&n.repo, n.kind, n.path.as_deref(), n.name.as_deref(), n.container.as_deref())? {
                Some(existing) => {
                    self.update_node(&n.repo, existing.id, n.start_line, n.end_line, n.content.clone())?;
                    Ok(existing.id)
                }
                None => self.add_node(n.clone()),
            })
            .collect()
    }

    /// Batched `add_edge`. Unlike `upsert_nodes_batch`, plain inserts here
    /// have no natural-key conflict to resolve (an edge's identity is just
    /// its own new row), so there's no same-batch-duplicate precondition to
    /// document.
    fn add_edges_batch(&self, repo: &str, edges: &[(i64, i64, EdgeRelation)]) -> Result<()> {
        for &(src_id, dst_id, relation) in edges {
            self.add_edge(repo, src_id, dst_id, relation)?;
        }
        Ok(())
    }

    /// Batched `set_embedding`.
    fn set_embeddings_batch(&self, repo: &str, embeddings: &[(i64, Vec<f32>)]) -> Result<()> {
        for (node_id, embedding) in embeddings {
            self.set_embedding(repo, *node_id, embedding)?;
        }
        Ok(())
    }

    /// Batched `snapshot_node_version`. `repo` is accepted for symmetry with
    /// every other batch method and so a real override can scope its
    /// `UPDATE ... WHERE repo = $n` clause -- `snapshot_node_version` itself
    /// takes no `repo` (see its own doc comment), so the default loop simply
    /// ignores this parameter when delegating.
    fn snapshot_node_versions_batch(&self, repo: &str, versions: &[(i64, Option<&str>, Option<i64>, Option<i64>)]) -> Result<()> {
        let _ = repo;
        for &(node_id, content, start_line, end_line) in versions {
            self.snapshot_node_version(node_id, content, start_line, end_line)?;
        }
        Ok(())
    }

    /// Batched `edges_from` -- one lookup per `src_id`, merged into a map
    /// keyed by `src_id` so a caller doesn't need to remember which input
    /// order produced which output (unlike `upsert_nodes_batch`'s
    /// order-preserving contract, order doesn't matter here since every
    /// result is already tagged with its own `src_id`).
    fn edges_from_batch(&self, repo: &str, src_ids: &[i64]) -> Result<HashMap<i64, Vec<Edge>>> {
        let mut out = HashMap::new();
        for &src_id in src_ids {
            out.insert(src_id, self.edges_from(repo, src_id)?);
        }
        Ok(out)
    }

    /// Batched `reinforce_edge` -- same `bump_confirmed_at` contract as the
    /// single-edge method (see its doc comment), applied uniformly across
    /// every id in one call (`persist()`'s automatic every-scan rematch
    /// never mixes `true`/`false` within the same batch).
    fn reinforce_edges_batch(&self, repo: &str, edge_ids: &[i64], bump_confirmed_at: bool) -> Result<()> {
        for &edge_id in edge_ids {
            self.reinforce_edge(repo, edge_id, bump_confirmed_at)?;
        }
        Ok(())
    }

    /// Batched `delete_edge`.
    fn delete_edges_batch(&self, repo: &str, edge_ids: &[i64]) -> Result<()> {
        for &edge_id in edge_ids {
            self.delete_edge(repo, edge_id)?;
        }
        Ok(())
    }

    /// How many nodes of `kinds` in `repo` match `query` lexically: a
    /// keyword's document frequency, for recall's rarity weighting. Both
    /// stores override this with one counting query.
    fn count_lexical(&self, repo: &str, query: &str, kinds: &[NodeKind]) -> Result<usize> {
        let mut n = 0;
        for &kind in kinds {
            n += self.search_lexical(repo, query, 10_000, Some(kind))?.len();
        }
        Ok(n)
    }

    /// How many nodes of `kinds` `repo` has.
    fn count_nodes(&self, repo: &str, kinds: &[NodeKind]) -> Result<usize> {
        let mut n = 0;
        for &kind in kinds {
            n += self.nodes_by_kind(repo, kind)?.len();
        }
        Ok(n)
    }

    /// Batched `get_embedding`: the vectors of whichever `ids` have one.
    /// `SimilarTo` edges keep no score, so recall's hop and the similarity
    /// prune read their cosines from these; Postgres answers in one query.
    fn get_embeddings(&self, repo: &str, ids: &[i64]) -> Result<HashMap<i64, Vec<f32>>> {
        let mut out = HashMap::new();
        for &id in ids {
            if let Some(vector) = self.get_embedding(repo, id)? {
                out.insert(id, vector);
            }
        }
        Ok(out)
    }
}

/// `(kind, path, name, container)` -- the natural-key identity portion not
/// already fixed by `repo` (`find_node`'s own first, always-scalar
/// parameter). Owned strings, since `find_nodes_batch`'s returned map
/// outlives the borrowed `&str` keys callers pass in.
pub type NaturalKey = (NodeKind, Option<String>, Option<String>, Option<String>);

/// Ranks every `kind` node (`Gotcha`/`Decision`) in `repo` by the sum of
/// `effective_weight` across its own outgoing `Affects` edges (a note is
/// the `src`, the symbols it affects are `dst`s — see `EdgeRelation::Affects`'s
/// doc comment), returning the top 5 node ids, highest first. A free
/// function built entirely out of `nodes_by_kind`/`edges_from` — like
/// `upsert_node`/`prune_stale_nodes` — so both `SqliteGraphStore` and
/// `PostgresGraphStore` call the exact same ranking logic from their
/// `refresh_repo_state` impl instead of each maintaining their own copy.
pub fn rank_notes_by_weight(store: &dyn GraphStore, repo: &str, kind: NodeKind) -> Result<Vec<i64>> {
    let nodes = store.nodes_by_kind(repo, kind)?;
    let mut scored: Vec<(i64, f64)> = Vec::with_capacity(nodes.len());
    for node in &nodes {
        scored.push((node.id, note_score(store, repo, node)?));
    }
    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    Ok(scored.into_iter().take(5).map(|(id, _)| id).collect())
}

/// A note's (Gotcha/Decision) overall relevance score: the sum of
/// `effective_weight` across its own outgoing `Affects` edges, damped by
/// `prominence_rank_multiplier` if it's been curated down. Shared by
/// `rank_notes_by_weight` (above) and `agentops-docgen`'s full-list
/// ordering, which previously each summed this independently -- one
/// implementation instead of two crates hand-kept in sync.
pub fn note_score(store: &dyn GraphStore, repo: &str, node: &Node) -> Result<f64> {
    let raw: f64 = store.edges_from(repo, node.id)?.iter().filter(|e| e.relation == EdgeRelation::Affects).map(|e| effective_weight(e.weight, age_days(&e.updated_at))).sum();
    Ok(raw * prominence_rank_multiplier(node.prominence))
}

/// Which direction(s) to follow edges in `bounded_neighborhood`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraversalDirection {
    Outgoing,
    Incoming,
    Both,
}

/// Result of `bounded_neighborhood`: every visited node paired with its BFS
/// depth from the nearest seed (`0` for a seed itself), every edge between
/// two visited nodes that matched the relation/direction filter, and
/// whether `cap` was hit before the frontier was exhausted.
#[derive(Debug)]
pub struct BoundedNeighborhood {
    pub nodes: Vec<(Node, u32)>,
    pub edges: Vec<Edge>,
    pub truncated: bool,
}

/// The traversal parameters for `bounded_neighborhood`, grouped into one
/// struct rather than passed positionally -- with `store`/`repo` this would
/// otherwise be an 8-argument function, and several of these (`direction`,
/// `max_depth`, `cap`) are the same `bool`/`u32`/`usize` shape, exactly the
/// kind of call site that's easy to transpose by accident with plain
/// positional args.
pub struct NeighborhoodQuery<'a> {
    pub seed_ids: &'a [i64],
    pub relations: &'a [EdgeRelation],
    pub direction: TraversalDirection,
    pub max_depth: u32,
    /// Empty = no filter.
    pub kind_filter: &'a [NodeKind],
    pub cap: usize,
}

/// BFS out from one or more seed nodes, following only `query.relations` in
/// `query.direction`, capped at `query.cap` total nodes (seeds included)
/// and `query.max_depth` hops. Extracted from
/// `agentops-api::subgraph::build_subgraph`'s original single-seed BFS so
/// there is exactly one bounded-traversal implementation shared by that
/// endpoint and `agentops-retrieval`'s Personalized PageRank (Initiative 0
/// of the CLS-inspired retrieval plan) — a second, separate
/// frontier-expansion loop in `agentops-retrieval` would duplicate real,
/// already-tested logic. Pays exactly one `edges_from`/`edges_to` call per
/// visited node regardless of caller — the same cost discipline
/// `build_subgraph`'s own `NODE_CAP` was already built to enforce against
/// `PostgresGraphStore`'s per-node blocking round trip, now shared instead
/// of being at risk of a second, uncapped caller reintroducing it.
///
/// `query.kind_filter` (empty = no filter) excludes a node *and* any edge
/// touching it from the result, and — like `build_subgraph`'s original
/// behavior — a filtered-out node is never expanded from either, since it
/// never enters `next_frontier`.
pub fn bounded_neighborhood(store: &dyn GraphStore, repo: &str, query: NeighborhoodQuery) -> Result<BoundedNeighborhood> {
    let NeighborhoodQuery { seed_ids, relations, direction, max_depth, kind_filter, cap } = query;
    use std::collections::HashSet;

    let mut visited_node_ids: HashSet<i64> = HashSet::new();
    let mut visited_edge_ids: HashSet<i64> = HashSet::new();
    let mut nodes_out: Vec<(Node, u32)> = Vec::new();
    let mut edges_out: Vec<Edge> = Vec::new();
    let mut frontier: Vec<i64> = Vec::new();
    let mut truncated = false;

    for &seed_id in seed_ids {
        if visited_node_ids.contains(&seed_id) {
            continue;
        }
        let Some(seed) = store.get_node(repo, seed_id)? else { continue };
        visited_node_ids.insert(seed_id);
        nodes_out.push((seed, 0));
        frontier.push(seed_id);
    }

    for hop in 1..=max_depth {
        if frontier.is_empty() || nodes_out.len() >= cap {
            break;
        }
        let mut next_frontier: Vec<i64> = Vec::new();

        for node_id in &frontier {
            let mut candidates: Vec<(Edge, i64)> = Vec::new();
            match direction {
                TraversalDirection::Outgoing => candidates.extend(store.edges_from(repo, *node_id)?.into_iter().map(|e| { let dst = e.dst_id; (e, dst) })),
                TraversalDirection::Incoming => candidates.extend(store.edges_to(repo, *node_id)?.into_iter().map(|e| { let src = e.src_id; (e, src) })),
                TraversalDirection::Both => {
                    candidates.extend(store.edges_from(repo, *node_id)?.into_iter().map(|e| { let dst = e.dst_id; (e, dst) }));
                    candidates.extend(store.edges_to(repo, *node_id)?.into_iter().map(|e| { let src = e.src_id; (e, src) }));
                }
            }

            for (edge, other_id) in candidates {
                if !relations.contains(&edge.relation) {
                    continue;
                }
                let Some(other) = store.get_node(repo, other_id)? else { continue };
                if !kind_filter.is_empty() && !kind_filter.contains(&other.kind) {
                    continue;
                }

                let is_new_node = !visited_node_ids.contains(&other_id);
                if is_new_node {
                    if nodes_out.len() >= cap {
                        truncated = true;
                        continue;
                    }
                    visited_node_ids.insert(other_id);
                    nodes_out.push((other, hop));
                    next_frontier.push(other_id);
                }
                if visited_edge_ids.insert(edge.id) {
                    edges_out.push(edge);
                }
            }
        }

        frontier = next_frontier;
    }

    Ok(BoundedNeighborhood { nodes: nodes_out, edges: edges_out, truncated })
}

/// Natural-key upsert: finds an existing node by `(repo, kind, path, name,
/// container)` and updates it in place (id-preserving) if found, else
/// inserts a new one. A free function rather than a trait method, since
/// it's built entirely out of `find_node`/`add_node`/`update_node` — no
/// adapter needs to reimplement it.
pub fn upsert_node(store: &dyn GraphStore, node: NewNode) -> Result<i64> {
    match store.find_node(&node.repo, node.kind, node.path.as_deref(), node.name.as_deref(), node.container.as_deref())? {
        Some(existing) => {
            store.update_node(&node.repo, existing.id, node.start_line, node.end_line, node.content.clone())?;
            Ok(existing.id)
        }
        None => store.add_node(node),
    }
}

/// Deletes every node of `kind` in `repo` not in `keep_ids`, returning the
/// pruned nodes (so a caller like `scan_and_persist` can turn them into
/// `Removed` scan-history entries). Repo-scoped by construction now that
/// `nodes_by_kind` itself is — `main`'s equivalent had to filter by repo in
/// application code after an unscoped query, with a dedicated regression
/// test just to guard that convention.
pub fn prune_stale_nodes(store: &dyn GraphStore, repo: &str, kind: NodeKind, keep_ids: &[i64]) -> Result<Vec<Node>> {
    let existing = store.nodes_by_kind(repo, kind)?;
    let stale: Vec<Node> = existing.into_iter().filter(|n| !keep_ids.contains(&n.id)).collect();
    if !stale.is_empty() {
        let ids: Vec<i64> = stale.iter().map(|n| n.id).collect();
        store.delete_nodes(repo, &ids)?;
    }
    Ok(stale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_memory_class_follows_its_recall_rule() {
        for class in [MemoryClass::Durable, MemoryClass::Progress, MemoryClass::Experimental, MemoryClass::Temporal] {
            assert_eq!(MemoryClass::from_db_str(class.as_db_str()), class);
        }
        assert_eq!(MemoryClass::from_db_str("status"), MemoryClass::Progress, "the first name still reads");
        assert_eq!(MemoryClass::from_db_str("whatever"), MemoryClass::Durable);
        let today = "2026-10-21";
        assert!(MemoryClass::Durable.recallable_at(today, None));
        assert!(MemoryClass::Experimental.recallable_at(today, None));
        assert!(!MemoryClass::Progress.recallable_at(today, None), "progress never reaches recall");
        assert!(MemoryClass::Temporal.recallable_at(today, None));
        assert!(MemoryClass::Temporal.recallable_at(today, Some("2026-10-22")));
        assert!(!MemoryClass::Temporal.recallable_at(today, Some(today)), "superseded today is gone today");
        assert!(!MemoryClass::Temporal.recallable_at(today, Some("2026-09-01")));
    }

    #[test]
    fn civil_date_counts_days_from_the_epoch() {
        assert_eq!(civil_date(0), "1970-01-01");
        assert_eq!(civil_date(11_016), "2000-02-29");
        assert_eq!(civil_date(20_747), "2026-10-21");
        assert_eq!(utc_today().len(), 10);
    }

    #[test]
    fn node_kind_parse_accepts_every_kind_and_rejects_unknown_ones() {
        for kind in [NodeKind::Symbol, NodeKind::File, NodeKind::Gotcha, NodeKind::Decision, NodeKind::Definition, NodeKind::Note, NodeKind::DocSection, NodeKind::ToolOutput] {
            assert_eq!(NodeKind::parse(kind.as_db_str()), Some(kind));
            assert_eq!(NodeKind::parse(&kind.as_db_str().to_uppercase()), Some(kind));
        }
        assert_eq!(NodeKind::parse("nonsense"), None);
    }

    #[test]
    fn edge_relation_db_str_round_trips_for_every_variant() {
        // `from_db_str` has a catch-all `_ => DependsOn` fallback (for
        // forward-compat with unknown future strings) -- a missing arm for
        // a real variant would silently mislabel it as DependsOn instead of
        // failing loudly, so this test exists specifically to catch that
        // one-line omission class of bug.
        for relation in [EdgeRelation::DependsOn, EdgeRelation::Documents, EdgeRelation::Affects, EdgeRelation::References, EdgeRelation::Covers] {
            assert_eq!(EdgeRelation::from_db_str(relation.as_db_str()), relation);
        }
    }

    /// `NodeKind::from_db_str` has the identical catch-all-fallback shape as
    /// `EdgeRelation::from_db_str` above (`_ => Symbol`) but, until this
    /// test, had no equivalent round-trip guard -- a pre-existing gap
    /// (audit finding E, CLS-inspired retrieval plan), not one introduced
    /// by adding `DocSection`.
    #[test]
    fn node_kind_db_str_round_trips_for_every_variant() {
        for kind in [NodeKind::Symbol, NodeKind::File, NodeKind::Gotcha, NodeKind::Decision, NodeKind::Definition, NodeKind::Note, NodeKind::DocSection, NodeKind::ToolOutput] {
            assert_eq!(NodeKind::from_db_str(kind.as_db_str()), kind);
        }
    }

    #[test]
    fn effective_weight_at_zero_age_equals_the_raw_weight() {
        assert_eq!(effective_weight(3.0, 0.0), 3.0);
    }

    #[test]
    fn effective_weight_halves_at_exactly_one_half_life() {
        let decayed = effective_weight(4.0, AFFECTS_EDGE_HALF_LIFE_DAYS);
        assert!((decayed - 2.0).abs() < 1e-9, "expected ~2.0, got {decayed}");
    }

    #[test]
    fn effective_edge_weight_uses_the_references_half_life_for_references_edges() {
        // At Affects' 30-day half-life, weight 4.0 would already be halved
        // to 2.0 (see the test above) -- References' longer 90-day
        // half-life must decay far less over the same age.
        let edge = Edge { id: 1, repo: "demo".into(), src_id: 1, dst_id: 2, relation: EdgeRelation::References, weight: 4.0, updated_at: String::new() };
        let decayed = effective_weight_with_half_life(edge.weight, AFFECTS_EDGE_HALF_LIFE_DAYS, REFERENCES_EDGE_HALF_LIFE_DAYS);
        assert!(decayed > 2.0, "References' longer half-life must decay less than Affects' over the same age, got {decayed}");
    }

    #[test]
    fn effective_edge_weight_matches_effective_weight_for_an_affects_edge() {
        let edge = Edge { id: 1, repo: "demo".into(), src_id: 1, dst_id: 2, relation: EdgeRelation::Affects, weight: 3.0, updated_at: format_unix_for_test(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()) };
        let via_dispatch = effective_edge_weight(&edge);
        let via_direct = effective_weight(edge.weight, age_days(&edge.updated_at));
        assert!((via_dispatch - via_direct).abs() < 1e-9, "an Affects edge must decay identically through either function: {via_dispatch} vs {via_direct}");
    }

    #[test]
    fn effective_weight_approaches_zero_for_very_old_edges() {
        let decayed = effective_weight(5.0, AFFECTS_EDGE_HALF_LIFE_DAYS * 20.0);
        assert!(decayed < 0.001, "expected near-zero, got {decayed}");
    }

    #[test]
    fn age_days_of_now_is_approximately_zero() {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        // SQLite's CURRENT_TIMESTAMP shape: "YYYY-MM-DD HH:MM:SS" (UTC).
        let formatted = format_unix_for_test(now);
        assert!(age_days(&formatted) < 0.01, "expected ~0 days, got {}", age_days(&formatted));
    }

    #[test]
    fn age_days_tolerates_postgres_style_fractional_seconds_and_timezone_suffix() {
        // Postgres's `updated_at::text` cast produces this shape, unlike
        // SQLite's plain "YYYY-MM-DD HH:MM:SS" — both must parse the same.
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let formatted = format!("{}.123456+00", format_unix_for_test(now));
        assert!(age_days(&formatted) < 0.01, "expected ~0 days despite the suffix, got {}", age_days(&formatted));
    }

    #[test]
    fn age_days_of_unparseable_timestamp_is_treated_as_fully_decayed() {
        assert_eq!(age_days("not a timestamp"), f64::MAX);
    }

    fn test_symbol(store: &dyn GraphStore, repo: &str, name: &str) -> i64 {
        store
            .add_node(NewNode { kind: NodeKind::Symbol, repo: repo.into(), path: Some(format!("{name}.py")), name: Some(name.into()), container: None, start_line: Some(1), end_line: Some(2), content: Some(name.into()) })
            .unwrap()
    }

    /// The whole point of `upsert_nodes_batch`'s default body calling
    /// `self.find_node`/`self.add_node`/`self.update_node` directly (instead
    /// of the free function `upsert_node`, which needs `&dyn GraphStore`) is
    /// so this compiles and works through a boxed trait object, matching
    /// every real call site in this codebase (`scan.rs::persist` holds its
    /// store as `Box<dyn GraphStore>`, never a concrete generic).
    #[test]
    fn upsert_nodes_batch_is_callable_through_a_boxed_trait_object() {
        let store: Box<dyn GraphStore> = Box::new(SqliteGraphStore::open_in_memory().unwrap());
        let node = NewNode { kind: NodeKind::File, repo: "repo-a".into(), path: Some("a.py".into()), name: None, container: None, start_line: None, end_line: None, content: None };
        let ids = store.upsert_nodes_batch(&[node]).unwrap();
        assert_eq!(ids.len(), 1);
        assert!(store.get_node("repo-a", ids[0]).unwrap().is_some());
    }

    #[test]
    fn upsert_nodes_batch_inserts_new_then_updates_the_same_natural_key_in_place() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let first = NewNode { kind: NodeKind::File, repo: "repo-a".into(), path: Some("a.py".into()), name: None, container: None, start_line: None, end_line: None, content: Some("v1".into()) };
        let ids1 = store.upsert_nodes_batch(&[first]).unwrap();

        let second = NewNode { kind: NodeKind::File, repo: "repo-a".into(), path: Some("a.py".into()), name: None, container: None, start_line: None, end_line: None, content: Some("v2".into()) };
        let ids2 = store.upsert_nodes_batch(&[second]).unwrap();

        assert_eq!(ids1, ids2, "same natural key must preserve the node's id, not create a second row");
        let node = store.get_node("repo-a", ids2[0]).unwrap().unwrap();
        assert_eq!(node.content.as_deref(), Some("v2"), "the second upsert must have updated the existing row's content");
    }

    #[test]
    fn find_nodes_batch_returns_only_keys_that_actually_matched() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        store.add_node(NewNode { kind: NodeKind::File, repo: "repo-a".into(), path: Some("a.py".into()), name: None, container: None, start_line: None, end_line: None, content: None }).unwrap();

        let found = store.find_nodes_batch("repo-a", &[(NodeKind::File, Some("a.py"), None, None), (NodeKind::File, Some("missing.py"), None, None)]).unwrap();
        assert_eq!(found.len(), 1, "only the key that actually matched a node should appear in the result");
        assert!(found.contains_key(&(NodeKind::File, Some("a.py".to_string()), None, None)));
    }

    #[test]
    fn edges_from_batch_keys_results_by_their_own_src_id() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let a = test_symbol(&store, "repo-a", "a");
        let b = test_symbol(&store, "repo-a", "b");
        let c = test_symbol(&store, "repo-a", "c");
        store.add_edge("repo-a", a, b, EdgeRelation::DependsOn).unwrap();

        let result = store.edges_from_batch("repo-a", &[a, c]).unwrap();
        assert_eq!(result.get(&a).map(Vec::len), Some(1));
        assert_eq!(result.get(&c).map(Vec::len), Some(0), "a src_id with no edges must still appear, mapped to an empty Vec");
    }

    /// `bounded_neighborhood` accepts multiple seeds -- new behavior not
    /// exercised by `agentops-api::subgraph::build_subgraph`'s single-seed
    /// callers, since that's the whole reason it was extracted as a shared
    /// primitive for Personalized PageRank's multi-seed activation.
    #[test]
    fn bounded_neighborhood_starts_from_every_seed_in_disjoint_components() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let a = test_symbol(&store, "repo-a", "a");
        let b = test_symbol(&store, "repo-a", "b");
        let c = test_symbol(&store, "repo-a", "c");
        let d = test_symbol(&store, "repo-a", "d");
        store.add_edge("repo-a", a, b, EdgeRelation::DependsOn).unwrap();
        store.add_edge("repo-a", c, d, EdgeRelation::DependsOn).unwrap();

        let result = bounded_neighborhood(&store, "repo-a", NeighborhoodQuery { seed_ids: &[a, c], relations: &[EdgeRelation::DependsOn], direction: TraversalDirection::Outgoing, max_depth: 2, kind_filter: &[], cap: 150 }).unwrap();
        let ids: std::collections::HashSet<i64> = result.nodes.iter().map(|(n, _)| n.id).collect();
        assert_eq!(ids, std::collections::HashSet::from([a, b, c, d]), "both disjoint components must be reached, one per seed");
        assert!(!result.truncated);
    }

    #[test]
    fn bounded_neighborhood_deduplicates_a_seed_listed_twice() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let a = test_symbol(&store, "repo-a", "a");

        let result = bounded_neighborhood(&store, "repo-a", NeighborhoodQuery { seed_ids: &[a, a], relations: &[EdgeRelation::DependsOn], direction: TraversalDirection::Both, max_depth: 2, kind_filter: &[], cap: 150 }).unwrap();
        assert_eq!(result.nodes.len(), 1, "a duplicate seed id must not produce a duplicate node entry");
    }

    #[test]
    fn bounded_neighborhood_respects_cap_across_multiple_seeds() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let hub_a = test_symbol(&store, "repo-a", "hub_a");
        let hub_b = test_symbol(&store, "repo-a", "hub_b");
        for i in 0..10 {
            let leaf = test_symbol(&store, "repo-a", &format!("leaf_a{i}"));
            store.add_edge("repo-a", hub_a, leaf, EdgeRelation::DependsOn).unwrap();
        }
        for i in 0..10 {
            let leaf = test_symbol(&store, "repo-a", &format!("leaf_b{i}"));
            store.add_edge("repo-a", hub_b, leaf, EdgeRelation::DependsOn).unwrap();
        }

        let result = bounded_neighborhood(&store, "repo-a", NeighborhoodQuery { seed_ids: &[hub_a, hub_b], relations: &[EdgeRelation::DependsOn], direction: TraversalDirection::Outgoing, max_depth: 2, kind_filter: &[], cap: 5 }).unwrap();
        assert_eq!(result.nodes.len(), 5, "the shared cap must bound the total across every seed's expansion combined");
        assert!(result.truncated);
    }

    /// A tiny, dependency-free formatter for these tests only — mirrors
    /// what SQLite's own `CURRENT_TIMESTAMP` produces, without needing a
    /// date/time crate just to write the test.
    fn format_unix_for_test(unix_secs: u64) -> String {
        let days = (unix_secs / 86_400) as i64;
        let secs_of_day = unix_secs % 86_400;
        let (h, m, s) = (secs_of_day / 3600, (secs_of_day % 3600) / 60, secs_of_day % 60);

        // Inverse of `parse_unix_seconds`'s `days_from_civil` — civil date
        // from a day count since the epoch (also Howard Hinnant's algorithm).
        let z = days + 719_468;
        let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m_ = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = if m_ <= 2 { y + 1 } else { y };

        format!("{y:04}-{m_:02}-{d:02} {h:02}:{m:02}:{s:02}")
    }
}

/// `applies_to` as stored: a JSON array, or NULL for none or an empty list.
pub fn scope_to_db(hosts: Option<&[String]>) -> Option<String> {
    hosts.filter(|h| !h.is_empty()).map(|h| serde_json::to_string(h).expect("a list of strings serializes"))
}

/// `applies_to` as read back; a value that isn't a JSON list of strings
/// reads as none.
pub fn scope_from_db(raw: Option<String>) -> Option<Vec<String>> {
    raw.and_then(|r| serde_json::from_str::<Vec<String>>(&r).ok()).filter(|h| !h.is_empty())
}

/// `consolidation_proposals.source_ids` as stored: ids joined by commas.
pub fn ids_to_db(ids: &[i64]) -> String {
    ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
}

pub fn ids_from_db(raw: &str) -> Vec<i64> {
    raw.split(',').filter_map(|id| id.trim().parse().ok()).collect()
}
