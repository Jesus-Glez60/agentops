//! Plans stored in AgentOps (Super plan mode, Phase 1; ADR 0060). A plan
//! has milestones, a milestone has phases, and a phase has a contract in
//! the shape of a milestone spec. The store keeps the rows and does each
//! check-and-write in one transaction; this module owns the contract's
//! shape, its validation, the phase status table and the text an
//! overseer presents through `ExitPlanMode`.
//!
//! A milestone is approved while its `approved_rev` equals its `rev`, and
//! every edit raises `rev`, so an approved contract can't change silently.
//! No MCP tool approves a plan, because the gate trusts every
//! `mcp__agentops__*` tool by name and an agent could approve itself.
//! `approve` needs the accepted text to contain the plan's current
//! rendering; its intended caller is the gate hook after an accepted
//! `ExitPlanMode`, and remotely the `/approve` route, which also needs
//! `plans.approve`. The check compares text, so markup the author's view
//! hides isn't caught, and on the remote path the caller supplies the
//! text (ADR 0060).
//!
//! Merging works the same way (ADR 0061): `render_merge` presents one
//! in-review phase's stored report with its base and head shas and ends
//! with a merge marker; `approve_merge` records the approved head after the
//! same presented check; and the store refuses in_review → done unless the
//! caller's `head_sha` equals that approval and a `merged_sha` is given.

use std::fmt;

use agentops_graph::{GraphStore, NewMilestone, NewPhase, PhaseEdit, PhaseMove, PhaseRefs, PhaseStatus, Plan};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// How a phase contract weighs risk; later phases pick the review tier and
/// solo or pair from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Risk {
    Low,
    Medium,
    High,
}

/// One done-when row: what must hold, and the check that proves it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoneWhen {
    pub item: String,
    pub proof: String,
}

/// A phase contract, in the spec's milestone-spec shape. `risk` has no
/// default, so a contract without one doesn't parse.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseContract {
    #[serde(default)]
    pub goal: String,
    #[serde(default)]
    pub decided: Vec<String>,
    #[serde(default)]
    pub items: Vec<String>,
    #[serde(default)]
    pub done_when: Vec<DoneWhen>,
    /// The files and modules the phase may change.
    #[serde(default)]
    pub owned_paths: Vec<String>,
    #[serde(default)]
    pub forbidden_paths: Vec<String>,
    /// Interfaces it depends on.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Interfaces it exposes.
    #[serde(default)]
    pub exposes: Vec<String>,
    /// Memories to hand over, chosen by the overseer.
    #[serde(default)]
    pub memory_ids: Vec<i64>,
    pub risk: Risk,
}

/// A request refused for a reason the caller can fix, with the HTTP status
/// the REST routes answer it with (400, 404 or 409).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub status: u16,
    pub message: String,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Refused {}

fn refuse<T>(status: u16, message: impl Into<String>) -> Result<T> {
    Err(Refused { status, message: message.into() }.into())
}

/// Parses a contract from JSON, refusing one with a missing or unknown
/// risk or a field of the wrong type.
pub fn parse_contract(value: &Value) -> Result<PhaseContract> {
    match serde_json::from_value::<PhaseContract>(value.clone()) {
        Ok(c) => Ok(c),
        Err(e) => refuse(400, format!("invalid contract: {e} (risk is required: low, medium or high)")),
    }
}

/// An owned or forbidden path as stored: normalized, relative, inside the
/// repo and outside the gate's directories; else why not. A worker's gate
/// scope is built from paths checked by it too (ADR 0061).
pub fn contract_path(path: &str) -> std::result::Result<String, String> {
    let path = path.trim();
    if path.starts_with('/') {
        return Err(format!("`{path}` is absolute; paths are relative to the repo"));
    }
    let Some(rel) = crate::gate::normalize(path) else {
        return Err(format!("`{path}` leaves the repo"));
    };
    if rel.is_empty() {
        return Err(format!("`{path}` names the whole repo; name the files or modules the phase owns"));
    }
    // The file system ignores case, as the gate assumes (ADR 0059).
    if crate::gate::in_gate_dir(&rel.to_lowercase()) {
        return Err(format!("`{path}` is in the gate's own directories (.context/, .claude/)"));
    }
    Ok(rel)
}

/// Checks a contract against this repo, refusing (400) with every problem
/// found: no owned paths, no done-when rows, a path that is absolute,
/// empty, outside the repo or in a gate dir, a path both owned and
/// forbidden, or a memory id that isn't a node of this repo. Returns the
/// contract with its paths normalized.
pub fn validate(store: &dyn GraphStore, repo: &str, mut contract: PhaseContract) -> Result<PhaseContract> {
    let mut problems = Vec::new();
    if contract.owned_paths.is_empty() {
        problems.push("owned_paths is empty".to_string());
    }
    if contract.done_when.is_empty() {
        problems.push("done_when is empty".to_string());
    }
    let mut normalize = |paths: &[String]| -> Vec<String> {
        paths
            .iter()
            .filter_map(|p| match contract_path(p) {
                Ok(rel) => Some(rel),
                Err(why) => {
                    problems.push(why);
                    None
                }
            })
            .collect()
    };
    let owned = normalize(&contract.owned_paths);
    let forbidden = normalize(&contract.forbidden_paths);
    for path in owned.iter().filter(|p| forbidden.contains(p)) {
        problems.push(format!("`{path}` is both owned and forbidden"));
    }
    for id in &contract.memory_ids {
        if store.get_node(repo, *id)?.is_none() {
            problems.push(format!("memory {id} isn't in this repo"));
        }
    }
    if !problems.is_empty() {
        return refuse(400, format!("contract refused: {}", problems.join("; ")));
    }
    (contract.owned_paths, contract.forbidden_paths) = (owned, forbidden);
    Ok(contract)
}

/// The phase status moves allowed, and whether each needs the milestone
/// approved at its current `rev`. Any move not listed is refused.
pub const TRANSITIONS: &[(PhaseStatus, PhaseStatus, bool)] = &[
    (PhaseStatus::Pending, PhaseStatus::Running, true),
    (PhaseStatus::Running, PhaseStatus::InReview, false),
    (PhaseStatus::Running, PhaseStatus::Failed, false),
    (PhaseStatus::InReview, PhaseStatus::Done, false),
    (PhaseStatus::InReview, PhaseStatus::Failed, false),
    (PhaseStatus::InReview, PhaseStatus::Running, true),
    (PhaseStatus::Failed, PhaseStatus::Running, true),
];

/// Moves a phase to `to` under the transition table, in one store
/// transaction; a move to `running` is the start guard, and returns the
/// approved contract and `rev` for the executor to freeze. Refused (409)
/// when the move isn't in the table or the milestone isn't approved at its
/// current `rev`; 404 when there is no such phase. `refs` carries the git
/// shas (ADR 0061): a move to running records `base_sha` when given, and
/// a move to done needs `head_sha` equal to the stored merge approval and
/// a `merged_sha` (400 when either is missing, 409 without a matching
/// approval).
pub fn move_phase(store: &dyn GraphStore, repo: &str, phase_id: i64, to: PhaseStatus, result: Option<&str>, refs: &PhaseRefs) -> Result<(String, i64)> {
    let from: Vec<PhaseStatus> = TRANSITIONS.iter().filter(|(_, t, _)| *t == to).map(|(f, _, _)| *f).collect();
    let needs_approval = TRANSITIONS.iter().any(|(_, t, a)| *t == to && *a);
    match store.move_phase(repo, phase_id, &from, to, needs_approval, result, refs)? {
        PhaseMove::Moved { contract, rev } => Ok((contract, rev)),
        PhaseMove::From(status) => refuse(409, format!("phase {phase_id} is {}; it can't move to {}", status.as_db_str(), to.as_db_str())),
        PhaseMove::NotApproved => refuse(409, format!("phase {phase_id}'s milestone isn't approved at its current rev, so it can't start; present the plan again and have it approved")),
        PhaseMove::Unmerged { .. } if refs.head_sha.is_none() || refs.merged_sha.is_none_or(str::is_empty) => refuse(400, format!("moving phase {phase_id} to done needs head_sha (the approved branch head) and merged_sha (the merge commit)")),
        PhaseMove::Unmerged { approved: None } if result.is_some() => refuse(409, format!("phase {phase_id} can't move to done with a result: writing one clears the merge approval; move it without `result`")),
        PhaseMove::Unmerged { approved: None } => refuse(409, format!("phase {phase_id} has no merge approval, so it can't move to done; present its merge rendering (`get_plan` with merge_phase) and have the author accept it")),
        PhaseMove::Unmerged { approved: Some(sha) } => refuse(409, format!("phase {phase_id}'s merge approval is for head {sha}, not {}, so it can't move to done", refs.head_sha.unwrap_or_default())),
        PhaseMove::Missing => refuse(404, format!("no phase {phase_id} in this repo")),
    }
}

/// The start guard: `move_phase` to `running`, recording `base_sha`, the
/// base branch head the phase branch was cut from, in the same
/// transaction (ADR 0061). A send-back passes the stored one again.
pub fn start_phase(store: &dyn GraphStore, repo: &str, phase_id: i64, base_sha: &str) -> Result<(PhaseContract, i64)> {
    if !is_sha(base_sha) {
        return refuse(400, format!("base_sha `{base_sha}` isn't a git sha (40 or 64 hex characters)"));
    }
    let (contract, rev) = move_phase(store, repo, phase_id, PhaseStatus::Running, None, &PhaseRefs { base_sha: Some(base_sha), ..Default::default() })?;
    Ok((serde_json::from_str(&contract)?, rev))
}

/// Whether `s` is a full git object name: 40 hex characters (SHA-1) or 64
/// (SHA-256), lowercase as git prints them.
pub fn is_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// An optional sha argument: absent, or a full sha (400 otherwise).
fn sha_arg<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if is_sha(s) => Ok(Some(s)),
        Some(_) => refuse(400, format!("{key} must be a full git sha (40 or 64 lowercase hex characters)")),
    }
}

fn str_list(args: &Value, key: &str) -> Result<Option<Vec<String>>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items.iter().map(|v| v.as_str().map(String::from).ok_or_else(|| Refused { status: 400, message: format!("{key} must be a list of strings") }.into())).collect::<Result<Vec<_>>>().map(Some),
        Some(_) => refuse(400, format!("{key} must be a list of strings")),
    }
}

fn text<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn required<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    match text(args, key) {
        Some(s) if !s.trim().is_empty() => Ok(s),
        _ => refuse(400, format!("missing required '{key}'")),
    }
}

fn id(args: &Value, key: &str) -> Result<i64> {
    match args.get(key).and_then(Value::as_i64) {
        Some(v) => Ok(v),
        None => refuse(400, format!("missing required '{key}'")),
    }
}

/// A validated phase from `{title, contract}`.
fn new_phase(store: &dyn GraphStore, repo: &str, phase: &Value) -> Result<NewPhase> {
    let title = required(phase, "title")?;
    let contract = validate(store, repo, parse_contract(phase.get("contract").unwrap_or(&Value::Null))?)?;
    Ok(NewPhase { title: title.to_string(), contract: serde_json::to_string(&contract)? })
}

/// Creates a plan from `{title, goal?, decided?, session_id?, milestones:
/// [{title, goal?, phases: [{title, contract}]}]}`. Every contract is
/// validated first, so one bad contract writes nothing.
pub fn create(store: &dyn GraphStore, repo: &str, args: &Value) -> Result<Plan> {
    let title = required(args, "title")?;
    let decided = str_list(args, "decided")?.unwrap_or_default();
    let mut milestones = Vec::new();
    for m in args.get("milestones").and_then(Value::as_array).into_iter().flatten() {
        let phases = m.get("phases").and_then(Value::as_array).into_iter().flatten().map(|p| new_phase(store, repo, p)).collect::<Result<Vec<_>>>()?;
        milestones.push(NewMilestone { title: required(m, "title")?.to_string(), goal: text(m, "goal").unwrap_or_default().to_string(), phases });
    }
    let plan_id = store.create_plan(repo, title, text(args, "goal").unwrap_or_default(), &decided, text(args, "session_id"), &milestones)?;
    get(store, repo, plan_id)
}

/// One plan, whole; 404 when it isn't this repo's.
pub fn get(store: &dyn GraphStore, repo: &str, plan_id: i64) -> Result<Plan> {
    match store.plans(repo, Some(plan_id))?.pop() {
        Some(p) => Ok(p),
        None => refuse(404, format!("no plan {plan_id} in this repo")),
    }
}

/// Updates a plan from `{plan_id, title?, goal?, decided?, milestone?:
/// {id?, title, goal?}, link_decisions?: [node ids]}`. A header change
/// raises every milestone's `rev`; a milestone edit raises its own.
pub fn update(store: &dyn GraphStore, repo: &str, args: &Value) -> Result<Plan> {
    let plan_id = id(args, "plan_id")?;
    get(store, repo, plan_id)?;
    let decided = str_list(args, "decided")?;
    if (text(args, "title").is_some() || text(args, "goal").is_some() || decided.is_some()) && !store.update_plan(repo, plan_id, text(args, "title"), text(args, "goal"), decided.as_deref())? {
        return refuse(404, format!("no plan {plan_id} in this repo"));
    }
    if let Some(m) = args.get("milestone").filter(|m| !m.is_null()) {
        let milestone_id = m.get("id").and_then(Value::as_i64);
        if store.set_milestone(repo, plan_id, milestone_id, required(m, "title")?, text(m, "goal").unwrap_or_default())?.is_none() {
            return refuse(404, format!("no milestone {} in plan {plan_id}", milestone_id.unwrap_or_default()));
        }
    }
    for node_id in args.get("link_decisions").and_then(Value::as_array).into_iter().flatten() {
        let Some(node_id) = node_id.as_i64() else { return refuse(400, "link_decisions must be a list of node ids") };
        if store.get_node(repo, node_id)?.is_none() {
            return refuse(400, format!("note {node_id} isn't in this repo"));
        }
        store.link_plan(repo, plan_id, node_id, "decision")?;
    }
    get(store, repo, plan_id)
}

/// Adds a phase to a milestone (`{milestone_id, title, contract}`) or
/// edits one (`phase_id` too). Refused (409) while the phase is running or
/// in review.
pub fn set_phase(store: &dyn GraphStore, repo: &str, args: &Value) -> Result<i64> {
    let milestone_id = id(args, "milestone_id")?;
    let phase = new_phase(store, repo, args)?;
    match store.set_phase(repo, milestone_id, args.get("phase_id").and_then(Value::as_i64), &phase)? {
        PhaseEdit::Written(id) => Ok(id),
        PhaseEdit::Locked(status) => refuse(409, format!("the phase is {}; its contract can't change until it leaves that state", status.as_db_str())),
        PhaseEdit::Missing => refuse(404, format!("no such phase in milestone {milestone_id} of this repo")),
    }
}

/// Moves a phase from `{phase_id, status, result?, base_sha?, head_sha?,
/// merged_sha?}` (`move_phase`). in_review → done needs head_sha and
/// merged_sha; base_sha counts on a move to running only.
pub fn set_status(store: &dyn GraphStore, repo: &str, args: &Value) -> Result<(String, i64)> {
    let phase_id = id(args, "phase_id")?;
    let status = required(args, "status")?;
    let Some(to) = PhaseStatus::from_db_str(status) else { return refuse(400, format!("unknown status '{status}'")) };
    let refs = PhaseRefs { base_sha: sha_arg(args, "base_sha")?, head_sha: sha_arg(args, "head_sha")?, merged_sha: sha_arg(args, "merged_sha")? };
    move_phase(store, repo, phase_id, to, text(args, "result"), &refs)
}

/// `text` with every run of whitespace as one space, for comparing a
/// rendering with text that went through a dialog.
fn collapsed(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The one presented check, for plan and merge approvals alike: whether
/// the accepted text contains `rendering`, whitespace aside.
fn shows(presented: &str, rendering: &str) -> bool {
    collapsed(presented).contains(&collapsed(rendering))
}

/// Approves each `(milestone_id, rev)` of a plan, all or none, as the gate
/// hook asks after an accepted `ExitPlanMode`. `presented` is the accepted
/// text: it must contain the plan's current rendering of exactly those
/// milestones (whitespace aside), so an appended marker, an edited block or
/// a stale render approves nothing (409). Then one transaction checks each
/// rev against a concurrent edit (409 naming the milestones; nothing is
/// approved).
pub fn approve(store: &dyn GraphStore, repo: &str, plan_id: i64, revs: &[(i64, i64)], by: &str, session: Option<&str>, presented: &str) -> Result<()> {
    let plan = get(store, repo, plan_id)?;
    if revs.is_empty() {
        return refuse(400, "no milestones to approve");
    }
    let ids: Vec<i64> = revs.iter().map(|(m, _)| *m).collect();
    if !shows(presented, &render(&plan, Some(&ids))) {
        return refuse(409, format!("the accepted text doesn't contain the current rendering of plan {plan_id} (it changed, or the text was edited), so nothing was approved; present `get_plan render` again"));
    }
    let stale = store.approve_milestones(repo, plan_id, revs, by, session)?;
    if !stale.is_empty() {
        let ids = stale.iter().map(|m| format!("m{m}")).collect::<Vec<_>>().join(", ");
        return refuse(409, format!("plan {plan_id}: {ids} changed since the plan was presented (or isn't the plan's), so nothing was approved"));
    }
    Ok(())
}

/// The marker line `render` ends with.
pub const MARKER: &str = "agentops-plan:";

/// The plan as Markdown for `ExitPlanMode`: each presented milestone with
/// its phases and contracts, then a plain sentence and the marker naming
/// exactly what approving it approves. `milestones` limits it to those
/// ids; `None` presents them all. It holds no state (approval, phase
/// status), only content and revs, so `approve` can compare it with the
/// accepted text however the state moved since.
pub fn render(plan: &Plan, milestones: Option<&[i64]>) -> String {
    let shown: Vec<_> = plan.milestones.iter().filter(|m| milestones.is_none_or(|ids| ids.contains(&m.id))).collect();
    let mut out = format!("# {}\n\n", plan.title);
    if !plan.goal.is_empty() {
        out.push_str(&format!("{}\n\n", plan.goal));
    }
    if !plan.decided.is_empty() {
        out.push_str("**Decided:**\n");
        for d in &plan.decided {
            out.push_str(&format!("- {d}\n"));
        }
        out.push('\n');
    }
    for m in &shown {
        out.push_str(&format!("## Milestone {}: {} (m{}, rev {})\n\n", m.position, m.title, m.id, m.rev));
        if !m.goal.is_empty() {
            out.push_str(&format!("{}\n\n", m.goal));
        }
        for p in &m.phases {
            out.push_str(&format!("### Phase {}.{}: {}\n\n", m.position, p.position, p.title));
            match serde_json::from_str::<PhaseContract>(&p.contract) {
                Ok(c) => out.push_str(&render_contract(&c)),
                Err(_) => out.push_str(&format!("```json\n{}\n```\n\n", p.contract)),
            }
        }
    }
    let named = shown.iter().map(|m| format!("\"{}\" (rev {})", m.title, m.rev)).collect::<Vec<_>>().join(", ");
    out.push_str(&format!("Approving this plan approves milestones {named} of plan {}.\n\n", plan.id));
    let revs = shown.iter().map(|m| format!("m{}@{}", m.id, m.rev)).collect::<Vec<_>>().join(", ");
    out.push_str(&format!("{MARKER} {} approve: {revs}\n", plan.id));
    out
}

fn render_contract(c: &PhaseContract) -> String {
    let mut out = String::new();
    let list = |out: &mut String, label: &str, items: &[String]| {
        if !items.is_empty() {
            out.push_str(&format!("**{label}:** {}\n\n", items.iter().map(|i| format!("`{i}`")).collect::<Vec<_>>().join(", ")));
        }
    };
    if !c.goal.is_empty() {
        out.push_str(&format!("{}\n\n", c.goal));
    }
    out.push_str(&format!("**Risk:** {}\n\n", serde_json::to_value(c.risk).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default()));
    for (label, items) in [("Decided", &c.decided), ("Items", &c.items)] {
        if !items.is_empty() {
            out.push_str(&format!("**{label}:**\n"));
            for i in items {
                out.push_str(&format!("- {i}\n"));
            }
            out.push('\n');
        }
    }
    list(&mut out, "Owned paths", &c.owned_paths);
    list(&mut out, "Forbidden paths", &c.forbidden_paths);
    list(&mut out, "Depends on", &c.depends_on);
    list(&mut out, "Exposes", &c.exposes);
    if !c.memory_ids.is_empty() {
        out.push_str(&format!("**Memories handed over:** {}\n\n", c.memory_ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(", ")));
    }
    out.push_str("| Done when | Proof |\n| --- | --- |\n");
    for d in &c.done_when {
        out.push_str(&format!("| {} | {} |\n", d.item.replace('|', "\\|"), d.proof.replace('|', "\\|")));
    }
    out.push('\n');
    out
}

/// A line's marker payload: what follows `MARKER` on a line that starts
/// with it once trimmed and stripped of a leading backtick. Prose that
/// only mentions the marker mid-line isn't one.
fn marker_payload(line: &str) -> Option<&str> {
    line.trim().trim_start_matches('`').strip_prefix(MARKER)
}

/// Whether `text` has a marker line at all, readable or not, so a
/// malformed one can be reported rather than ignored.
pub fn has_marker_line(text: &str) -> bool {
    text.lines().any(|l| marker_payload(l).is_some())
}

/// The plan and milestone revs a marker line names, from accepted plan
/// text; the last marker wins. `None` when there is none or it's malformed.
pub fn parse_marker(text: &str) -> Option<(i64, Vec<(i64, i64)>)> {
    let line = text.lines().rev().find_map(marker_payload)?;
    let (plan, revs) = line.trim().trim_end_matches('`').split_once(" approve:")?;
    let revs = revs
        .split(',')
        .map(|r| {
            let (m, rev) = r.trim().strip_prefix('m')?.split_once('@')?;
            Some((m.parse().ok()?, rev.parse().ok()?))
        })
        .collect::<Option<Vec<_>>>()?;
    (!revs.is_empty()).then_some((plan.trim().parse().ok()?, revs))
}

/// What a merge marker names (ADR 0061): one phase of a plan, the branch
/// head the author approves merging, and the branch it merges into. It is
/// a second kind in the plan marker grammar: `agentops-plan: <plan> merge:
/// p<phase> head <sha> onto <branch>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeMarker {
    pub plan_id: i64,
    pub phase_id: i64,
    pub head_sha: String,
    pub base_branch: String,
}

/// The merge marker an accepted text ends with, read like `parse_marker`:
/// the last marker line wins, so a plan marker after it means this isn't a
/// merge acceptance. `None` when there is none or it's malformed.
pub fn parse_merge_marker(text: &str) -> Option<MergeMarker> {
    let line = text.lines().rev().find_map(marker_payload)?;
    let (plan, rest) = line.trim().trim_end_matches('`').split_once(" merge:")?;
    let [phase, "head", head, "onto", branch] = rest.split_whitespace().collect::<Vec<_>>()[..] else { return None };
    (is_sha(head) && valid_branch(branch)).then_some(MergeMarker { plan_id: plan.trim().parse().ok()?, phase_id: phase.strip_prefix('p')?.parse().ok()?, head_sha: head.to_string(), base_branch: branch.to_string() })
}

/// Whether the last marker line in `text` is of the merge kind, readable
/// or not, so a malformed merge marker is refused rather than read as a
/// plain plan.
pub fn last_marker_is_merge(text: &str) -> bool {
    text.lines().rev().find_map(marker_payload).is_some_and(|p| p.contains(" merge:"))
}

/// A branch name a marker can carry: git refuses whitespace in one, and
/// the marker splits on it.
fn valid_branch(branch: &str) -> bool {
    !branch.is_empty() && !branch.chars().any(|c| c.is_whitespace() || c == '`')
}

/// The text an overseer presents through `ExitPlanMode` to merge one
/// in-review phase (ADR 0061): the phase, its base branch and base sha,
/// the head sha to merge, and the phase's stored report verbatim, never
/// regenerated; it ends with the merge marker. Like `render`, it holds
/// only what the approval covers, so `approve_merge` can render it again
/// and compare. 404 for a phase not in the plan, 409 for one that isn't in
/// review, 400 for a malformed sha or branch.
pub fn render_merge(plan: &Plan, phase_id: i64, head_sha: &str, base_branch: &str) -> Result<String> {
    let Some((m, p)) = plan.milestones.iter().find_map(|m| m.phases.iter().find(|p| p.id == phase_id).map(|p| (m, p))) else {
        return refuse(404, format!("no phase {phase_id} in plan {}", plan.id));
    };
    if p.status != PhaseStatus::InReview {
        return refuse(409, format!("phase {phase_id} is {}; only an in-review phase can be presented for merging", p.status.as_db_str()));
    }
    if !is_sha(head_sha) {
        return refuse(400, format!("head_sha `{head_sha}` isn't a full git sha (40 or 64 lowercase hex characters)"));
    }
    if !valid_branch(base_branch) {
        return refuse(400, format!("base_branch `{base_branch}` isn't a branch name"));
    }
    let base_sha = p.base_sha.as_deref().map_or_else(|| "not recorded".to_string(), |s| format!("`{s}`"));
    let mut out = format!("# Merge phase {}.{}: {} (plan {}, p{phase_id})\n\n", m.position, p.position, p.title, plan.id);
    out.push_str(&format!("- **Base branch:** `{base_branch}`\n- **Base sha:** {base_sha}\n- **Head sha:** `{head_sha}`\n\n"));
    out.push_str("## Phase report (stored, verbatim)\n\n");
    out.push_str(p.result.as_deref().filter(|r| !r.trim().is_empty()).unwrap_or("(no report stored)"));
    out.push_str(&format!("\n\nApproving this merges phase p{phase_id} of plan {} at head {head_sha} into {base_branch}.\n\n", plan.id));
    out.push_str(&format!("{MARKER} {} merge: p{phase_id} head {head_sha} onto {base_branch}\n", plan.id));
    Ok(out)
}

/// Records the author's merge approval of one in-review phase, as the gate
/// hook asks after an accepted `ExitPlanMode` whose marker is a merge
/// marker. `presented` must contain the phase's current merge rendering
/// for that head and branch (whitespace aside), with the same check as
/// `approve`, so an edited or stale render approves nothing (409). The
/// store then writes it only while the phase still has the report and
/// base sha that rendering showed (409 otherwise). No MCP tool calls this
/// (ADR 0060's self-approval reason).
pub fn approve_merge(store: &dyn GraphStore, repo: &str, merge: &MergeMarker, by: &str, presented: &str) -> Result<()> {
    let plan = get(store, repo, merge.plan_id)?;
    let shown = render_merge(&plan, merge.phase_id, &merge.head_sha, &merge.base_branch)?;
    if !shows(presented, &shown) {
        return refuse(409, format!("the accepted text doesn't contain the current merge rendering of phase {} (it changed, or the text was edited), so nothing was approved; present `get_plan` with merge_phase again", merge.phase_id));
    }
    let phase = plan.milestones.iter().flat_map(|m| &m.phases).find(|p| p.id == merge.phase_id).expect("render_merge found it");
    if !store.approve_merge(repo, merge.phase_id, &merge.head_sha, by, phase.result.as_deref(), phase.base_sha.as_deref())? {
        return refuse(409, format!("phase {} changed since its merge rendering was presented, so nothing was approved", merge.phase_id));
    }
    Ok(())
}

/// A plan as JSON for tools and routes: the stored plan, each contract
/// parsed, and each milestone's `approved` flag.
pub fn to_json(plan: &Plan) -> Value {
    let milestones: Vec<Value> = plan
        .milestones
        .iter()
        .map(|m| {
            let phases: Vec<Value> = m
                .phases
                .iter()
                .map(|p| {
                    json!({
                        "id": p.id, "position": p.position, "title": p.title, "status": p.status, "result": p.result, "updated_at": p.updated_at, "contract": serde_json::from_str::<Value>(&p.contract).unwrap_or(Value::Null),
                        "base_sha": p.base_sha, "merge_approved_sha": p.merge_approved_sha, "merge_approved_by": p.merge_approved_by, "merged_sha": p.merged_sha,
                    })
                })
                .collect();
            json!({ "id": m.id, "position": m.position, "title": m.title, "goal": m.goal, "rev": m.rev, "approved": m.approved(), "approved_rev": m.approved_rev, "approved_at": m.approved_at, "approved_by": m.approved_by, "approved_session": m.approved_session, "phases": phases })
        })
        .collect();
    json!({ "id": plan.id, "title": plan.title, "goal": plan.goal, "decided": plan.decided, "created_session": plan.created_session, "created_at": plan.created_at, "updated_at": plan.updated_at, "milestones": milestones, "links": plan.links })
}

/// Shas and a merge step for tests in this crate that need a phase done.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    pub(crate) const BASE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    pub(crate) const HEAD: &str = "cccccccccccccccccccccccccccccccccccccccc";
    pub(crate) const MERGED: &str = "dddddddddddddddddddddddddddddddddddddddd";

    /// Approves an in-review phase's merge at `HEAD` through its rendering,
    /// as the gate does, and moves it to done with `MERGED`.
    pub(crate) fn merge(store: &dyn GraphStore, repo: &str, phase_id: i64) {
        let plan = store.plans(repo, None).unwrap().into_iter().find(|p| p.milestones.iter().any(|m| m.phases.iter().any(|ph| ph.id == phase_id))).unwrap();
        let marker = MergeMarker { plan_id: plan.id, phase_id, head_sha: HEAD.into(), base_branch: "main".into() };
        approve_merge(store, repo, &marker, "me", &render_merge(&plan, phase_id, HEAD, "main").unwrap()).unwrap();
        move_phase(store, repo, phase_id, PhaseStatus::Done, None, &PhaseRefs { head_sha: Some(HEAD), merged_sha: Some(MERGED), ..Default::default() }).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{BASE, HEAD, MERGED};
    use super::*;
    use agentops_graph::SqliteGraphStore;

    fn contract() -> Value {
        json!({ "goal": "g", "done_when": [{ "item": "it works", "proof": "a test" }], "owned_paths": ["src/a.rs"], "risk": "low" })
    }

    fn with(key: &str, value: Value) -> Value {
        let mut c = contract();
        c[key] = value;
        c
    }

    fn refused(r: Result<impl fmt::Debug>) -> (u16, String) {
        let e = r.unwrap_err();
        let refused = e.downcast_ref::<Refused>().unwrap_or_else(|| panic!("not a refusal: {e:#}"));
        (refused.status, refused.message.clone())
    }

    fn check(store: &dyn GraphStore, c: Value) -> Result<PhaseContract> {
        validate(store, "r", parse_contract(&c)?)
    }

    #[test]
    fn a_contract_missing_owned_paths_done_when_or_risk_is_refused() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        assert_eq!(check(&store, contract()).unwrap().owned_paths, vec!["src/a.rs".to_string()]);
        assert!(refused(check(&store, with("owned_paths", json!([])))).1.contains("owned_paths is empty"));
        assert!(refused(check(&store, with("done_when", json!([])))).1.contains("done_when is empty"));
        let mut no_risk = contract();
        no_risk.as_object_mut().unwrap().remove("risk");
        assert!(refused(check(&store, no_risk)).1.contains("risk"), "missing risk");
        assert!(refused(check(&store, with("risk", json!("extreme")))).1.contains("risk"), "unknown risk");
    }

    #[test]
    fn a_path_that_is_absolute_empty_outside_the_repo_or_in_a_gate_dir_is_refused() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        for (path, why) in [("/etc/x", "absolute"), (" /etc/x", "absolute"), (" /.context/x", "absolute"), ("../x", "leaves the repo"), (".", "whole repo"), ("./", "whole repo"), (".context/x", "gate"), (".claude/x", "gate"), ("src/../.context/x", "gate"), (".CLAUDE/settings.json", "gate")] {
            let (status, message) = refused(check(&store, with("owned_paths", json!([path]))));
            assert!(status == 400 && message.contains(why), "{path}: {message}");
        }
        assert_eq!(check(&store, with("owned_paths", json!(["./src/../src/b.rs"]))).unwrap().owned_paths, vec!["src/b.rs".to_string()], "normalized when stored");
    }

    #[test]
    fn a_path_both_owned_and_forbidden_and_an_unknown_memory_are_refused() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let both = with("forbidden_paths", json!(["./src/a.rs"]));
        assert!(refused(check(&store, both)).1.contains("both owned and forbidden"));
        assert!(refused(check(&store, with("memory_ids", json!([424242])))).1.contains("memory 424242 isn't in this repo"));
        let node = store.add_node(agentops_graph::NewNode { kind: agentops_graph::NodeKind::Gotcha, repo: "r".into(), path: Some("vault:g".into()), name: Some("g".into()), container: None, start_line: None, end_line: None, content: Some("g".into()) }).unwrap();
        assert!(check(&store, with("memory_ids", json!([node]))).is_ok());
        assert!(validate(&store, "other", parse_contract(&with("memory_ids", json!([node]))).unwrap()).is_err(), "another repo's memory");
    }

    /// The plan's current rendering of `ids`, as an author would accept it.
    fn shown(store: &dyn GraphStore, plan_id: i64, ids: &[i64]) -> String {
        render(&get(store, "r", plan_id).unwrap(), Some(ids))
    }

    fn plan(store: &dyn GraphStore) -> Plan {
        create(store, "r", &json!({ "title": "P", "decided": ["d"], "milestones": [{ "title": "M1", "phases": [{ "title": "a", "contract": contract() }] }, { "title": "M2", "phases": [] }] })).unwrap()
    }

    #[test]
    fn create_writes_nothing_when_one_contract_is_bad() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let bad = json!({ "title": "P", "milestones": [{ "title": "M1", "phases": [{ "title": "a", "contract": contract() }, { "title": "b", "contract": with("owned_paths", json!([])) }] }] });
        assert_eq!(refused(create(&store, "r", &bad)).0, 400);
        assert!(store.plans("r", None).unwrap().is_empty(), "atomic");
        let p = plan(&store);
        assert_eq!((p.milestones.len(), p.milestones[0].phases.len(), p.decided.clone()), (2, 1, vec!["d".to_string()]));
    }

    #[test]
    fn every_move_outside_the_table_is_refused_and_starting_needs_approval_at_the_current_rev() {
        use PhaseStatus::*;
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let p = plan(&store);
        let (m1, a) = (p.milestones[0].id, p.milestones[0].phases[0].id);
        let all = [Pending, Running, InReview, Done, Failed];
        // From pending, only running is listed, and it needs approval.
        for to in all.iter().filter(|t| **t != Running) {
            assert_eq!(refused(move_phase(&store, "r", a, *to, None, &Default::default())).0, 409, "pending → {to:?}");
        }
        assert!(refused(start_phase(&store, "r", a, BASE)).1.contains("isn't approved"));
        approve(&store, "r", p.id, &[(m1, 1)], "me", None, &shown(&store, p.id, &[m1])).unwrap();
        assert_eq!(start_phase(&store, "r", a, BASE).unwrap().1, 1);
        // Walk every status and try every move from it. Done needs a merge
        // approval and both shas (ADR 0061), so each move carries them and
        // an in-review phase is approved for merging first.
        let refs = PhaseRefs { head_sha: Some(HEAD), merged_sha: Some(MERGED), ..Default::default() };
        let reach = |s: PhaseStatus| {
            if s == Done {
                store.move_phase("r", a, &all, InReview, false, None, &refs).unwrap();
                assert!(store.approve_merge("r", a, HEAD, "me", None, Some(BASE)).unwrap());
            }
            assert!(matches!(store.move_phase("r", a, &all, s, false, None, &refs).unwrap(), PhaseMove::Moved { .. }), "reach {s:?}");
        };
        for from in all {
            for to in all {
                reach(from);
                if from == InReview {
                    store.approve_merge("r", a, HEAD, "me", None, Some(BASE)).unwrap();
                }
                let listed = TRANSITIONS.iter().any(|(f, t, _)| *f == from && *t == to);
                let moved = move_phase(&store, "r", a, to, None, &refs);
                assert_eq!(moved.is_ok(), listed, "{from:?} → {to:?}: {moved:?}");
            }
        }
        // A send-back needs approval at the current rev too.
        reach(InReview);
        store.set_milestone("r", p.id, Some(m1), "M1 renamed", "").unwrap();
        assert!(refused(move_phase(&store, "r", a, Running, None, &Default::default())).1.contains("isn't approved"), "an edit after approval blocks the send-back");
        assert_eq!(refused(move_phase(&store, "r", 999, Running, None, &Default::default())).0, 404);
    }

    #[test]
    fn approval_is_all_or_none_and_a_running_phase_is_locked() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let p = plan(&store);
        let (m1, m2, a) = (p.milestones[0].id, p.milestones[1].id, p.milestones[0].phases[0].id);
        let (status, message) = refused(approve(&store, "r", p.id, &[(m1, 1), (m2, 7)], "me", None, &shown(&store, p.id, &[m1, m2])));
        assert!(status == 409 && message.contains(&format!("m{m2}")) && !message.contains(&format!("m{m1},")), "{message}");
        assert!(!get(&store, "r", p.id).unwrap().milestones[0].approved(), "nothing approved");
        approve(&store, "r", p.id, &[(m1, 1), (m2, 1)], "me", Some("s"), &shown(&store, p.id, &[m1, m2])).unwrap();
        start_phase(&store, "r", a, BASE).unwrap();
        let edit = json!({ "milestone_id": m1, "phase_id": a, "title": "a", "contract": contract() });
        assert_eq!(refused(set_phase(&store, "r", &edit)).0, 409, "locked while running");
        assert_eq!(refused(approve(&store, "r", 999, &[(m1, 1)], "me", None, "")).0, 404);
    }

    #[test]
    fn update_edits_and_links_and_unapproves_what_changed() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let p = plan(&store);
        let (m1, m2) = (p.milestones[0].id, p.milestones[1].id);
        approve(&store, "r", p.id, &[(m1, 1), (m2, 1)], "me", None, &shown(&store, p.id, &[m1, m2])).unwrap();
        let after = update(&store, "r", &json!({ "plan_id": p.id, "milestone": { "id": m2, "title": "M2b" } })).unwrap();
        assert_eq!(after.milestones.iter().map(|m| m.approved()).collect::<Vec<_>>(), vec![true, false], "only the edited milestone falls back");
        let after = update(&store, "r", &json!({ "plan_id": p.id, "goal": "new goal" })).unwrap();
        assert!(after.milestones.iter().all(|m| !m.approved()), "a header edit unapproves all");
        let note = store.add_node(agentops_graph::NewNode { kind: agentops_graph::NodeKind::Decision, repo: "r".into(), path: Some("vault:d".into()), name: Some("d".into()), container: None, start_line: None, end_line: None, content: Some("d".into()) }).unwrap();
        assert_eq!(update(&store, "r", &json!({ "plan_id": p.id, "link_decisions": [note] })).unwrap().links.len(), 1);
        assert_eq!(refused(update(&store, "r", &json!({ "plan_id": p.id, "link_decisions": [424242] }))).0, 400);
        assert_eq!(refused(update(&store, "r", &json!({ "plan_id": 999, "goal": "x" }))).0, 404);
        let added = update(&store, "r", &json!({ "plan_id": p.id, "milestone": { "title": "M3" } })).unwrap();
        assert_eq!(added.milestones.last().map(|m| m.title.as_str()), Some("M3"));
    }

    /// ADR 0060 (wrap review): approval needs the accepted text to contain
    /// the current rendering of exactly the named milestones.
    #[test]
    fn approval_needs_the_accepted_text_to_contain_the_current_rendering() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let p = create(&store, "r", &json!({ "title": "P", "milestones": [{ "title": "M1", "phases": [{ "title": "a", "contract": with("done_when", json!([{ "item": "a | b", "proof": "x|y" }])) }] }, { "title": "M2", "phases": [] }] })).unwrap();
        let (m1, m2, a) = (p.milestones[0].id, p.milestones[1].id, p.milestones[0].phases[0].id);
        let only_m1 = render(&p, Some(&[m1]));
        assert!(only_m1.contains("a \\| b") && !only_m1.contains("approved") && !only_m1.contains("pending"), "escaped pipes, no state: {only_m1}");

        // A marker naming a milestone that isn't shown: M2's section is missing.
        let appended = format!("{only_m1}\nagentops-plan: {} approve: m{m1}@1, m{m2}@1\n", p.id);
        let (status, message) = refused(approve(&store, "r", p.id, &[(m1, 1), (m2, 1)], "me", None, &appended));
        assert!(status == 409 && message.contains("doesn't contain the current rendering"), "{message}");
        // An edited contract in the shown block.
        let edited = only_m1.replace("x\\|y", "anything");
        assert_eq!(refused(approve(&store, "r", p.id, &[(m1, 1)], "me", None, &edited)).0, 409);
        // A render made before an edit.
        set_phase(&store, "r", &json!({ "milestone_id": m2, "title": "b", "contract": contract() })).unwrap();
        let stale = render(&get(&store, "r", p.id).unwrap(), None);
        update(&store, "r", &json!({ "plan_id": p.id, "milestone": { "id": m2, "title": "M2 renamed" } })).unwrap();
        assert_eq!(refused(approve(&store, "r", p.id, &[(m1, 1), (m2, 2)], "me", None, &stale)).0, 409, "stale render");

        // The same rendering with other whitespace, inside a larger plan text, approves.
        let reflowed = format!("# Overseer plan\n\n{}\n## Research performed\n- x\n## Scope\n", only_m1.replace('\n', "\n\n   "));
        approve(&store, "r", p.id, &[(m1, 1)], "me", None, &reflowed).unwrap();
        // A status change doesn't touch the rendering, and accepting again is a no-op.
        store.move_phase("r", a, &[PhaseStatus::Pending], PhaseStatus::Running, true, None, &Default::default()).unwrap();
        approve(&store, "r", p.id, &[(m1, 1)], "me", None, &reflowed).unwrap();
        assert!(get(&store, "r", p.id).unwrap().milestones[0].approved());
    }

    #[test]
    fn render_names_exactly_the_presented_milestones_and_the_marker_parses_back() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let p = plan(&store);
        let (m1, m2) = (p.milestones[0].id, p.milestones[1].id);
        let all = render(&p, None);
        assert!(all.contains("| it works | a test |") && all.contains("`src/a.rs`") && all.contains("**Risk:** low"), "{all}");
        assert_eq!(parse_marker(&all), Some((p.id, vec![(m1, 1), (m2, 1)])));
        let one = render(&p, Some(&[m2]));
        assert!(!one.contains("M1") && one.contains(&format!("milestones \"M2\" (rev 1) of plan {}", p.id)), "{one}");
        assert_eq!(parse_marker(&one), Some((p.id, vec![(m2, 1)])));
        assert_eq!(parse_marker("no marker here"), None);
        assert_eq!(parse_marker("agentops-plan: 3 approve: mX@1"), None, "malformed");
        assert_eq!(parse_marker("`agentops-plan: 3 approve: m4@2`"), Some((3, vec![(4, 2)])), "backticks are fine");
    }

    /// A plan whose one phase is in review with `report`, started at BASE.
    fn in_review(store: &dyn GraphStore, report: &str) -> (Plan, i64) {
        let p = plan(store);
        let (m1, a) = (p.milestones[0].id, p.milestones[0].phases[0].id);
        approve(store, "r", p.id, &[(m1, 1)], "me", None, &shown(store, p.id, &[m1])).unwrap();
        start_phase(store, "r", a, BASE).unwrap();
        move_phase(store, "r", a, PhaseStatus::InReview, Some(report), &Default::default()).unwrap();
        (get(store, "r", p.id).unwrap(), a)
    }

    fn phase_of(store: &dyn GraphStore, plan_id: i64, phase_id: i64) -> agentops_graph::Phase {
        get(store, "r", plan_id).unwrap().milestones.into_iter().flat_map(|m| m.phases).find(|p| p.id == phase_id).unwrap()
    }

    fn merge(plan_id: i64, phase_id: i64) -> MergeMarker {
        MergeMarker { plan_id, phase_id, head_sha: HEAD.into(), base_branch: "main".into() }
    }

    /// SPM2 2.2 (ADR 0061): start_phase stores the base sha it is given; a
    /// send-back (in review → running) and a result write each clear a
    /// merge approval, so it only ever covers the state the author saw.
    #[test]
    fn base_sha_is_recorded_at_start_and_a_restart_or_a_result_write_clears_the_merge_approval() {
        use PhaseStatus::*;
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let (p, a) = in_review(&store, "report");
        assert_eq!(phase_of(&store, p.id, a).base_sha.as_deref(), Some(BASE), "start_phase stored base_sha");
        assert_eq!(refused(start_phase(&store, "r", a, "not-a-sha")).0, 400);

        let accepted = render_merge(&p, a, HEAD, "main").unwrap();
        approve_merge(&store, "r", &merge(p.id, a), "me", &accepted).unwrap();
        assert_eq!(phase_of(&store, p.id, a).merge_approved_sha.as_deref(), Some(HEAD));
        // running → in_review → approved → running: the send-back clears it.
        start_phase(&store, "r", a, BASE).unwrap();
        let sent_back = phase_of(&store, p.id, a);
        assert_eq!((sent_back.merge_approved_sha, sent_back.merge_approved_by, sent_back.base_sha.as_deref()), (None, None, Some(BASE)), "the restart cleared the approval and kept the base");
        move_phase(&store, "r", a, InReview, None, &Default::default()).unwrap();
        assert_eq!(phase_of(&store, p.id, a).merge_approved_sha, None, "and it doesn't come back");

        // A result written after the approval clears it too.
        approve_merge(&store, "r", &merge(p.id, a), "me", &accepted).unwrap();
        store.move_phase("r", a, &[InReview], InReview, false, Some("a later report"), &Default::default()).unwrap();
        assert_eq!(phase_of(&store, p.id, a).merge_approved_sha, None, "a result write cleared it");
        let refs = PhaseRefs { head_sha: Some(HEAD), merged_sha: Some(MERGED), ..Default::default() };
        assert!(refused(move_phase(&store, "r", a, Done, None, &refs)).1.contains("has no merge approval"));
    }

    /// SPM2 2.2: done needs both shas (400) and a stored approval of that
    /// head (409), and then records the merged sha; a result sent with the
    /// done move is refused, since it would clear the approval.
    #[test]
    fn done_needs_both_shas_and_an_approval_of_that_head() {
        use PhaseStatus::*;
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let (p, a) = in_review(&store, "report");
        let done = |head: Option<&str>, merged: Option<&str>, result: Option<&str>| move_phase(&store, "r", a, Done, result, &PhaseRefs { head_sha: head, merged_sha: merged, ..Default::default() });
        assert!(refused(done(Some(HEAD), Some(MERGED), None)).1.contains("has no merge approval"));
        approve_merge(&store, "r", &merge(p.id, a), "me", &render_merge(&p, a, HEAD, "main").unwrap()).unwrap();
        for (head, merged) in [(None, Some(MERGED)), (Some(HEAD), None), (None, None)] {
            assert_eq!(refused(done(head, merged, None)).0, 400, "{head:?} {merged:?}");
        }
        let (status, message) = refused(done(Some(MERGED), Some(MERGED), None));
        assert!(status == 409 && message.contains(&format!("is for head {HEAD}")), "{message}");
        assert!(refused(done(Some(HEAD), Some(MERGED), Some("new report"))).1.contains("without `result`"));
        assert_eq!(refused(set_status(&store, "r", &json!({ "phase_id": a, "status": "done", "head_sha": "abc", "merged_sha": MERGED }))).0, 400, "a short sha");
        set_status(&store, "r", &json!({ "phase_id": a, "status": "done", "head_sha": HEAD, "merged_sha": MERGED })).unwrap();
        let after = phase_of(&store, p.id, a);
        assert_eq!((after.status, after.merged_sha.as_deref(), after.result.as_deref()), (Done, Some(MERGED), Some("report")));
        assert_eq!(to_json(&get(&store, "r", p.id).unwrap())["milestones"][0]["phases"][0]["merged_sha"], json!(MERGED));
    }

    /// SPM2 2.2: the merge rendering shows the phase, base branch, base sha,
    /// head sha and the stored report verbatim, and ends with a marker that
    /// parses back; only its current rendering approves, and an edited or
    /// stale one approves nothing.
    #[test]
    fn a_merge_is_approved_only_through_its_current_rendering_and_its_marker_parses_back() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let report = "# Phase report\n\n| Done when | Proof |\n| --- | --- |\n| it works | `a_test` passed |\n";
        let (p, a) = in_review(&store, report);
        let shown = render_merge(&p, a, HEAD, "main").unwrap();
        for part in [format!("(plan {}, p{a})", p.id), "**Base branch:** `main`".into(), format!("**Base sha:** `{BASE}`"), format!("**Head sha:** `{HEAD}`"), report.trim_end().to_string()] {
            assert!(shown.contains(&part), "{part:?} missing from:\n{shown}");
        }
        assert!(shown.trim_end().ends_with(&format!("agentops-plan: {} merge: p{a} head {HEAD} onto main", p.id)), "{shown}");
        assert_eq!(parse_merge_marker(&shown), Some(merge(p.id, a)));
        assert_eq!(parse_marker(&shown), None, "a merge marker isn't a milestone marker");
        assert_eq!(parse_merge_marker(&render(&p, None)), None, "and the other way round");
        assert_eq!(parse_merge_marker(&format!("agentops-plan: 1 merge: p3 head {} onto main", &HEAD[..12])), None, "a short sha");
        assert_eq!(parse_merge_marker(&format!("`agentops-plan: 1 merge: p3 head {HEAD} onto main`")), Some(MergeMarker { plan_id: 1, phase_id: 3, head_sha: HEAD.into(), base_branch: "main".into() }), "backticks are fine");
        assert_eq!(refused(render_merge(&p, 999, HEAD, "main")).0, 404);
        assert_eq!(refused(render_merge(&p, a, "HEAD", "main")).0, 400);

        // An edited report, another head, a stale render: nothing approved.
        let edited = shown.replace("passed", "failed");
        let (status, message) = refused(approve_merge(&store, "r", &merge(p.id, a), "me", &edited));
        assert!(status == 409 && message.contains("current merge rendering"), "{message}");
        let other_head = MergeMarker { head_sha: MERGED.into(), ..merge(p.id, a) };
        assert_eq!(refused(approve_merge(&store, "r", &other_head, "me", &shown)).0, 409, "the text shows another head");
        assert_eq!(phase_of(&store, p.id, a).merge_approved_sha, None, "nothing approved");
        // The same rendering reflowed inside a larger plan text approves.
        let reflowed = format!("# Overseer merge\n\n{}\n## Scope\n", shown.replace('\n', "\n\n  "));
        approve_merge(&store, "r", &merge(p.id, a), "me", &reflowed).unwrap();
        assert_eq!(phase_of(&store, p.id, a).merge_approved_by.as_deref(), Some("me"));
        // A send-back and a new report make the old rendering stale.
        start_phase(&store, "r", a, BASE).unwrap();
        move_phase(&store, "r", a, PhaseStatus::InReview, Some("a second report"), &Default::default()).unwrap();
        assert_eq!(refused(approve_merge(&store, "r", &merge(p.id, a), "me", &shown)).0, 409, "stale render");
        assert_eq!(phase_of(&store, p.id, a).merge_approved_sha, None);
        // Only an in-review phase renders.
        start_phase(&store, "r", a, BASE).unwrap();
        assert_eq!(refused(render_merge(&get(&store, "r", p.id).unwrap(), a, HEAD, "main")).0, 409);
    }
}
