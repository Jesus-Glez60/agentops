//! Consolidation proposals (milestone 4 item 4, ADR 0056): at session end,
//! an LLM proposes durable memories from what the session wrote. It merges
//! near-duplicates into one memory, and it distills the lesson out of
//! progress memories. A proposal is a needs-review memory tagged
//! `proposed-by:consolidation`, with its sources recorded and **not
//! applied**. Recall never shows it (`NeedsReview`). Only a person accepts
//! it; accepting supersedes its sources. A rejection is kept with a digest
//! of the sources' text, so the same unchanged sources aren't proposed
//! again. With no LLM key, nothing runs.

use std::collections::HashSet;
use std::path::Path;

use agentops_graph::similarity::{similar_memories, DUPLICATE_MIN_SCORE, MEMORY_KINDS};
use agentops_graph::{GraphStore, MemoryClass, Node, NodeProminence};
use agentops_llm::{ConsolidationPurpose, LlmConfig};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Lowest cosine at which two memories are merge candidates: the band where
/// milestone 3a found same-fact pairs (0.85-0.92). From
/// `DUPLICATE_MIN_SCORE` up, the importer already treats a pair as one.
pub const MERGE_MIN_SCORE: f32 = 0.85;
/// Proposals one session's end may write: few enough to review.
pub const MAX_PROPOSALS_PER_SESSION: usize = 3;
/// Input plus output tokens one run may spend, prompt-cache tokens not
/// included; checked before each call.
pub const RUN_TOKEN_CAP: u64 = 20_000;
/// The tag every proposal carries.
pub const PROPOSED_TAG: &str = "proposed-by:consolidation";
/// `written_by_agent` of a consolidation proposal (H1).
pub const CONSOLIDATION_AGENT: &str = "consolidation";
/// `event_kind` logging each run, its description the run's JSON.
pub const CONSOLIDATION_RUN: &str = "consolidation_run";
/// Nearest neighbours looked at per memory for merge pairs.
const MERGE_NEIGHBOURS: usize = 5;
/// Most progress memories one distill call reads, the newest.
const DISTILL_MAX_SOURCES: usize = 6;

/// Something a run may propose from. `id` is stable for the same sources:
/// `m<a>-<b>` for a merge pair, `d<id>-<id>...` for a distill set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub id: String,
    /// `merge` or `distill`.
    pub purpose: String,
    pub sources: Vec<i64>,
    /// A merge pair's cosine.
    #[serde(default)]
    pub cosine: Option<f32>,
}

impl Candidate {
    pub fn merge(a: i64, b: i64, cosine: f32) -> Self {
        let (a, b) = (a.min(b), a.max(b));
        Candidate { id: format!("m{a}-{b}"), purpose: "merge".into(), sources: vec![a, b], cosine: Some(cosine) }
    }

    pub fn distill(mut ids: Vec<i64>) -> Self {
        ids.sort();
        Candidate { id: format!("d{}", ids.iter().map(i64::to_string).collect::<Vec<_>>().join("-")), purpose: "distill".into(), sources: ids, cosine: None }
    }
}

impl Candidate {
    /// The candidate an id names (`m<a>-<b>`, `d<id>-...`), as
    /// `consolidate --generate` passes them back from the dry run.
    pub fn from_id(id: &str) -> Option<Candidate> {
        let ids = |rest: &str| rest.split('-').map(str::parse::<i64>).collect::<std::result::Result<Vec<_>, _>>().ok().filter(|v| !v.is_empty());
        if let Some(rest) = id.strip_prefix('m') {
            let v = ids(rest)?;
            return (v.len() == 2).then(|| Candidate { cosine: None, ..Candidate::merge(v[0], v[1], 0.0) });
        }
        id.strip_prefix('d').and_then(ids).map(Candidate::distill)
    }
}

/// What one run did, logged as a `consolidation_run` event.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RunLog {
    pub candidates: usize,
    /// The proposal node ids written.
    pub proposals: Vec<i64>,
    /// Candidates the model judged not worth a memory. Each is recorded
    /// with its sources' digest and not judged again while they're unchanged.
    pub not_worth: usize,
    /// Replies that couldn't be read (bad or truncated JSON). Nothing is
    /// recorded for them, so the candidate stays open.
    #[serde(default)]
    pub unreadable: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Prompt-cache tokens (an agent turn's own system prompt), logged but
    /// not counted against `RUN_TOKEN_CAP`.
    #[serde(default)]
    pub cache_tokens: u64,
    /// Estimated, from `agentops_llm::pricing`; `None` for an unpriced model.
    pub usd: Option<f64>,
    pub cap_reached: bool,
    /// The LLM call that stopped the run early (a rate limit, a provider
    /// error); what was written before it stays.
    #[serde(default)]
    pub error: Option<String>,
    pub provider: String,
    pub model: String,
}

/// A memory a merge may draw on: recallable now, not a proposal itself.
fn mergeable(node: &Node, today: &str) -> bool {
    MEMORY_KINDS.contains(&node.kind) && node.prominence.recallable() && node.memory_class != MemoryClass::Progress && node.memory_class.recallable_at(today, node.class_until.as_deref())
}

/// The near-duplicate pairs among `ids` and their neighbours: cosine in
/// [`MERGE_MIN_SCORE`, `DUPLICATE_MIN_SCORE`), both mergeable.
fn merge_pairs(store: &dyn GraphStore, repo: &str, ids: &[i64]) -> Result<Vec<Candidate>> {
    let today = agentops_graph::utc_today();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for &id in ids {
        let Some(node) = store.get_node(repo, id)?.filter(|n| mergeable(n, &today)) else { continue };
        let Some(embedding) = store.get_embedding(repo, node.id)? else { continue };
        for (other, cosine) in similar_memories(store, repo, &embedding, Some(node.id), MERGE_NEIGHBOURS)? {
            if (MERGE_MIN_SCORE..DUPLICATE_MIN_SCORE).contains(&cosine) && mergeable(&other, &today) {
                let c = Candidate::merge(node.id, other.id, cosine);
                if seen.insert(c.id.clone()) {
                    out.push(c);
                }
            }
        }
    }
    out.sort_by(|a, b| b.cosine.unwrap_or(0.0).total_cmp(&a.cosine.unwrap_or(0.0)).then(a.id.cmp(&b.id)));
    Ok(out)
}

/// A session's candidates: merges for the memories it wrote, and one
/// distill set of the progress memories it wrote or followed. Empty when it
/// wrote none and touched no progress memory.
pub fn session_candidates(store: &dyn GraphStore, repo: &str, session_id: &str) -> Result<Vec<Candidate>> {
    let events = store.session_events(repo, session_id)?;
    let written: Vec<i64> = {
        let mut ids: Vec<i64> = crate::work_recall::written_ids(&events).into_iter().collect();
        ids.sort();
        ids
    };
    let followed = events.iter().filter(|e| e.event_kind == crate::hooks::MEMORY_FOLLOWED).filter_map(|e| e.node_id);
    let mut progress = Vec::new();
    for id in written.iter().copied().chain(followed) {
        if !progress.contains(&id) && store.get_node(repo, id)?.is_some_and(|n| MEMORY_KINDS.contains(&n.kind) && n.memory_class == MemoryClass::Progress) {
            progress.push(id);
        }
    }
    let mut out = merge_pairs(store, repo, &written)?;
    if !progress.is_empty() {
        progress.sort_by(|a, b| b.cmp(a));
        progress.truncate(DISTILL_MAX_SOURCES);
        out.push(Candidate::distill(progress));
    }
    unblocked(store, repo, out)
}

/// Every merge pair in the repo, for `consolidate --all --dry-run`.
pub fn repo_candidates(store: &dyn GraphStore, repo: &str) -> Result<Vec<Candidate>> {
    let mut ids = Vec::new();
    for &kind in MEMORY_KINDS {
        ids.extend(store.nodes_by_kind(repo, kind)?.into_iter().map(|n| n.id));
    }
    ids.sort();
    let pairs = merge_pairs(store, repo, &ids)?;
    unblocked(store, repo, pairs)
}

/// `candidates` without those already waiting as a proposal, or rejected or
/// judged not worth while their sources read exactly as they do now.
pub fn unblocked(store: &dyn GraphStore, repo: &str, candidates: Vec<Candidate>) -> Result<Vec<Candidate>> {
    let proposals = store.proposals(repo)?;
    let not_worth = store.not_worth(repo)?;
    let mut out = Vec::new();
    for c in candidates {
        let same: Vec<_> = proposals.iter().filter(|p| sorted(&p.source_ids) == sorted(&c.sources)).collect();
        if same.iter().any(|p| p.state == "proposed") {
            continue;
        }
        let judged = not_worth.iter().find(|(id, _)| *id == c.id);
        if !same.is_empty() || judged.is_some() {
            let digest = sources_digest(store, repo, &c.sources)?;
            if same.iter().any(|p| p.state == "rejected" && p.sources_digest == digest) || judged.is_some_and(|(_, d)| *d == digest) {
                continue;
            }
        }
        out.push(c);
    }
    Ok(out)
}

fn sorted(ids: &[i64]) -> Vec<i64> {
    let mut ids = ids.to_vec();
    ids.sort();
    ids
}

/// SHA-256 of the sorted source ids with each one's title and body: equal
/// exactly when the sources read the same.
pub fn sources_digest(store: &dyn GraphStore, repo: &str, ids: &[i64]) -> Result<String> {
    let mut hasher = Sha256::new();
    for id in sorted(ids) {
        let node = store.get_node(repo, id)?;
        hasher.update(format!("{id}\u{1f}{}\u{1f}{}\u{1e}", node.as_ref().and_then(|n| n.name.as_deref()).unwrap_or(""), node.as_ref().and_then(|n| n.content.as_deref()).unwrap_or("")));
    }
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// One consolidation judgment, made however the caller makes it: the API
/// (`api_judge`), an agent CLI turn, or a reply a client already got.
/// Takes the operation, the prompt, the reply schema and the output-token
/// floor.
pub type Judge<'a> = dyn FnMut(&str, &str, &serde_json::Value, u32) -> Result<agentops_llm::LlmCallResult> + 'a;

/// The API judge: `propose_memory`'s call, with `config`'s key and model.
pub fn api_judge(config: &LlmConfig) -> impl FnMut(&str, &str, &serde_json::Value, u32) -> Result<agentops_llm::LlmCallResult> + '_ {
    move |operation, prompt, schema, max_tokens| {
        let config = LlmConfig { max_tokens: config.max_tokens.max(max_tokens), ..config.clone() };
        agentops_llm::call_json(&config, operation, prompt, schema.clone())
    }
}

/// The request for `c`: its operation, prompt, schema and output-token
/// floor. `None` when one of its sources is gone.
pub fn candidate_request(store: &dyn GraphStore, repo: &str, c: &Candidate) -> Result<Option<(&'static str, String, serde_json::Value, u32)>> {
    let mut sources = Vec::new();
    for &id in &c.sources {
        match store.get_node(repo, id)? {
            Some(n) => sources.push((n.kind, n.name.unwrap_or_default(), n.content.unwrap_or_default())),
            None => return Ok(None),
        }
    }
    let purpose = if c.purpose == "merge" { ConsolidationPurpose::Merge } else { ConsolidationPurpose::Distill };
    Ok(Some(agentops_llm::proposal_request(purpose, &sources)))
}

/// Proposes from `candidates` in order with the API, until `max` proposals
/// (when given) or `RUN_TOKEN_CAP` tokens; each proposal is written as a
/// needs-review memory with its sources recorded. Logs the run under
/// `session_id`.
pub fn generate(repo_path: &Path, notes_dir: Option<&Path>, store: &dyn GraphStore, repo: &str, config: &LlmConfig, candidates: &[Candidate], max: Option<usize>, session_id: &str) -> Result<RunLog> {
    generate_with(repo_path, notes_dir, store, repo, (config.provider.name(), &config.model), &mut api_judge(config), candidates, max, session_id)
}

/// `generate` with any judge. `label` (provider, model) names the run in
/// its log until a call says which answered.
#[allow(clippy::too_many_arguments)]
pub fn generate_with(repo_path: &Path, notes_dir: Option<&Path>, store: &dyn GraphStore, repo: &str, label: (&str, &str), judge: &mut Judge, candidates: &[Candidate], max: Option<usize>, session_id: &str) -> Result<RunLog> {
    let mut log = RunLog { candidates: candidates.len(), provider: label.0.to_string(), model: label.1.to_string(), ..Default::default() };
    let mut usd = 0.0;
    let mut priced = true;
    for c in candidates {
        if max.is_some_and(|m| log.proposals.len() >= m) {
            break;
        }
        if log.input_tokens + log.output_tokens >= RUN_TOKEN_CAP {
            log.cap_reached = true;
            break;
        }
        let Some((operation, prompt, schema, max_tokens)) = candidate_request(store, repo, c)? else {
            continue; // a source is gone
        };
        let call = match judge(operation, &prompt, &schema, max_tokens) {
            Ok(call) => call,
            Err(e) => {
                log.error = Some(format!("{e:#}"));
                break;
            }
        };
        (log.provider, log.model) = (call.provider.clone(), call.model.clone());
        log.input_tokens += call.input_tokens;
        log.output_tokens += call.output_tokens;
        log.cache_tokens += call.cache_tokens;
        match agentops_llm::pricing::cost_estimate_usd(&call.provider, &call.model, call.input_tokens as i64, call.output_tokens as i64, 0, 0) {
            Some(cost) => usd += cost,
            None => priced = false,
        }
        let proposed = match agentops_llm::parse_proposal(&call.text) {
            agentops_llm::ConsolidationVerdict::Worth(p) => p,
            agentops_llm::ConsolidationVerdict::NotWorth => {
                log.not_worth += 1;
                store.record_not_worth(repo, &c.id, &sources_digest(store, repo, &c.sources)?)?;
                continue;
            }
            agentops_llm::ConsolidationVerdict::Unreadable => {
                log.unreadable += 1;
                continue;
            }
        };
        match write_proposal(repo_path, notes_dir, store, repo, &proposed, &c.sources, session_id) {
            Ok(id) => log.proposals.push(id),
            Err(e) => {
                log.error = Some(format!("writing a proposal: {e:#}"));
                break;
            }
        }
    }
    log.usd = priced.then_some(usd);
    store.record_session_event(repo, session_id, "consolidate", &serde_json::to_string(&log)?, None, CONSOLIDATION_RUN)?;
    Ok(log)
}

/// What a client judges for a session's end when the model call runs on
/// its own machine (an agent CLI turn): the session's open candidates, at
/// most `MAX_PROPOSALS_PER_SESSION`, each with the exact request the server
/// would send and its sources' digest.
pub fn session_requests(store: &dyn GraphStore, repo: &str, session_id: &str) -> Result<Vec<serde_json::Value>> {
    let mut out = Vec::new();
    for c in session_candidates(store, repo, session_id)? {
        if out.len() >= MAX_PROPOSALS_PER_SESSION {
            break;
        }
        let Some((operation, prompt, schema, max_tokens)) = candidate_request(store, repo, &c)? else { continue };
        out.push(serde_json::json!({ "candidate_id": c.id, "digest": sources_digest(store, repo, &c.sources)?, "operation": operation, "prompt": prompt, "schema": schema, "max_tokens": max_tokens }));
    }
    Ok(out)
}

/// One reply a client got for a `session_requests` item.
#[derive(Debug, Clone, Deserialize)]
pub struct ClientVerdict {
    pub candidate_id: String,
    pub digest: String,
    pub reply: String,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_tokens: u64,
}

/// Applies replies a client got: only for the session's own open
/// candidates (anything else is `rejected`), and only while their sources
/// read as they did when asked (else `stale`, left open). The server builds
/// each prompt again and takes the reply only for that prompt, so a reply
/// is judged exactly as an API reply would be. The provider is recorded as
/// the client's claim.
#[allow(clippy::too_many_arguments)]
pub fn apply_client_verdicts(repo_path: &Path, notes_dir: Option<&Path>, store: &dyn GraphStore, repo: &str, session_id: &str, provider: &str, model: &str, verdicts: &[ClientVerdict]) -> Result<serde_json::Value> {
    let open = session_candidates(store, repo, session_id)?;
    let (mut rejected, mut stale) = (Vec::new(), Vec::new());
    let mut accepted = Vec::new();
    let mut replies = std::collections::HashMap::new();
    for v in verdicts {
        let Some(c) = open.iter().find(|c| c.id == v.candidate_id) else {
            rejected.push(v.candidate_id.clone());
            continue;
        };
        if sources_digest(store, repo, &c.sources)? != v.digest {
            stale.push(v.candidate_id.clone());
            continue;
        }
        let Some((_, prompt, _, _)) = candidate_request(store, repo, c)? else {
            stale.push(v.candidate_id.clone());
            continue;
        };
        replies.insert(prompt, v.clone());
        accepted.push(c.clone());
    }
    if accepted.is_empty() {
        return Ok(serde_json::json!({ "ran": false, "reason": "no reply for an open candidate of this session", "rejected": rejected, "stale": stale }));
    }
    let claimed = format!("{provider} (client)");
    let mut judge = |_: &str, prompt: &str, _: &serde_json::Value, _: u32| -> Result<agentops_llm::LlmCallResult> {
        let v = replies.get(prompt).context("no client reply for this request")?;
        Ok(agentops_llm::LlmCallResult { text: v.reply.clone(), input_tokens: v.input_tokens, output_tokens: v.output_tokens, cache_tokens: v.cache_tokens, provider: claimed.clone(), model: model.to_string(), latency_ms: 0 })
    };
    let log = generate_with(repo_path, notes_dir, store, repo, (&claimed, model), &mut judge, &accepted, Some(MAX_PROPOSALS_PER_SESSION), session_id)?;
    Ok(serde_json::json!({ "ran": true, "log": log, "rejected": rejected, "stale": stale }))
}

/// Writes one proposal: a note at `NeedsReview`, durable, tagged, with a
/// curation reason naming its sources, its `consolidation_proposals` row,
/// and consolidation as its writer, in the session whose end triggered it.
fn write_proposal(repo_path: &Path, notes_dir: Option<&Path>, store: &dyn GraphStore, repo: &str, proposed: &agentops_llm::ProposedMemory, sources: &[i64], session_id: &str) -> Result<i64> {
    let note_type = match proposed.kind.as_str() {
        "gotcha" => agentops_notes::NoteType::Gotcha,
        "decision" => agentops_notes::NoteType::Decision,
        _ => agentops_notes::NoteType::Knowledge,
    };
    // A merge often reuses a source's title. `add_note` writes the file
    // `<slug>.md` and upserts on (kind, file, title): with the same title it
    // overwrote source 54087 (2026-10-24), and a title differing only in
    // punctuation shares the slug and overwrites the source's file (gotcha
    // 387589). So the title must give a slug no memory, of any kind, and no
    // note file already has, checked before anything is written.
    let notes = agentops_notes::resolve_notes_path(repo_path, notes_dir);
    let mut taken = HashSet::new();
    for &kind in MEMORY_KINDS {
        taken.extend(store.nodes_by_kind(repo, kind)?.into_iter().filter_map(|n| n.name.map(|t| crate::notes::slug(&t))));
    }
    let free = |title: &str| {
        let slug = crate::notes::slug(title);
        !taken.contains(&slug) && !notes.join(format!("{slug}.md")).exists()
    };
    let mut title = proposed.title.clone();
    let mut n = 1;
    while !free(&title) {
        title = if n == 1 { format!("{} (consolidated)", proposed.title) } else { format!("{} (consolidated {n})", proposed.title) };
        n += 1;
    }
    // `Write`, not `WriteUnlessDuplicate`: a merge is close to its own
    // sources by design.
    let written = crate::notes::add_note_with(repo_path, &title, &proposed.body, Some(note_type), &[PROPOSED_TAG.to_string()], notes_dir, true, crate::notes::AddMode::Write)?;
    anyhow::ensure!(!written.already_exists, "the proposal landed on existing node {:?}; nothing recorded", written.node_id);
    let id = written.node_id.context("the proposal was written but has no node id")?;
    anyhow::ensure!(!sources.contains(&id), "the proposal landed on its own source {id}");
    let ids = sources.iter().map(i64::to_string).collect::<Vec<_>>().join(", ");
    store.set_curation(repo, id, NodeProminence::NeedsReview, Some(&format!("proposed by consolidation from {ids}")))?;
    store.set_memory_class(repo, id, MemoryClass::Durable, None)?;
    store.set_provenance(repo, id, &agentops_graph::Provenance { agent: Some(CONSOLIDATION_AGENT.to_string()), session: Some(session_id.to_string()), origin: Some(agentops_graph::Origin::Consolidation) })?;
    store.record_proposal(repo, id, &sorted(sources), &sources_digest(store, repo, sources)?)?;
    Ok(id)
}

/// The session-end run: nothing when the session has no open candidate
/// (see `unblocked`), or when there is no LLM key; else at most
/// `MAX_PROPOSALS_PER_SESSION` proposals. Never an error for either.
pub fn run_for_session(repo_path: &Path, notes_dir: Option<&Path>, store: &dyn GraphStore, repo: &str, session_id: &str, config: Option<&LlmConfig>) -> Result<serde_json::Value> {
    match config {
        Some(config) => run_for_session_with(repo_path, notes_dir, store, repo, session_id, Some(((config.provider.name(), &config.model), &mut api_judge(config))), "no LLM key (Anthropic or Groq)"),
        None => run_for_session_with(repo_path, notes_dir, store, repo, session_id, None, "no LLM key (Anthropic or Groq)"),
    }
}

/// `run_for_session` with any judge; `None`, with `missing` saying why.
pub fn run_for_session_with(repo_path: &Path, notes_dir: Option<&Path>, store: &dyn GraphStore, repo: &str, session_id: &str, judge: Option<((&str, &str), &mut Judge)>, missing: &str) -> Result<serde_json::Value> {
    let candidates = session_candidates(store, repo, session_id)?;
    if candidates.is_empty() {
        return Ok(serde_json::json!({ "ran": false, "reason": "no open candidate: the session wrote no memory and touched no progress memory, or each candidate is waiting, rejected or judged not worth and unchanged" }));
    }
    let Some((label, judge)) = judge else {
        return Ok(serde_json::json!({ "ran": false, "reason": missing, "candidates": candidates.len() }));
    };
    let log = generate_with(repo_path, notes_dir, store, repo, label, judge, &candidates, Some(MAX_PROPOSALS_PER_SESSION), session_id)?;
    Ok(serde_json::json!({ "ran": true, "log": log }))
}

/// A waiting proposal, or an error naming why it can't be decided.
fn waiting(store: &dyn GraphStore, repo: &str, proposal_id: i64) -> Result<agentops_graph::ConsolidationProposal> {
    let row = store.proposals(repo)?.into_iter().find(|p| p.proposal_id == proposal_id).with_context(|| format!("{proposal_id} isn't a consolidation proposal"))?;
    anyhow::ensure!(row.state == "proposed", "proposal {proposal_id} was already {}", row.state);
    Ok(row)
}

/// Accepts a proposal (a person's decision, never automatic): it becomes a
/// full, durable memory, and its sources are superseded (temporal, ending
/// today, as `add_note`'s `supersedes`), so recall stops showing them. If a
/// source was pinned, the pin moves to the proposal: pins ignore the class,
/// so the source would otherwise stay injected on every prompt beside its
/// replacement (gotcha 387532), and a rule that must always hold stays
/// always present. Everything is checked before anything changes, so a
/// refused accept can be retried.
pub fn accept(repo_path: &Path, store: &dyn GraphStore, repo: &str, proposal_id: i64) -> Result<()> {
    let row = waiting(store, repo, proposal_id)?;
    anyhow::ensure!(!row.source_ids.contains(&proposal_id), "proposal {proposal_id} is one of its own sources (written over it); reject it to clear the row, then restore the memory");
    let node = store.get_node(repo, proposal_id)?.with_context(|| format!("proposal {proposal_id}'s memory is gone"))?;
    let mut pinned = Vec::new();
    for &source in &row.source_ids {
        let n = store.get_node(repo, source)?.with_context(|| format!("proposal {proposal_id}'s source {source} is gone; reject the proposal"))?;
        if n.prominence == NodeProminence::Pinned {
            pinned.push(source);
        }
    }
    store.set_curation(repo, proposal_id, if pinned.is_empty() { NodeProminence::Full } else { NodeProminence::Pinned }, None)?;
    crate::notes::apply_memory_class(repo_path, proposal_id, node.name.as_deref().unwrap_or(""), Some((MemoryClass::Durable, None)), &row.source_ids)?;
    for source in pinned {
        store.set_curation(repo, source, NodeProminence::Full, None)?;
    }
    store.set_proposal_state(repo, proposal_id, "accepted")
}

/// Rejects a proposal: its memory and note file are deleted, and the
/// rejection is kept with its sources' digest.
pub fn reject(repo_path: &Path, notes_dir: Option<&Path>, store: &dyn GraphStore, repo: &str, proposal_id: i64) -> Result<()> {
    let row = waiting(store, repo, proposal_id)?;
    // A row naming one of its own sources was written over that memory
    // (see `write_proposal`): the memory stays, only the row is closed.
    if row.source_ids.contains(&proposal_id) {
        return store.set_proposal_state(repo, proposal_id, "rejected");
    }
    if let Some(node) = store.get_node(repo, proposal_id)? {
        // The file goes too, or the next ingest would bring the node back.
        if let Some(rel) = node.path.as_deref().and_then(|p| p.strip_prefix("vault:")) {
            let file = agentops_notes::resolve_notes_path(repo_path, notes_dir).join(rel);
            if file.exists() {
                std::fs::remove_file(&file).with_context(|| format!("removing {}", file.display()))?;
            }
        }
        store.delete_nodes(repo, &[proposal_id])?;
    }
    store.set_proposal_state(repo, proposal_id, "rejected")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{Read, Write};

    /// An Anthropic stand-in answering one request per reply, in order,
    /// each with `usage` tokens; returns its base URL.
    pub(crate) fn mock_llm(replies: Vec<(&'static str, u64, u64)>) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for (text, input, output) in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = vec![0u8; 1 << 20];
                let mut got = String::new();
                loop {
                    let n = stream.read(&mut buf).unwrap();
                    got.push_str(&String::from_utf8_lossy(&buf[..n]));
                    let Some((head, body)) = got.split_once("\r\n\r\n") else { continue };
                    let len = head.lines().find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap())).unwrap_or(0);
                    if n == 0 || body.len() >= len {
                        break;
                    }
                }
                let body = serde_json::json!({ "content": [{ "type": "text", "text": text }], "usage": { "input_tokens": input, "output_tokens": output } }).to_string();
                write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });
        url
    }

    pub(crate) fn config(url: &str) -> LlmConfig {
        LlmConfig { api_key: "k".into(), model: "claude-sonnet-5".into(), api_url: format!("{url}/v1/messages"), ..Default::default() }
    }

    /// A 384-dim unit vector at `cosine` to the first axis.
    fn at(cosine: f32) -> Vec<f32> {
        let mut v = vec![0.0; agentops_embeddings::EMBEDDING_DIM];
        (v[0], v[1]) = (cosine, (1.0 - cosine * cosine).sqrt());
        v
    }

    struct Repo {
        dir: tempfile::TempDir,
        store: Box<dyn GraphStore>,
        repo: String,
    }

    impl Repo {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store = crate::store::open_store(dir.path()).unwrap();
            let repo = crate::scan::repo_name(dir.path());
            Repo { dir, store, repo }
        }
        fn memory(&self, title: &str, body: &str, vector: Vec<f32>) -> i64 {
            let id = crate::notes::add_note_with(self.dir.path(), title, body, Some(agentops_notes::NoteType::Gotcha), &[], None, false, crate::notes::AddMode::Write).unwrap().node_id.unwrap();
            self.store.set_embedding(&self.repo, id, &vector).unwrap();
            id
        }
        fn wrote(&self, session: &str, ids: &[i64]) {
            let ids = ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
            self.store.record_session_event(&self.repo, session, "mcp__agentops__add_note", &format!("ids {ids}"), None, crate::hooks::MEMORY_WRITTEN).unwrap();
        }
        fn node(&self, id: i64) -> Option<Node> {
            self.store.get_node(&self.repo, id).unwrap()
        }
    }

    /// Stored rejections and not-worth verdicts compare against this digest,
    /// so its framing is pinned: a change here re-judges every stored one.
    #[test]
    fn the_sources_digest_framing_is_pinned() {
        let r = Repo::new();
        let (a, b) = (r.memory("Pool A", "Body A.", at(1.0)), r.memory("Pool B", "Body B.", at(0.9)));
        let framed: String = [a.min(b), a.max(b)].iter().map(|&id| { let n = r.node(id).unwrap(); format!("{id}\u{1f}{}\u{1f}{}\u{1e}", n.name.unwrap_or_default(), n.content.unwrap_or_default()) }).collect();
        assert_eq!(sources_digest(r.store.as_ref(), &r.repo, &[b, a]).unwrap(), agentops_security::api_key::sha256_hex(framed.as_bytes()));
    }

    /// A handed-off session's end still consolidates (H4): `agentops
    /// consolidate --session`, which the session-end hook spawns, and the
    /// consolidate route both call `run_for_session`, which the one-writer
    /// refusal never gates.
    #[test]
    fn a_handed_off_session_still_gets_its_needs_review_proposal_at_session_end() {
        let r = Repo::new();
        let a = r.memory("Pool exhaustion under load", "The connection pool runs out at 50 clients.", at(1.0));
        let b = r.memory("Connection pool runs out", "At 50 clients the pool is exhausted.", at(0.88));
        r.wrote("s", &[b]);
        r.store.record_session_event(&r.repo, "s", "UserPromptSubmit", "fix the pool", None, "user_intent").unwrap();
        crate::handoff::hand_off(r.store.as_ref(), &r.repo, "s", "claude-code", "codex", None, None).unwrap();
        assert!(crate::handoff::refusal(r.store.as_ref(), &r.repo, "s", crate::handoff::Layer::Hook).unwrap().is_some(), "the session is handed off");

        let url = mock_llm(vec![(MERGED, 900, 100)]);
        let reply = run_for_session(r.dir.path(), None, r.store.as_ref(), &r.repo, "s", Some(&config(&url))).unwrap();
        let proposals = r.store.proposals(&r.repo).unwrap();
        assert_eq!(proposals.len(), 1, "{reply}");
        assert_eq!(r.node(proposals[0].proposal_id).unwrap().prominence, NodeProminence::NeedsReview);
        assert_eq!(proposals[0].source_ids, { let mut v = vec![a, b]; v.sort(); v });
    }

    const MERGED: &str = r#"{"worth": true, "kind": "gotcha", "title": "The pool runs out under load", "body": "Both say the same."}"#;
    const NOT_WORTH: &str = r#"{"worth": false}"#;

    #[test]
    fn a_session_end_proposes_from_what_it_wrote_and_applies_nothing() {
        let r = Repo::new();
        let a = r.memory("Pool exhaustion under load", "The connection pool runs out at 50 clients.", at(1.0));
        let b = r.memory("Connection pool runs out", "At 50 clients the pool is exhausted.", at(0.88));
        let far = r.memory("Unrelated", "Nothing alike.", at(0.2));
        let progress = r.memory("Pool fix shipped", "Shipped the pool fix.", at(0.1));
        r.store.set_memory_class(&r.repo, progress, MemoryClass::Progress, None).unwrap();
        r.wrote("s", &[b, progress]);

        let candidates = session_candidates(r.store.as_ref(), &r.repo, "s").unwrap();
        assert_eq!(candidates.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), vec![format!("m{a}-{b}"), format!("d{progress}")], "the near-duplicate pair and the progress set; {far} is too far");

        let url = mock_llm(vec![(MERGED, 900, 100), (NOT_WORTH, 500, 10)]);
        let log = generate(r.dir.path(), None, r.store.as_ref(), &r.repo, &config(&url), &candidates, Some(MAX_PROPOSALS_PER_SESSION), "s").unwrap();
        assert_eq!((log.proposals.len(), log.not_worth, log.input_tokens, log.output_tokens, log.cap_reached), (1, 1, 1400, 110, false));
        let proposal = r.node(log.proposals[0]).unwrap();
        assert_eq!((proposal.prominence, proposal.memory_class), (NodeProminence::NeedsReview, MemoryClass::Durable));
        assert_eq!(proposal.curation_reason.as_deref(), Some(format!("proposed by consolidation from {a}, {b}").as_str()));
        assert_eq!(proposal.provenance, agentops_graph::Provenance { agent: Some(CONSOLIDATION_AGENT.into()), session: Some("s".into()), origin: Some(agentops_graph::Origin::Consolidation) });
        assert!(proposal.content.unwrap_or_default().contains(PROPOSED_TAG));
        for source in [a, b] {
            let n = r.node(source).unwrap();
            assert_eq!((n.prominence, n.memory_class), (NodeProminence::Full, MemoryClass::Durable), "sources are recorded, not applied");
        }
        assert_eq!(r.store.proposals(&r.repo).unwrap()[0].source_ids, vec![a, b]);
        let runs: Vec<_> = r.store.session_events(&r.repo, "s").unwrap().into_iter().filter(|e| e.event_kind == CONSOLIDATION_RUN).collect();
        assert_eq!(serde_json::from_str::<RunLog>(&runs[0].description).unwrap(), log);
        assert!(log.usd.is_some(), "priced");

        // A waiting proposal's sources aren't proposed twice, and the
        // not-worth set isn't judged again: the next end calls nothing.
        let again = session_candidates(r.store.as_ref(), &r.repo, "s").unwrap();
        assert!(again.is_empty(), "{again:?}");
        let rerun = generate(r.dir.path(), None, r.store.as_ref(), &r.repo, &config(&mock_llm(vec![])), &again, Some(MAX_PROPOSALS_PER_SESSION), "s").unwrap();
        assert_eq!((rerun.input_tokens, rerun.error), (0, None));
    }

    /// Any judge works: it's called once per candidate with the request's
    /// output-token floor, and its provider names the run.
    #[test]
    fn generate_with_calls_the_judge_once_per_candidate_with_the_token_floor() {
        let r = Repo::new();
        let a = r.memory("Pool exhaustion under load", "The connection pool runs out at 50 clients.", at(1.0));
        let b = r.memory("Connection pool runs out", "At 50 clients the pool is exhausted.", at(0.88));
        let progress = r.memory("Pool fix shipped", "Shipped the pool fix.", at(0.1));
        r.store.set_memory_class(&r.repo, progress, MemoryClass::Progress, None).unwrap();
        r.wrote("s", &[b, progress]);
        let candidates = session_candidates(r.store.as_ref(), &r.repo, "s").unwrap();
        let mut calls = Vec::new();
        let mut judge = |operation: &str, prompt: &str, _: &serde_json::Value, max_tokens: u32| -> Result<agentops_llm::LlmCallResult> {
            calls.push((operation.to_string(), max_tokens, prompt.contains("Pool")));
            Ok(agentops_llm::LlmCallResult { text: NOT_WORTH.into(), input_tokens: 10, output_tokens: 2, cache_tokens: 0, provider: "claude-code".into(), model: "agent".into(), latency_ms: 0 })
        };
        let log = generate_with(r.dir.path(), None, r.store.as_ref(), &r.repo, ("agent", "?"), &mut judge, &candidates, None, "s").unwrap();
        assert_eq!(calls.iter().map(|c| c.0.as_str()).collect::<Vec<_>>(), ["consolidate_merge", "consolidate_distill"], "{a} {b}");
        assert!(calls.iter().all(|c| c.1 == 4_096 && c.2), "{calls:?}");
        assert_eq!((log.not_worth, log.provider.as_str(), log.usd), (2, "claude-code", None), "an agent turn is unpriced");
    }

    /// An agent turn's own prompt (a ~26k-token cache write) is logged but
    /// not counted against the run cap, or one judgment would end the run.
    #[test]
    fn prompt_cache_tokens_are_logged_but_not_counted_against_the_cap() {
        let r = Repo::new();
        let a = r.memory("Pool exhaustion under load", "The connection pool runs out at 50 clients.", at(1.0));
        let b = r.memory("Connection pool runs out", "At 50 clients the pool is exhausted.", at(0.88));
        let progress = r.memory("Pool fix shipped", "Shipped the pool fix.", at(0.1));
        r.store.set_memory_class(&r.repo, progress, MemoryClass::Progress, None).unwrap();
        r.wrote("s", &[b, progress]);
        let candidates = session_candidates(r.store.as_ref(), &r.repo, "s").unwrap();
        let mut judge = |_: &str, _: &str, _: &serde_json::Value, _: u32| -> Result<agentops_llm::LlmCallResult> {
            Ok(agentops_llm::LlmCallResult { text: NOT_WORTH.into(), input_tokens: 200, output_tokens: 500, cache_tokens: 26_000, provider: "claude-code".into(), model: "m".into(), latency_ms: 0 })
        };
        let log = generate_with(r.dir.path(), None, r.store.as_ref(), &r.repo, ("agent", "?"), &mut judge, &candidates, None, "s").unwrap();
        assert_eq!((log.not_worth, log.cap_reached, log.cache_tokens, log.input_tokens), (2, false, 52_000, 400), "{a} {b}: both judged");
    }

    /// A judge that fails mid-batch (both agents spent) stops the run: what
    /// was proposed stays, the error is logged, the rest stay open.
    #[test]
    fn a_judge_failure_mid_batch_keeps_what_was_made_and_leaves_the_rest_open() {
        let r = Repo::new();
        let a = r.memory("Pool exhaustion under load", "The connection pool runs out at 50 clients.", at(1.0));
        let b = r.memory("Connection pool runs out", "At 50 clients the pool is exhausted.", at(0.88));
        let progress = r.memory("Pool fix shipped", "Shipped the pool fix.", at(0.1));
        r.store.set_memory_class(&r.repo, progress, MemoryClass::Progress, None).unwrap();
        r.wrote("s", &[b, progress]);
        let candidates = session_candidates(r.store.as_ref(), &r.repo, "s").unwrap();
        let mut n = 0;
        let mut judge = |_: &str, _: &str, _: &serde_json::Value, _: u32| -> Result<agentops_llm::LlmCallResult> {
            n += 1;
            if n > 1 {
                anyhow::bail!("every agent is at its limit");
            }
            Ok(agentops_llm::LlmCallResult { text: MERGED.into(), input_tokens: 10, output_tokens: 2, cache_tokens: 0, provider: "codex".into(), model: "m".into(), latency_ms: 0 })
        };
        let log = generate_with(r.dir.path(), None, r.store.as_ref(), &r.repo, ("agent", "?"), &mut judge, &candidates, None, "s").unwrap();
        assert_eq!(log.proposals.len(), 1, "{a} {b}");
        assert!(log.error.as_deref().is_some_and(|e| e.contains("at its limit")), "{log:?}");
        let open = session_candidates(r.store.as_ref(), &r.repo, "s").unwrap();
        assert_eq!(open.iter().map(|c| c.id.clone()).collect::<Vec<_>>(), vec![format!("d{progress}")], "the unjudged candidate stays open");
    }

    /// A client's replies count only for the session's own open candidates
    /// and only while their sources are unchanged; the server builds the
    /// prompt again and takes the reply for it.
    #[test]
    fn client_verdicts_reject_foreign_candidates_and_drop_stale_ones() {
        let r = Repo::new();
        let a = r.memory("Pool exhaustion under load", "The connection pool runs out at 50 clients.", at(1.0));
        let b = r.memory("Connection pool runs out", "At 50 clients the pool is exhausted.", at(0.88));
        let progress = r.memory("Pool fix shipped", "Shipped the pool fix.", at(0.1));
        r.store.set_memory_class(&r.repo, progress, MemoryClass::Progress, None).unwrap();
        r.wrote("s", &[b, progress]);
        let asked = session_requests(r.store.as_ref(), &r.repo, "s").unwrap();
        assert_eq!(asked.len(), 2);
        assert!(asked[0]["prompt"].as_str().unwrap().contains("near-duplicates") && asked[0]["max_tokens"] == 4_096);
        let verdict = |item: &serde_json::Value, reply: &str| ClientVerdict { candidate_id: item["candidate_id"].as_str().unwrap().into(), digest: item["digest"].as_str().unwrap().into(), reply: reply.into(), input_tokens: 5, output_tokens: 1, cache_tokens: 0 };
        let foreign = ClientVerdict { candidate_id: format!("m{a}-{progress}"), digest: "x".into(), reply: MERGED.into(), input_tokens: 0, output_tokens: 0, cache_tokens: 0 };
        // The progress memory changes after the client was asked.
        let edited = crate::notes::add_note_with(r.dir.path(), "Pool fix shipped", "Shipped the pool fix, then reverted it.", Some(agentops_notes::NoteType::Gotcha), &[], None, false, crate::notes::AddMode::Write).unwrap().node_id.unwrap();
        assert_eq!(edited, progress, "an edit in place");
        let out = apply_client_verdicts(r.dir.path(), None, r.store.as_ref(), &r.repo, "s", "claude-code", "opus", &[verdict(&asked[0], MERGED), verdict(&asked[1], NOT_WORTH), foreign]).unwrap();
        assert_eq!(out["rejected"], serde_json::json!([format!("m{a}-{progress}")]), "{out}");
        assert_eq!(out["stale"], serde_json::json!([format!("d{progress}")]), "{out}");
        let log: RunLog = serde_json::from_value(out["log"].clone()).unwrap();
        assert_eq!((log.proposals.len(), log.not_worth, log.provider.as_str()), (1, 0, "claude-code (client)"));
        let proposal = r.node(log.proposals[0]).unwrap();
        assert_eq!(proposal.curation_reason.as_deref(), Some(format!("proposed by consolidation from {a}, {b}").as_str()));
        // Nothing for an open candidate: nothing runs.
        let none = apply_client_verdicts(r.dir.path(), None, r.store.as_ref(), &r.repo, "s", "claude-code", "opus", &[]).unwrap();
        assert_eq!(none["ran"], false);
    }

    #[test]
    fn an_unreadable_reply_is_no_verdict_and_a_changed_source_is_judged_again() {
        let r = Repo::new();
        let progress = r.memory("Pool fix shipped", "Shipped the pool fix.", at(0.1));
        r.store.set_memory_class(&r.repo, progress, MemoryClass::Progress, None).unwrap();
        r.wrote("s", &[progress]);
        let candidates = session_candidates(r.store.as_ref(), &r.repo, "s").unwrap();
        assert_eq!(candidates.len(), 1);

        // Valid JSON, but no usable memory (a truncated reply fails in
        // `call_json` and stops the run before any verdict).
        let url = mock_llm(vec![(r#"{"worth": true, "kind": "gotcha", "title": "", "body": ""}"#, 500, 40)]);
        let log = generate(r.dir.path(), None, r.store.as_ref(), &r.repo, &config(&url), &candidates, None, "s").unwrap();
        assert_eq!((log.not_worth, log.unreadable, log.proposals.len(), log.error), (0, 1, 0, None));
        assert_eq!(session_candidates(r.store.as_ref(), &r.repo, "s").unwrap(), candidates, "an unreadable reply leaves the candidate open");

        let url = mock_llm(vec![(NOT_WORTH, 500, 10)]);
        generate(r.dir.path(), None, r.store.as_ref(), &r.repo, &config(&url), &candidates, None, "s").unwrap();
        assert!(session_candidates(r.store.as_ref(), &r.repo, "s").unwrap().is_empty());

        let edited = crate::notes::add_note_with(r.dir.path(), "Pool fix shipped", "Shipped the pool fix; the cap is now 80.", Some(agentops_notes::NoteType::Gotcha), &[], None, false, crate::notes::AddMode::Write).unwrap().node_id.unwrap();
        assert_eq!(edited, progress);
        assert_eq!(session_candidates(r.store.as_ref(), &r.repo, "s").unwrap(), candidates, "its source changed, so it is judged again");
    }

    #[test]
    fn a_candidate_id_names_its_sources() {
        assert_eq!(Candidate::from_id("m4-9").map(|c| (c.purpose, c.sources)), Some(("merge".to_string(), vec![4, 9])));
        assert_eq!(Candidate::from_id("d7-3").map(|c| (c.id, c.sources)), Some(("d3-7".to_string(), vec![3, 7])));
        assert_eq!(Candidate::from_id("m4"), None);
        assert_eq!(Candidate::from_id("x1-2"), None);
        assert_eq!(Candidate::from_id("dfoo"), None);
    }

    #[test]
    fn a_proposal_titled_like_a_source_is_written_as_its_own_memory() {
        let r = Repo::new();
        let a = r.memory("The pool runs out under load", "The connection pool runs out at 50 clients.", at(1.0));
        let b = r.memory("Connection pool runs out", "At 50 clients the pool is exhausted.", at(0.88));
        let url = mock_llm(vec![(MERGED, 10, 10)]);
        let id = generate(r.dir.path(), None, r.store.as_ref(), &r.repo, &config(&url), &[Candidate::merge(a, b, 0.88)], None, "s").unwrap().proposals[0];
        assert!(id != a && id != b);
        assert_eq!(r.node(id).unwrap().name.as_deref(), Some("The pool runs out under load (consolidated)"));
        let source = r.node(a).unwrap();
        assert_eq!((source.prominence, source.content.as_deref()), (NodeProminence::Full, Some("The connection pool runs out at 50 clients.")), "the source is untouched");
    }

    #[test]
    fn a_title_differing_only_in_punctuation_never_writes_over_the_sources_file() {
        let r = Repo::new();
        let a = r.memory("The pool: runs out under load", "The connection pool runs out at 50 clients.", at(1.0));
        let b = r.memory("Connection pool runs out", "At 50 clients the pool is exhausted.", at(0.88));
        let file = agentops_notes::resolve_notes_path(r.dir.path(), None).join(r.node(a).unwrap().path.unwrap().strip_prefix("vault:").unwrap());
        let before = std::fs::read_to_string(&file).unwrap();
        // MERGED's title is "The pool runs out under load": same slug as a's.
        let url = mock_llm(vec![(MERGED, 10, 10)]);
        let id = generate(r.dir.path(), None, r.store.as_ref(), &r.repo, &config(&url), &[Candidate::merge(a, b, 0.88)], None, "s").unwrap().proposals[0];
        assert_eq!(std::fs::read_to_string(&file).unwrap(), before, "the source's file is untouched");
        assert_eq!(r.node(id).unwrap().name.as_deref(), Some("The pool runs out under load (consolidated)"));
    }

    #[test]
    fn accepting_moves_a_sources_pin_to_the_proposal() {
        let r = Repo::new();
        let a = r.memory("Pool exhaustion under load", "x", at(1.0));
        let b = r.memory("Connection pool runs out", "y", at(0.88));
        r.store.set_curation(&r.repo, b, NodeProminence::Pinned, None).unwrap();
        let url = mock_llm(vec![(MERGED, 10, 10)]);
        let id = generate(r.dir.path(), None, r.store.as_ref(), &r.repo, &config(&url), &[Candidate::merge(a, b, 0.88)], None, "s").unwrap().proposals[0];
        accept(r.dir.path(), r.store.as_ref(), &r.repo, id).unwrap();
        let pins: Vec<i64> = r.store.nodes_pinned(&r.repo).unwrap().into_iter().map(|n| n.id).collect();
        assert_eq!(pins, vec![id], "the pin moved from the superseded source to its replacement");
    }

    #[test]
    fn an_accept_refused_for_a_missing_source_changes_nothing() {
        let r = Repo::new();
        let a = r.memory("Pool exhaustion under load", "x", at(1.0));
        let b = r.memory("Connection pool runs out", "y", at(0.88));
        let url = mock_llm(vec![(MERGED, 10, 10)]);
        let id = generate(r.dir.path(), None, r.store.as_ref(), &r.repo, &config(&url), &[Candidate::merge(a, b, 0.88)], None, "s").unwrap().proposals[0];
        r.store.delete_nodes(&r.repo, &[b]).unwrap();
        assert!(accept(r.dir.path(), r.store.as_ref(), &r.repo, id).is_err());
        let p = r.node(id).unwrap();
        assert_eq!(p.prominence, NodeProminence::NeedsReview, "not half-promoted");
        assert_eq!(r.node(a).unwrap().memory_class, MemoryClass::Durable, "the surviving source isn't superseded");
        assert_eq!(r.store.proposals(&r.repo).unwrap()[0].state, "proposed");
    }

    #[test]
    fn a_row_naming_its_own_source_is_only_closed_by_reject_and_never_accepted() {
        let r = Repo::new();
        let a = r.memory("Pool exhaustion under load", "x", at(1.0));
        let b = r.memory("Connection pool runs out", "y", at(0.88));
        r.store.record_proposal(&r.repo, a, &[a, b], "d").unwrap();
        assert!(accept(r.dir.path(), r.store.as_ref(), &r.repo, a).is_err());
        reject(r.dir.path(), None, r.store.as_ref(), &r.repo, a).unwrap();
        assert!(r.node(a).is_some(), "the memory stays");
        assert_eq!(r.store.proposals(&r.repo).unwrap()[0].state, "rejected");
    }

    #[test]
    fn the_token_cap_stops_a_run_and_keeps_what_it_wrote() {
        let r = Repo::new();
        let ids: Vec<i64> = (0..3).map(|i| r.memory(&format!("Twin {i}"), &format!("Twin fact {i}."), at(1.0))).collect();
        let pairs: Vec<Candidate> = vec![Candidate::merge(ids[0], ids[1], 0.9), Candidate::merge(ids[1], ids[2], 0.9)];
        let url = mock_llm(vec![(MERGED, 15_000, 5_000)]);
        let log = generate(r.dir.path(), None, r.store.as_ref(), &r.repo, &config(&url), &pairs, None, "batch").unwrap();
        assert_eq!((log.proposals.len(), log.cap_reached), (1, true));
    }

    #[test]
    fn a_failed_call_stops_the_run_keeps_what_it_wrote_and_is_logged() {
        let r = Repo::new();
        let ids: Vec<i64> = (0..3).map(|i| r.memory(&format!("Twin {i}"), &format!("Twin fact {i}."), at(1.0))).collect();
        let pairs = vec![Candidate::merge(ids[0], ids[1], 0.9), Candidate::merge(ids[1], ids[2], 0.9)];
        // One good reply, then the stand-in is gone: the second call fails.
        let url = mock_llm(vec![(MERGED, 10, 10)]);
        let log = generate(r.dir.path(), None, r.store.as_ref(), &r.repo, &config(&url), &pairs, None, "batch").unwrap();
        assert_eq!(log.proposals.len(), 1);
        assert!(log.error.is_some(), "{log:?}");
        let runs: Vec<_> = r.store.session_events(&r.repo, "batch").unwrap().into_iter().filter(|e| e.event_kind == CONSOLIDATION_RUN).collect();
        assert_eq!(runs.len(), 1, "the failed run is still logged with its cost");
    }

    #[test]
    fn accepting_supersedes_the_sources_and_rejecting_deletes_and_blocks_until_they_change() {
        let r = Repo::new();
        let a = r.memory("Pool exhaustion under load", "The connection pool runs out at 50 clients.", at(1.0));
        let b = r.memory("Connection pool runs out", "At 50 clients the pool is exhausted.", at(0.88));
        let url = mock_llm(vec![(MERGED, 10, 10), (MERGED, 10, 10), (MERGED, 10, 10)]);
        let pair = vec![Candidate::merge(a, b, 0.88)];

        let first = generate(r.dir.path(), None, r.store.as_ref(), &r.repo, &config(&url), &pair, None, "s1").unwrap().proposals[0];
        let file = agentops_notes::resolve_notes_path(r.dir.path(), None).join(r.node(first).unwrap().path.unwrap().strip_prefix("vault:").unwrap());
        assert!(file.exists());
        reject(r.dir.path(), None, r.store.as_ref(), &r.repo, first).unwrap();
        assert!(r.node(first).is_none() && !file.exists(), "the memory and its note file are gone");
        assert!(reject(r.dir.path(), None, r.store.as_ref(), &r.repo, first).is_err(), "decided once");
        assert!(unblocked(r.store.as_ref(), &r.repo, pair.clone()).unwrap().is_empty(), "rejected, sources unchanged");
        r.store.update_node(&r.repo, b, None, None, Some("At 50 clients the pool is exhausted; raise max_size.".into())).unwrap();
        assert_eq!(unblocked(r.store.as_ref(), &r.repo, pair.clone()).unwrap(), pair, "a changed source can be proposed again");

        let second = generate(r.dir.path(), None, r.store.as_ref(), &r.repo, &config(&url), &pair, None, "s2").unwrap().proposals[0];
        accept(r.dir.path(), r.store.as_ref(), &r.repo, second).unwrap();
        let accepted = r.node(second).unwrap();
        assert_eq!((accepted.prominence, accepted.memory_class), (NodeProminence::Full, MemoryClass::Durable));
        for source in [a, b] {
            let n = r.node(source).unwrap();
            assert_eq!((n.memory_class, n.class_until), (MemoryClass::Temporal, Some(agentops_graph::utc_today())), "superseded: recall drops it today");
        }
        assert_eq!(r.store.proposals(&r.repo).unwrap().iter().map(|p| p.state.as_str()).collect::<Vec<_>>(), vec!["rejected", "accepted"]);
        assert!(accept(r.dir.path(), r.store.as_ref(), &r.repo, a).is_err(), "only a proposal can be accepted");
    }

    #[test]
    fn with_no_key_or_nothing_written_a_session_end_does_nothing_and_never_fails() {
        let r = Repo::new();
        assert_eq!(run_for_session(r.dir.path(), None, r.store.as_ref(), &r.repo, "quiet", None).unwrap()["ran"], false);
        let a = r.memory("Pool exhaustion under load", "x", at(1.0));
        let b = r.memory("Connection pool runs out", "y", at(0.88));
        r.wrote("s", &[b]);
        let out = run_for_session(r.dir.path(), None, r.store.as_ref(), &r.repo, "s", None).unwrap();
        assert_eq!((out["ran"].as_bool(), out["candidates"].as_u64()), (Some(false), Some(1)), "{out}");
        assert!(r.store.proposals(&r.repo).unwrap().is_empty() && r.node(a).unwrap().prominence == NodeProminence::Full);
        assert!(r.store.session_events(&r.repo, "s").unwrap().iter().all(|e| e.event_kind != CONSOLIDATION_RUN), "no run, no log");
    }
}
