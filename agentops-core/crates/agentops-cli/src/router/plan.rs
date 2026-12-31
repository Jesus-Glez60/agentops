//! `agentops route --plan` (SPM2 2.3): runs one phase of an approved plan
//! and exits, or merges one. A run picks the next startable phase, refuses
//! a dirty tree or a HEAD off the base, starts the phase in the store
//! (which refuses an unapproved milestone and records `base_sha`), puts
//! the checkout on `plan/<plan>/p<phase>`, and drives the router's own
//! `Router` from the phase's plan handoff, granting each worker session
//! its owned paths. It then checks what changed against the owned paths
//! and the report against the done-when rows, and moves the phase to
//! in_review with the report verbatim, or to failed. HEAD goes back to the
//! base on every exit.
//!
//! The caller holds the route lock (`cmd`). A run that starts a phase
//! names it in `.context/agentops-route-plan-<plan>.json` with its pid,
//! before the start, and
//! removes the file when it exits; a later run that finds the file with a
//! dead pid fails that phase first, and leaves any other running phase
//! alone. A rerun that recreates a phase branch first saves its old head
//! under `refs/agentops/failed/<plan>/p<phase>/<unix-seconds>`. Codex runs
//! no AgentOps hooks (gotcha 552170), so for a Codex turn the owned-path
//! check here is the only enforcement.
//!
//! A run sends `RouteEvent::PhaseStatus` for the plan as it first reads it
//! and for each move it makes, and `RouteEvent::AwaitingApproval` once its
//! phase is in review, for the TUI's plan pane (3.1). A failed run that
//! finds its phase moved elsewhere sends that status too (3.1b).

use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agentops_graph::PhaseStatus;
use agentops_mcp::plans::{DoneWhen, PhaseContract};
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::{Agent, AgentDriver, Clock, Exit, Handoffs, Notifier, RouteEvent, Router, Settings, Start};

/// How long one plan store call may take on a remote repo.
const STORE_TIMEOUT: Duration = Duration::from_secs(60);

/// A plan as the executor reads it: `plans::to_json`'s shape, which the
/// local store and the remote plan route both give.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PlanView {
    pub(crate) milestones: Vec<MilestoneView>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct MilestoneView {
    pub(crate) position: i64,
    pub(crate) rev: i64,
    pub(crate) phases: Vec<PhaseView>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PhaseView {
    pub(crate) id: i64,
    pub(crate) position: i64,
    pub(crate) title: String,
    pub(crate) status: PhaseStatus,
    pub(crate) result: Option<String>,
    pub(crate) contract: PhaseContract,
    pub(crate) base_sha: Option<String>,
    pub(crate) merge_approved_sha: Option<String>,
}

impl PlanView {
    /// Every phase with its milestone, in plan order.
    fn phases(&self) -> Vec<(&MilestoneView, &PhaseView)> {
        let mut all: Vec<_> = self.milestones.iter().flat_map(|m| m.phases.iter().map(move |p| (m, p))).collect();
        all.sort_by_key(|(m, p)| (m.position, p.position));
        all
    }

    pub(crate) fn phase(&self, id: i64) -> Option<(&MilestoneView, &PhaseView)> {
        self.phases().into_iter().find(|(_, p)| p.id == id)
    }
}

/// The plan store calls the executor makes, on the local store or the
/// server this checkout is connected to.
pub(crate) trait PlanStore {
    fn plan(&mut self, plan_id: i64) -> Result<PlanView>;
    /// Moves a phase with `set_phase_status`'s arguments (`status`,
    /// `result`, `base_sha`, `head_sha`, `merged_sha`); returns the
    /// milestone's rev.
    fn set_status(&mut self, plan_id: i64, phase_id: i64, args: Value) -> Result<i64>;
    /// The phase's plan handoff (`handoff_cmd::hand_off_phase_here`).
    fn hand_off(&mut self, plan_id: i64, phase_id: i64, to: Agent) -> Result<agentops_mcp::handoff::HandedOff>;
    /// Whether a call's error may hide a move that committed (a reply lost
    /// in transport), rather than a refusal, like `Handoffs::lost_reply`
    /// (gotcha 589360). Only then is the phase re-read.
    fn lost_reply(&self, e: &anyhow::Error) -> bool;
}

/// The real store: `plans::` on this checkout's store, or the plan routes
/// of the server it is connected to.
pub(crate) struct StorePlans {
    pub(crate) root: PathBuf,
}

impl PlanStore for StorePlans {
    fn plan(&mut self, plan_id: i64) -> Result<PlanView> {
        let plan = match crate::remote_marker::read_remote_marker(&self.root) {
            Some(m) => crate::recall_eval::remote_send_within(&m, &format!("plans/{plan_id}"), None, STORE_TIMEOUT)?,
            None => agentops_mcp::plans::to_json(&agentops_mcp::plans::get(agentops_mcp::open_store(&self.root)?.as_ref(), &agentops_mcp::repo_name(&self.root), plan_id)?),
        };
        serde_json::from_value(plan).context("reading the plan")
    }

    fn set_status(&mut self, plan_id: i64, phase_id: i64, mut args: Value) -> Result<i64> {
        if let Some(m) = crate::remote_marker::read_remote_marker(&self.root) {
            let reply = crate::recall_eval::remote_send_within(&m, &format!("plans/{plan_id}/phases/{phase_id}/status"), Some(&args), STORE_TIMEOUT)?;
            return reply["rev"].as_i64().context("reading the status reply");
        }
        let store = agentops_mcp::open_store(&self.root)?;
        let repo = agentops_mcp::repo_name(&self.root);
        if args["status"] == "running" {
            return Ok(agentops_mcp::plans::start_phase(store.as_ref(), &repo, phase_id, args["base_sha"].as_str().unwrap_or_default())?.1);
        }
        args["phase_id"] = json!(phase_id);
        Ok(agentops_mcp::plans::set_status(store.as_ref(), &repo, &args)?.1)
    }

    fn hand_off(&mut self, plan_id: i64, phase_id: i64, to: Agent) -> Result<agentops_mcp::handoff::HandedOff> {
        crate::handoff_cmd::hand_off_phase_here(&self.root, plan_id, phase_id, to.as_str())
    }

    fn lost_reply(&self, e: &anyhow::Error) -> bool {
        crate::handoff_cmd::lost_reply(e, crate::remote_marker::read_remote_marker(&self.root).is_some())
    }
}

/// The paths that break a phase's contract: in a forbidden path, or in no
/// owned one. A path is in `p` when it is `p` or under the directory `p`,
/// so an owned directory covers new files under it; forbidden beats
/// owned. The forbidden comparison ignores case, as the gate and
/// `contract_path` do (ADR 0059); the owned one doesn't, so a path in a
/// differently cased owned directory counts against the phase. Sorted,
/// each once.
pub(crate) fn owned_violations(paths: &[String], owned: &[String], forbidden: &[String]) -> Vec<String> {
    let within = |path: &str, p: &str| {
        let p = p.trim_end_matches('/');
        path == p || path.strip_prefix(p).is_some_and(|rest| rest.starts_with('/'))
    };
    let mut bad: Vec<String> = paths.iter().filter(|path| forbidden.iter().any(|f| within(&path.to_lowercase(), &f.to_lowercase())) || !owned.iter().any(|o| within(path, o))).cloned().collect();
    bad.sort();
    bad.dedup();
    bad
}

/// The done-when items a report doesn't carry, each compared with its
/// whitespace collapsed (the report's floor check).
pub(crate) fn missing_items(report: &str, done_when: &[DoneWhen]) -> Vec<String> {
    let collapsed = |t: &str| t.split_whitespace().collect::<Vec<_>>().join(" ");
    let report = collapsed(report);
    done_when.iter().filter(|d| !report.contains(&collapsed(&d.item))).map(|d| d.item.clone()).collect()
}

/// `git <args>` in `root`, its stdout without the trailing newline.
fn git(root: &Path, args: &[&str]) -> Result<String> {
    let out = std::process::Command::new("git").args(args).current_dir(root).output().context("running git")?;
    anyhow::ensure!(out.status.success(), "git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

/// Every path `git status` shows: modified, staged, deleted, renamed (both
/// names) and untracked (each file, not its directory).
fn uncommitted(root: &Path) -> Result<Vec<String>> {
    let out = git(root, &["status", "--porcelain", "-z", "--untracked-files=all"])?;
    let mut paths = Vec::new();
    let mut entries = out.split('\0').filter(|e| !e.is_empty());
    while let Some(e) = entries.next() {
        let (status, path) = e.split_at(e.len().min(3));
        paths.push(path.to_string());
        // A rename or copy is followed by its source path.
        if status.starts_with('R') || status.starts_with('C') {
            paths.extend(entries.next().map(String::from));
        }
    }
    Ok(paths)
}

/// The branch HEAD is on; empty when detached.
fn current_branch(root: &Path) -> String {
    git(root, &["symbolic-ref", "--quiet", "--short", "HEAD"]).unwrap_or_default()
}

/// A local branch's head sha, when the branch exists.
fn branch_head(root: &Path, branch: &str) -> Option<String> {
    git(root, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}^{{commit}}")]).ok()
}

/// A commit's parents, in order.
fn parents(root: &Path, sha: &str) -> Result<Vec<String>> {
    Ok(git(root, &["rev-list", "--parents", "-n", "1", sha])?.split_whitespace().skip(1).map(String::from).collect())
}

/// The phase branch `route --plan` cuts.
pub(crate) fn branch_name(plan_id: i64, phase_id: i64) -> String {
    format!("plan/{plan_id}/p{phase_id}")
}

/// Keeps `head` of a phase branch under
/// `refs/agentops/failed/<plan>/p<phase>/<unix-seconds>`, unless a ref
/// there already points at it, and returns the ref.
fn save_head(root: &Path, plan_id: i64, phase_id: i64, head: &str) -> Result<String> {
    let prefix = format!("refs/agentops/failed/{plan_id}/p{phase_id}");
    if let Some(r) = git(root, &["for-each-ref", "--format=%(refname)", "--points-at", head, &prefix])?.lines().next() {
        return Ok(r.to_string());
    }
    let secs = crate::recall_eval::unix_secs();
    let mut name = format!("{prefix}/{secs}");
    for n in 2.. {
        if git(root, &["rev-parse", "--verify", "--quiet", &name]).is_err() {
            break;
        }
        name = format!("{prefix}/{secs}-{n}");
    }
    git(root, &["update-ref", &name, head])?;
    Ok(name)
}

/// The phase a run started, kept in the checkout while it runs, so a later
/// run can tell its own dead run's phase from one started elsewhere.
#[derive(Debug, Serialize, Deserialize)]
struct RunMarker {
    plan_id: i64,
    phase_id: i64,
    pid: u32,
    started: u64,
}

/// One marker per plan, so a run of one plan never touches another's.
fn marker_path(root: &Path, plan_id: i64) -> PathBuf {
    root.join(format!(".context/agentops-route-plan-{plan_id}.json"))
}

fn read_marker(root: &Path, plan_id: i64) -> Option<RunMarker> {
    serde_json::from_str(&std::fs::read_to_string(marker_path(root, plan_id)).ok()?).ok()
}

fn write_marker(root: &Path, plan_id: i64, phase_id: i64) -> Result<()> {
    std::fs::create_dir_all(root.join(".context"))?;
    let marker = RunMarker { plan_id, phase_id, pid: std::process::id(), started: crate::recall_eval::unix_secs() };
    crate::handoff_cmd::write_atomic(&marker_path(root, plan_id), &serde_json::to_vec(&marker)?)
}

fn remove_marker(root: &Path, plan_id: i64) {
    let _ = std::fs::remove_file(marker_path(root, plan_id));
}

/// The in_review move's error, carrying the report and head, so the
/// failure path can tell a move that committed after all (it re-reads the
/// phase in review with this report) from one that didn't.
#[derive(Debug)]
struct InReviewMove {
    report: String,
    head: String,
    error: anyhow::Error,
}

impl std::fmt::Display for InReviewMove {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "moving the phase to in_review failed: {:#}", self.error)
    }
}

impl std::error::Error for InReviewMove {}

/// The "changed under the run" failure: the phase is failed even when it
/// is no longer running (someone moved it to in_review).
#[derive(Debug)]
struct ChangedUnderRun(String);

impl std::fmt::Display for ChangedUnderRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ChangedUnderRun {}

/// How a phase run ended. A refusal before the phase started is an `Err`
/// instead; it changed nothing, except that a phase this checkout's dead
/// run left running may have been failed first (the run says so).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Ended {
    InReview { phase_id: i64, head: String },
    Failed { phase_id: i64, why: String },
}

/// Runs one phase: the router's pieces, plus the repo and its plan store.
pub(crate) struct Executor<'a> {
    pub(crate) root: &'a Path,
    pub(crate) store: &'a mut dyn PlanStore,
    pub(crate) driver: &'a mut dyn AgentDriver,
    pub(crate) handoffs: &'a mut dyn Handoffs,
    pub(crate) clock: &'a mut dyn Clock,
    pub(crate) notifier: &'a mut dyn Notifier,
    pub(crate) settings: Settings,
}

impl Executor<'_> {
    /// Runs phase `want`, or the plan's first phase that isn't done, to
    /// in_review or failed, starting the worker on `agent`. `base` is the
    /// branch the phase branch is cut from and HEAD must be on.
    pub(crate) fn run(&mut self, plan_id: i64, want: Option<i64>, base: &str, agent: Agent) -> Result<Ended> {
        // Before any change.
        let dirty = uncommitted(self.root)?;
        anyhow::ensure!(dirty.is_empty(), "the working tree isn't clean (untracked files count): {}; commit or remove them first", dirty.join(", "));
        let on = current_branch(self.root);
        anyhow::ensure!(on == base, "HEAD is on {}, not the base branch {base}; check out {base} first", if on.is_empty() { "a detached commit" } else { &on });
        self.recover(plan_id)?;
        let plan = self.store.plan(plan_id)?;
        let (_, phase) = match want {
            Some(id) => {
                let (m, p) = plan.phase(id).with_context(|| format!("no phase {id} in plan {plan_id}"))?;
                anyhow::ensure!(matches!(p.status, PhaseStatus::Pending | PhaseStatus::Failed | PhaseStatus::InReview), "phase {id} is {}; only a pending, failed or in-review phase runs", p.status.as_db_str());
                (m, p)
            }
            None => {
                let (m, p) = plan.phases().into_iter().find(|(_, p)| p.status != PhaseStatus::Done).with_context(|| format!("every phase of plan {plan_id} is done"))?;
                anyhow::ensure!(p.status != PhaseStatus::InReview, "phase {} is in review: merge it with --merge {0}, or send it back with --phase {0}", p.id);
                anyhow::ensure!(p.status != PhaseStatus::Running, "phase {} is running (started elsewhere or by hand); finish it there, or fail it first", p.id);
                (m, p)
            }
        };
        let phase = phase.clone();
        for (_, p) in plan.phases() {
            self.moved(p, None, p.status);
        }
        let base_head = branch_head(self.root, base).with_context(|| format!("no base branch {base}"))?;
        let branch = branch_name(plan_id, phase.id);
        let exists = branch_head(self.root, &branch).is_some();
        let base_sha = match phase.status {
            PhaseStatus::Pending => {
                anyhow::ensure!(!exists, "phase {} is pending, but branch {branch} already exists; delete it first", phase.id);
                base_head
            }
            // A send-back reuses its branch and base.
            PhaseStatus::InReview => {
                anyhow::ensure!(exists, "phase {} is in review, but branch {branch} is gone", phase.id);
                phase.base_sha.clone().with_context(|| format!("phase {} has no recorded base_sha to continue from", phase.id))?
            }
            _ => base_head,
        };
        // The marker goes first, so no crash leaves a running phase that
        // recovery can't name.
        write_marker(self.root, plan_id, phase.id)?;
        let rev = match self.store.set_status(plan_id, phase.id, json!({ "status": "running", "base_sha": base_sha })) {
            Ok(rev) => rev,
            // A refusal (409 included: running -> running is always one)
            // changed nothing, and is never taken for a lost reply.
            Err(e) if !self.store.lost_reply(&e) => {
                remove_marker(self.root, plan_id);
                return Err(e);
            }
            // The start may have committed with its reply lost: go on if so.
            Err(e) => match self.store.plan(plan_id) {
                Ok(now) => match now.phase(phase.id).filter(|(_, p)| p.status == PhaseStatus::Running && p.base_sha.as_deref() == Some(base_sha.as_str())).map(|(m, _)| m.rev) {
                    Some(rev) => {
                        self.notifier.notify(&format!("the start's reply was lost ({e:#}), but phase {} is running from {base_sha}; going on", phase.id));
                        rev
                    }
                    None => {
                        remove_marker(self.root, plan_id);
                        return Err(e);
                    }
                },
                // Unknown: the marker stays, so a later run can recover it.
                Err(r) => return Err(e.context(format!("the start's reply was lost, and re-reading the plan failed too ({r:#}); the run marker stays, so the next run fails phase {} if it is running", phase.id))),
            },
        };
        self.moved(&phase, Some(phase.status), PhaseStatus::Running);

        // From here every exit restores HEAD and fails the phase unless it
        // reached in_review.
        let mut saved = None;
        let worked = match self.enter(plan_id, &phase, &branch, &base_sha) {
            Ok(s) => {
                saved = s;
                match std::panic::catch_unwind(AssertUnwindSafe(|| self.work(plan_id, &phase, &branch, &base_sha, rev, agent))) {
                    Ok(result) => result,
                    Err(panic) => Err(anyhow!("the executor panicked: {}", panic.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| panic.downcast_ref::<String>().cloned()).unwrap_or_default())),
                }
            }
            Err(e) => Err(e),
        };
        let restored = self.restore(base, phase.id);
        let ended = match worked {
            Ok(head) => {
                if let Err(e) = restored {
                    self.notifier.notify(&format!("{e:#}"));
                }
                Ended::InReview { phase_id: phase.id, head }
            }
            Err(e) => {
                let forced = e.downcast_ref::<ChangedUnderRun>().is_some();
                let moved = e.downcast_ref::<InReviewMove>().map(|m| (m.report.clone(), m.head.clone()));
                let now = self.store.plan(plan_id).ok().and_then(|now| now.phase(phase.id).map(|(_, p)| (p.status, p.result.clone())));
                match (now, moved) {
                    // The in_review move committed after all: in review.
                    (Some((PhaseStatus::InReview, Some(stored))), Some((report, head))) if !forced && stored == report => {
                        if let Err(r) = restored {
                            self.notifier.notify(&format!("{r:#}"));
                        }
                        self.notifier.notify(&format!("phase {} is in review with the report after all ({e:#})", phase.id));
                        self.awaiting_merge(plan_id, &phase, &head);
                        Ended::InReview { phase_id: phase.id, head }
                    }
                    (now, _) => {
                        let mut why = format!("{e:#}");
                        if let Err(r) = restored {
                            why += &format!("\n\n{r:#}");
                        }
                        if let Some(r) = &saved {
                            why += &format!("\n\nThe head {branch} had before this run is saved at {r}.");
                        }
                        // Fail it only while it is running (or for a change
                        // under the run).
                        let status = now.map(|(s, _)| s);
                        let failing = matches!(status, Some(PhaseStatus::Running) | None) || (forced && status == Some(PhaseStatus::InReview));
                        // Kept for a rerun, which recreates the branch from the base.
                        if let Some(head) = branch_head(self.root, &branch).filter(|h| *h != base_sha) {
                            match save_head(self.root, plan_id, phase.id, &head) {
                                Ok(r) if failing => why += &format!("\n\nThis run's branch head {head} is saved at {r}. A rerun (`agentops route --plan {plan_id} --phase {}`) recreates {branch} from the base; take the old work from that ref.", phase.id),
                                Ok(r) => why += &format!("\n\nThis run's branch head {head} is saved at {r}."),
                                Err(s) => why += &format!("\n\nSaving this run's branch head {head} failed ({s:#}); keep it by hand before anything recreates {branch}."),
                            }
                        }
                        if failing {
                            if !self.fail(plan_id, phase.id, &why) {
                                // Still running: the marker stays for the next run's recovery.
                                return Ok(Ended::Failed { phase_id: phase.id, why: format!("{why}\n\nMoving phase {} to failed failed too; the run marker stays, so the next run fails it.", phase.id) });
                            }
                            self.moved(&phase, Some(status.unwrap_or(PhaseStatus::Running)), PhaseStatus::Failed);
                        } else if let Some(status) = status {
                            why += &format!("\n\nPhase {} is {} now, so it was left as is.", phase.id, status.as_db_str());
                            self.notifier.notify(&format!("phase {} is {}, so it wasn't failed", phase.id, status.as_db_str()));
                            // The pane still shows it running: show where it is, and what waits.
                            match branch_head(self.root, &branch).filter(|_| status == PhaseStatus::InReview) {
                                Some(head) => {
                                    why += &format!(" It waits for {}.", merge_wait(plan_id, phase.id, &head));
                                    self.awaiting_merge(plan_id, &phase, &head)
                                }
                                None => self.moved(&phase, Some(PhaseStatus::Running), status),
                            }
                        }
                        Ended::Failed { phase_id: phase.id, why }
                    }
                }
            }
        };
        remove_marker(self.root, plan_id);
        Ok(ended)
    }

    /// Moves a phase to failed with `why` as its result; whether it moved.
    fn fail(&mut self, plan_id: i64, phase_id: i64, why: &str) -> bool {
        match self.store.set_status(plan_id, phase_id, json!({ "status": "failed", "result": format!("Phase failed (agentops route --plan): {why}") })) {
            Ok(_) => true,
            Err(m) => {
                self.notifier.notify(&format!("couldn't mark phase {phase_id} failed: {m:#}"));
                false
            }
        }
    }

    /// Fails the phase this checkout's dead run left running, named by its
    /// marker with a dead pid, and leaves any other running phase alone.
    /// The caller holds the route lock.
    fn recover(&mut self, plan_id: i64) -> Result<()> {
        let dead = read_marker(self.root, plan_id).filter(|m| m.plan_id == plan_id && !super::cmd::pid_alive(m.pid));
        for (_, p) in self.store.plan(plan_id)?.phases().into_iter().filter(|(_, p)| p.status == PhaseStatus::Running) {
            if dead.as_ref().is_some_and(|m| m.phase_id == p.id) {
                let why = "the run in this checkout that started it ended without finishing it (its pid is gone), so it was failed before the next run";
                self.store.set_status(plan_id, p.id, json!({ "status": "failed", "result": format!("Phase failed (agentops route --plan): {why}.") }))?;
                self.notifier.notify(&format!("phase {} was left running: {why}", p.id));
                self.moved(p, Some(PhaseStatus::Running), PhaseStatus::Failed);
            } else {
                self.notifier.notify(&format!("phase {} is running and wasn't started by a dead run in this checkout; leaving it", p.id));
            }
        }
        if dead.is_some() {
            remove_marker(self.root, plan_id);
        }
        Ok(())
    }

    /// Puts HEAD on the phase branch: the existing one for a send-back;
    /// else cut from `base_sha`, after saving an existing branch's head
    /// that differs from it. Returns that ref.
    fn enter(&mut self, plan_id: i64, phase: &PhaseView, branch: &str, base_sha: &str) -> Result<Option<String>> {
        if phase.status == PhaseStatus::InReview {
            git(self.root, &["checkout", "-q", branch])?;
            return Ok(None);
        }
        let saved = match branch_head(self.root, branch).filter(|h| h != base_sha) {
            Some(old) => {
                let r = save_head(self.root, plan_id, phase.id, &old)?;
                self.notifier.notify(&format!("{branch}'s old head {old} is saved at {r}; the branch is recreated from {base_sha}"));
                Some(r)
            }
            None => None,
        };
        git(self.root, &["checkout", "-q", "-B", branch, base_sha])?;
        Ok(saved)
    }

    /// The worker's part, on the phase branch: its handoff, the router,
    /// then the checks. Returns the branch head; an `Err` fails the phase
    /// with its text.
    fn work(&mut self, plan_id: i64, phase: &PhaseView, branch: &str, base_sha: &str, rev: i64, agent: Agent) -> Result<String> {
        let c = &phase.contract;
        // Not retried: a retry would mint a second receipt under a new
        // from_session. A later failed -> running hands off afresh.
        let handed = self.store.hand_off(plan_id, phase.id, agent).map_err(|e| anyhow!("the plan handoff failed: {e:#}. It isn't retried, so a first receipt may be left unbound (an unbound plan receipt is inert); a restart hands off afresh"))?;
        let prompt = format!("{}\n\nWhen the phase is finished, end your final message, the phase report, with a line that says only DONE.", handed.guide.trim_end());
        let (root, owned) = (self.root.to_path_buf(), c.owned_paths.clone());
        let mut grant = |session: &str| crate::gate_cmd::grant_worker_scope(&root, session, &owned);
        let task = format!("plan {plan_id} phase {} ({}), on branch {branch}", phase.id, phase.title);
        let (exit, report) = Router { driver: &mut *self.driver, handoffs: &mut *self.handoffs, clock: &mut *self.clock, notifier: &mut *self.notifier, settings: self.settings.clone(), task }.run_with(agent, Some(Start { prompt, receipt: handed.receipt }), &mut grant);
        anyhow::ensure!(exit == Exit::Done, "the worker stopped without finishing ({exit:?})");

        let now = self.store.plan(plan_id)?;
        let (m, p) = now.phase(phase.id).with_context(|| format!("phase {} is gone from plan {plan_id}", phase.id))?;
        if p.status != PhaseStatus::Running || m.rev != rev {
            return Err(ChangedUnderRun(format!("phase {} changed under the run: it is {} at milestone rev {}, and it started running at rev {rev}", phase.id, p.status.as_db_str(), m.rev)).into());
        }
        let on = current_branch(self.root);
        anyhow::ensure!(on == branch, "the worker left HEAD on {}, not {branch}", if on.is_empty() { "a detached commit" } else { &on });
        let head = git(self.root, &["rev-parse", "HEAD"])?;
        let left = uncommitted(self.root)?;
        let mut paths: Vec<String> = git(self.root, &["diff", "--name-only", "--no-renames", "-z", &format!("{base_sha}...{head}")])?.split('\0').filter(|p| !p.is_empty()).map(String::from).collect();
        paths.extend(left.iter().cloned());
        let bad = owned_violations(&paths, &c.owned_paths, &c.forbidden_paths);
        anyhow::ensure!(bad.is_empty(), "changed paths outside the owned paths, or in forbidden ones:\n{}\nHave a worker fix these paths: rerun with `agentops route --plan {plan_id} --phase {}`. The rerun recreates {branch} from the base; this run's head is kept under a ref named below, if the save works.", bad.iter().map(|p| format!("- {p}")).collect::<Vec<_>>().join("\n"), phase.id);
        anyhow::ensure!(left.is_empty(), "the worker left uncommitted changes, which a merge wouldn't carry:\n{}", left.iter().map(|p| format!("- {p}")).collect::<Vec<_>>().join("\n"));
        let missing = missing_items(&report, &c.done_when);
        anyhow::ensure!(missing.is_empty(), "report incomplete: the final message doesn't carry these done-when items:\n{}\n\nThe final message:\n{report}", missing.iter().map(|i| format!("- {i}")).collect::<Vec<_>>().join("\n"));
        if let Err(e) = self.store.set_status(plan_id, phase.id, json!({ "status": "in_review", "result": report })) {
            // A lost reply may hide a move that committed: never fail over
            // it. A refusal isn't re-read here (the failure path still is).
            let landed = self.store.lost_reply(&e) && self.store.plan(plan_id).ok().is_some_and(|now| now.phase(phase.id).is_some_and(|(_, p)| p.status == PhaseStatus::InReview && p.result.as_deref() == Some(report.as_str())));
            if !landed {
                return Err(InReviewMove { report, head, error: e }.into());
            }
            self.notifier.notify(&format!("the in_review move's reply was lost ({e:#}), but phase {} is in review with the report", phase.id));
        }
        self.awaiting_merge(plan_id, phase, &head);
        Ok(head)
    }

    fn moved(&mut self, phase: &PhaseView, from: Option<PhaseStatus>, to: PhaseStatus) {
        self.notifier.event(&RouteEvent::PhaseStatus { phase_id: phase.id, title: phase.title.clone(), from, to });
    }

    /// The phase is in review: its merge waits for the author's approval.
    fn awaiting_merge(&mut self, plan_id: i64, phase: &PhaseView, head: &str) {
        self.moved(phase, Some(PhaseStatus::Running), PhaseStatus::InReview);
        self.notifier.event(&RouteEvent::AwaitingApproval { phase_id: phase.id, what: merge_wait(plan_id, phase.id, head) });
    }

    /// Puts HEAD back on `base`. Anything the worker left uncommitted is
    /// stashed first, so the checkout can't fail on it or carry it over.
    fn restore(&mut self, base: &str, phase_id: i64) -> Result<()> {
        if !uncommitted(self.root)?.is_empty() {
            git(self.root, &["stash", "push", "--include-untracked", "-m", &format!("agentops route --plan: phase {phase_id}'s uncommitted changes")])?;
            self.notifier.notify(&format!("stashed phase {phase_id}'s uncommitted changes (`git stash list`)"));
        }
        git(self.root, &["checkout", "-q", base]).map(|_| ()).with_context(|| format!("couldn't put HEAD back on {base}"))
    }
}

/// What an in-review phase waits for: the merge of its branch at `head`
/// (shown short), and the author's next step. The plan pane shows it, and
/// `route --plan` prints it once the screen is gone.
pub(crate) fn merge_wait(plan_id: i64, phase_id: i64, head: &str) -> String {
    format!("the merge of {} at {}: present it (get_plan with merge_phase), have the author accept it, then `agentops route --plan {plan_id} --merge {phase_id}`", branch_name(plan_id, phase_id), &head[..head.len().min(12)])
}

/// Merges an in-review phase whose merge the author approved, and moves it
/// to done (`route --plan <id> --merge <phase>`). Refused on a dirty tree,
/// a missing base branch, HEAD off it, a base head other than the phase's
/// base_sha (no rebase: it would void the approval), or a branch head
/// other than merge_approved_sha. A merge whose parents aren't base_sha
/// and the head is undone, as is a failed one: the base is reset to its
/// prior head and the phase stays in review. When the merge has landed
/// but the done move failed, the base keeps it, and the next call sees the
/// landed merge (its parents and its tree) and retries only the done move.
/// An `Err` changed nothing on the base.
pub(crate) fn merge_phase(root: &Path, store: &mut dyn PlanStore, plan_id: i64, phase_id: i64, base: &str) -> Result<Merged> {
    let plan = store.plan(plan_id)?;
    let (_, p) = plan.phase(phase_id).with_context(|| format!("no phase {phase_id} in plan {plan_id}"))?;
    anyhow::ensure!(p.status == PhaseStatus::InReview, "phase {phase_id} is {}; only an in-review phase merges", p.status.as_db_str());
    let approved = p.merge_approved_sha.clone().with_context(|| format!("phase {phase_id} has no merge approval: present its merge rendering (get_plan with merge_phase) and have the author accept it"))?;
    let base_sha = p.base_sha.clone().with_context(|| format!("phase {phase_id} has no recorded base_sha"))?;
    let dirty = uncommitted(root)?;
    anyhow::ensure!(dirty.is_empty(), "the working tree isn't clean (untracked files count): {}", dirty.join(", "));
    let base_head = branch_head(root, base).with_context(|| format!("no base branch {base}"))?;
    let on = current_branch(root);
    anyhow::ensure!(on == base, "HEAD is on {}, not the base branch {base}; check out {base} first", if on.is_empty() { "a detached commit" } else { &on });
    let done = |store: &mut dyn PlanStore, merged: &str| match store.set_status(plan_id, phase_id, json!({ "status": "done", "head_sha": approved, "merged_sha": merged })) {
        Ok(_) => Merged::Done { merged: merged.to_string() },
        Err(e) => Merged::Landed { merged: merged.to_string(), why: format!("the merge {merged} is on {base}, but moving phase {phase_id} to done failed ({e:#}); {base} keeps the merge and the phase stays in review. Run --merge {phase_id} again to retry only the done move") },
    };
    if base_head != base_sha {
        // An earlier --merge landed and only its done move failed: the base
        // head is that merge, by its parents and by its tree.
        let landed = parents(root, &base_head)? == [base_sha.clone(), approved.clone()] && tree_of(root, &base_head)? == merged_tree(root, &base_sha, &approved)?;
        anyhow::ensure!(landed, "{base} moved: its head is {base_head}, not phase {phase_id}'s base_sha {base_sha}, nor a clean merge of the approved head into it. A rebase would void the merge approval; nothing was merged");
        return Ok(done(store, &base_head));
    }
    let branch = branch_name(plan_id, phase_id);
    let head = branch_head(root, &branch).with_context(|| format!("no branch {branch}"))?;
    anyhow::ensure!(head == approved, "{branch}'s head is {head}, but the approved head is {approved}; nothing was merged. Present the merge again for the new head");
    let undo = |why: String| -> anyhow::Error {
        let _ = git(root, &["merge", "--abort"]);
        match git(root, &["reset", "-q", "--hard", &base_sha]) {
            Ok(_) => anyhow!("{why}; {base} is reset to {base_sha} and phase {phase_id} stays in review"),
            Err(e) => anyhow!("{why}; resetting {base} to {base_sha} failed too ({e:#}), so reset it by hand; phase {phase_id} stays in review"),
        }
    };
    let title = format!("Merge {branch}: {}", p.title);
    if let Err(e) = git(root, &["merge", "--no-ff", "-q", "-m", &title, &branch]) {
        return Err(undo(format!("git merge failed ({e:#})")));
    }
    let merged = git(root, &["rev-parse", "HEAD"])?;
    let got = parents(root, &merged)?;
    if got != [base_sha.clone(), head.clone()] {
        return Err(undo(format!("the merge {merged}'s parents are {got:?}, not base_sha {base_sha} and head {head}")));
    }
    let expected = merged_tree(root, &base_sha, &head);
    if expected.as_ref().ok() != Some(&tree_of(root, &merged)?) {
        return Err(undo(format!("the merge {merged}'s tree isn't the clean merge of base_sha {base_sha} and head {head} ({})", expected.map_or_else(|e| format!("{e:#}"), |t| format!("expected tree {t}")))));
    }
    // A failed done move doesn't reset: the merge stands, and the next
    // --merge retries only the move.
    Ok(done(store, &merged))
}

/// How a `--merge` ended once it merged: done, or landed with the done
/// move still to retry.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Merged {
    Done { merged: String },
    Landed { merged: String, why: String },
}

/// A commit's tree.
fn tree_of(root: &Path, sha: &str) -> Result<String> {
    git(root, &["rev-parse", &format!("{sha}^{{tree}}")])
}

/// The tree a clean merge of `a` and `b` gives (`git merge-tree
/// --write-tree`, git 2.38+); an `Err` on a conflict.
fn merged_tree(root: &Path, a: &str, b: &str) -> Result<String> {
    Ok(git(root, &["merge-tree", "--write-tree", a, b])?.lines().next().unwrap_or_default().to_string())
}

/// The branch a plan run cuts from when `--base` isn't given: the remote's
/// default branch, else `init.defaultBranch`, else `main`.
pub(crate) fn default_base(root: &Path) -> String {
    git(root, &["symbolic-ref", "--quiet", "--short", "refs/remotes/origin/HEAD"])
        .ok()
        .and_then(|r| r.strip_prefix("origin/").map(String::from))
        .or_else(|| git(root, &["config", "init.defaultBranch"]).ok().filter(|b| !b.is_empty()))
        .unwrap_or_else(|| "main".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::tests::{done, fakes, limit, settings, turn, FakeAgent, Notes};
    use crate::router::{Session, TurnOutcome, TurnProfile};
    use agentops_mcp::plans;

    fn sh(dir: &Path, args: &[&str]) -> String {
        git(dir, args).unwrap()
    }

    /// A temp git repo on `main` (gotcha 54248: `-b main`, a local
    /// identity) whose store holds an approved one-milestone plan of
    /// `phases` phases; phase i owns `src/p<i>` and has one done-when row,
    /// `p<i> works`.
    struct Repo {
        dir: tempfile::TempDir,
        plan: i64,
        phases: Vec<i64>,
    }

    impl Repo {
        fn new(phases: usize, approve: bool) -> Repo {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            sh(root, &["init", "-q", "-b", "main"]);
            for (k, v) in [("user.name", "t"), ("user.email", "t@t"), ("commit.gpgsign", "false")] {
                sh(root, &["config", k, v]);
            }
            std::fs::write(root.join(".gitignore"), ".context/\n").unwrap();
            std::fs::write(root.join("README.md"), "base\n").unwrap();
            sh(root, &["add", "-A"]);
            sh(root, &["commit", "-q", "-m", "base"]);
            let store = agentops_mcp::open_store(root).unwrap();
            let repo = agentops_mcp::repo_name(root);
            let list: Vec<Value> = (1..=phases).map(|i| json!({ "title": format!("Phase {i}"), "contract": { "goal": format!("build p{i}"), "done_when": [{ "item": format!("p{i} works"), "proof": "a test" }], "owned_paths": [format!("src/p{i}")], "forbidden_paths": [format!("src/p{i}/secret")], "risk": "low" } })).collect();
            let plan = plans::create(store.as_ref(), &repo, &json!({ "title": "SPM", "milestones": [{ "title": "M", "phases": list }] })).unwrap();
            let m = &plan.milestones[0];
            if approve {
                plans::approve(store.as_ref(), &repo, plan.id, &[(m.id, m.rev)], "me", None, &plans::render(&plan, None)).unwrap();
            }
            Repo { plan: plan.id, phases: m.phases.iter().map(|p| p.id).collect(), dir }
        }

        fn root(&self) -> &Path {
            self.dir.path()
        }

        fn phase(&self, id: i64) -> agentops_graph::Phase {
            stored(self.root(), self.plan, id)
        }

        fn rev(&self) -> i64 {
            StorePlans { root: self.root().into() }.plan(self.plan).unwrap().milestones[0].rev
        }

        /// Approves phase `id`'s merge at `head` through its rendering, as
        /// the gate does.
        fn approve_merge(&self, id: i64, head: &str) {
            let store = agentops_mcp::open_store(self.root()).unwrap();
            let repo = agentops_mcp::repo_name(self.root());
            let plan = plans::get(store.as_ref(), &repo, self.plan).unwrap();
            let marker = plans::MergeMarker { plan_id: self.plan, phase_id: id, head_sha: head.into(), base_branch: "main".into() };
            plans::approve_merge(store.as_ref(), &repo, &marker, "me", &plans::render_merge(&plan, id, head, "main").unwrap()).unwrap();
        }

        fn head(&self, rev: &str) -> String {
            sh(self.root(), &["rev-parse", rev])
        }
    }

    /// Phase `id` of `plan` as the store holds it.
    fn stored(root: &Path, plan: i64, id: i64) -> agentops_graph::Phase {
        let store = agentops_mcp::open_store(root).unwrap();
        plans::get(store.as_ref(), &agentops_mcp::repo_name(root), plan).unwrap().milestones.into_iter().flat_map(|m| m.phases).find(|p| p.id == id).unwrap()
    }

    /// Writes and commits `path` in `root`.
    fn commit(root: &Path, path: &str) {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, format!("{path} at {}\n", crate::recall_eval::unix_secs())).unwrap();
        sh(root, &["add", path]);
        sh(root, &["commit", "-q", "-m", &format!("add {path}")]);
    }

    /// A report carrying each item.
    fn report(items: &[&str]) -> TurnOutcome {
        done(&format!("# Phase report\n\n| Done when | Proof |\n| --- | --- |\n{}", items.iter().map(|i| format!("| {i} | a test: ok |\n")).collect::<String>()))
    }

    type Act<'a> = Box<dyn FnMut(&Path, Agent, &str) + 'a>;

    /// The fake worker: `FakeAgent`'s scripted turns, with `act` doing the
    /// worker's git work inside each turn's `on_session`, after the
    /// executor's part of it. Records each prompt, and each session that
    /// had an owned-only scope by then.
    struct Worker<'a> {
        inner: FakeAgent,
        root: PathBuf,
        act: Act<'a>,
        prompts: Vec<(Agent, String)>,
        scoped: Vec<(String, Vec<String>)>,
    }

    impl AgentDriver for Worker<'_> {
        fn run_turn(&mut self, agent: Agent, session: &Session, prompt: &str, profile: &TurnProfile, on_session: &mut dyn FnMut(&str) -> Result<()>) -> Result<TurnOutcome> {
            self.prompts.push((agent, prompt.to_string()));
            let (root, act, scoped) = (&self.root, &mut self.act, &mut self.scoped);
            self.inner.run_turn(agent, session, prompt, profile, &mut |id| {
                on_session(id)?;
                if let Some(plan) = crate::gate_cmd::read_plan(root, id)?.filter(|p| p.scope.owned_only) {
                    scoped.push((id.to_string(), plan.scope.paths));
                }
                act(root, agent, id);
                Ok(())
            })
        }
    }

    fn worker<'a>(r: &Repo, claude: Vec<TurnOutcome>, codex: Vec<TurnOutcome>, act: Act<'a>) -> Worker<'a> {
        Worker { inner: fakes(claude, codex).0, root: r.root().into(), act, prompts: Vec::new(), scoped: Vec::new() }
    }

    /// One `route --plan` run on the fakes, starting on Claude Code.
    fn run_on(r: &Repo, w: &mut Worker, handoffs: &mut dyn Handoffs, store: &mut dyn PlanStore, want: Option<i64>) -> Result<Ended> {
        let (_, _, mut clock) = fakes(vec![], vec![]);
        let mut notes = Notes::default();
        Executor { root: r.root(), store, driver: w, handoffs, clock: &mut clock, notifier: &mut notes, settings: settings() }.run(r.plan, want, "main", Agent::ClaudeCode)
    }

    /// `run_on` for plan `plan_id`, keeping the notifier's lines.
    fn run_noted(r: &Repo, w: &mut Worker, store: &mut dyn PlanStore, plan_id: i64, notes: &mut Notes) -> Result<Ended> {
        let (_, _, mut clock) = fakes(vec![], vec![]);
        Executor { root: r.root(), store, driver: w, handoffs: &mut fakes(vec![], vec![]).1, clock: &mut clock, notifier: notes, settings: settings() }.run(plan_id, None, "main", Agent::ClaudeCode)
    }

    fn run(r: &Repo, w: &mut Worker, want: Option<i64>) -> Result<Ended> {
        run_on(r, w, &mut fakes(vec![], vec![]).1, &mut StorePlans { root: r.root().into() }, want)
    }

    fn merge(r: &Repo, id: i64) -> Result<String> {
        match merge_phase(r.root(), &mut StorePlans { root: r.root().into() }, r.plan, id, "main")? {
            Merged::Done { merged } => Ok(merged),
            other => panic!("expected done: {other:?}"),
        }
    }

    /// The refs a rerun saved old phase heads under.
    fn saved_refs(r: &Repo) -> Vec<String> {
        sh(r.root(), &["for-each-ref", "--format=%(refname)", "refs/agentops/failed"]).lines().map(String::from).collect()
    }

    /// The store, failing chosen calls. `lose_in_review` and
    /// `start_then_err` commit their move, then answer it with an error;
    /// `lost` says whether `lost_reply` takes such an error for a lost
    /// reply (true) or a refusal (false). `stale_reads` reads after a lost
    /// in_review move still show the phase running. `fail_failed` refuses
    /// that many moves to failed.
    struct Flaky {
        inner: StorePlans,
        fail_done: u32,
        fail_handoff: bool,
        lose_in_review: bool,
        start_then_err: bool,
        fail_failed: u32,
        stale_reads: u32,
        lost: bool,
        stale_phase: Option<i64>,
    }

    impl Flaky {
        fn new(r: &Repo) -> Flaky {
            Flaky { inner: StorePlans { root: r.root().into() }, fail_done: 0, fail_handoff: false, lose_in_review: false, start_then_err: false, fail_failed: 0, stale_reads: 0, lost: true, stale_phase: None }
        }
    }

    impl PlanStore for Flaky {
        fn plan(&mut self, plan_id: i64) -> Result<PlanView> {
            let mut plan = self.inner.plan(plan_id)?;
            if let Some(id) = self.stale_phase.filter(|_| self.stale_reads > 0) {
                self.stale_reads -= 1;
                for p in plan.milestones.iter_mut().flat_map(|m| m.phases.iter_mut()).filter(|p| p.id == id) {
                    (p.status, p.result) = (PhaseStatus::Running, None);
                }
            }
            Ok(plan)
        }
        fn set_status(&mut self, plan_id: i64, phase_id: i64, args: Value) -> Result<i64> {
            if args["status"] == "done" && self.fail_done > 0 {
                self.fail_done -= 1;
                anyhow::bail!("the store is unreachable");
            }
            if args["status"] == "failed" && self.fail_failed > 0 {
                self.fail_failed -= 1;
                anyhow::bail!("the store is unreachable");
            }
            if args["status"] == "in_review" && self.lose_in_review {
                self.inner.set_status(plan_id, phase_id, args)?;
                self.stale_phase = Some(phase_id);
                anyhow::bail!("connection reset while reading the reply");
            }
            if args["status"] == "running" && self.start_then_err {
                self.inner.set_status(plan_id, phase_id, args)?;
                anyhow::bail!("connection reset while reading the reply");
            }
            self.inner.set_status(plan_id, phase_id, args)
        }
        fn lost_reply(&self, _e: &anyhow::Error) -> bool {
            self.lost
        }
        fn hand_off(&mut self, plan_id: i64, phase_id: i64, to: Agent) -> Result<agentops_mcp::handoff::HandedOff> {
            if self.fail_handoff {
                anyhow::bail!("connection reset");
            }
            self.inner.hand_off(plan_id, phase_id, to)
        }
    }

    /// H4's handoff calls on the temp repo's own store, with no LLM, so a
    /// quota handoff builds its guide for real.
    struct StoreHandoffs {
        path: PathBuf,
    }

    impl Handoffs for StoreHandoffs {
        fn hand_off(&mut self, from_session: &str, from: Agent, to: Agent, trigger: agentops_graph::HandoffTrigger, reason: &str) -> Result<agentops_mcp::handoff::HandedOff> {
            agentops_mcp::handoff::hand_off_as(agentops_mcp::open_store(&self.path)?.as_ref(), &agentops_mcp::repo_name(&self.path), from_session, from.as_str(), to.as_str(), Some(reason), None, trigger)
        }
        fn open_handoff_of(&mut self, session: &str) -> Result<Option<crate::handoff_cmd::OpenHandoff>> {
            crate::handoff_cmd::open_handoff_of(&self.path, Duration::from_secs(5), session)
        }
        fn lost_reply(&self, _e: &anyhow::Error) -> bool {
            false
        }
        fn keep(&mut self, _receipt: &agentops_mcp::handoff::Receipt) -> std::result::Result<(), String> {
            Ok(())
        }
        fn receive(&mut self, receipt_id: i64, to_session: &str, agent: Agent, content_hash: &str) -> Result<crate::handoff_cmd::Received> {
            crate::handoff_cmd::receive_receipt(&self.path, Duration::from_secs(5), receipt_id, to_session, agent.as_str(), content_hash)
        }
        fn drop_pending(&mut self) {}
        fn cancel(&mut self, receipt_id: i64) -> Result<()> {
            crate::handoff_cmd::cancel_receipt(&self.path, Duration::from_secs(5), receipt_id).map(|_| ())
        }
    }

    fn failed_why(e: Ended) -> String {
        match e {
            Ended::Failed { why, .. } => why,
            other => panic!("expected a failure: {other:?}"),
        }
    }

    /// Done-when "A three-phase plan runs end to end with fake agents" and
    /// "The next phase starts from the new base".
    #[test]
    fn three_phases_run_end_to_end_each_on_its_branch_and_each_starts_from_the_merged_base() {
        let r = Repo::new(3, true);
        let mut base_after_merge = r.head("main");
        for (i, &id) in r.phases.iter().enumerate() {
            let n = i + 1;
            let mut w = worker(&r, vec![report(&[&format!("p{n} works")])], vec![], Box::new(move |root, _, _| commit(root, &format!("src/p{n}/lib.rs"))));
            let ended = run(&r, &mut w, None).unwrap();
            let head = match ended {
                Ended::InReview { phase_id, head } if phase_id == id => head,
                other => panic!("phase {n}: {other:?}"),
            };
            assert_eq!(current_branch(r.root()), "main", "HEAD is back on the base");
            let p = r.phase(id);
            assert_eq!(p.status, PhaseStatus::InReview);
            assert_eq!(p.base_sha.as_deref(), Some(base_after_merge.as_str()), "phase {n} starts from the base head after the last merge");
            assert_eq!(r.head(&branch_name(r.plan, id)), head, "its own branch");
            r.approve_merge(id, &head);
            let merged = merge(&r, id).unwrap();
            assert_eq!(parents(r.root(), &merged).unwrap(), [base_after_merge.clone(), head.clone()]);
            let p = r.phase(id);
            assert_eq!((p.status, p.merged_sha.as_deref()), (PhaseStatus::Done, Some(merged.as_str())));
            base_after_merge = merged;
        }
        assert_eq!(r.head("main"), base_after_merge);
        for n in 1..=3 {
            assert!(r.root().join(format!("src/p{n}/lib.rs")).exists(), "phase {n}'s work is merged");
        }
        assert!(run(&r, &mut worker(&r, vec![], vec![], Box::new(|_, _, _| {})), None).unwrap_err().to_string().contains("every phase of plan"));
        assert!(saved_refs(&r).is_empty(), "a pending phase has no old branch, so no ref is saved: {:?}", saved_refs(&r));
    }

    /// The plan events a run sent, one line each.
    fn plan_events(notes: &Notes) -> Vec<String> {
        notes
            .events
            .iter()
            .filter_map(|e| match e {
                RouteEvent::PhaseStatus { phase_id, from, to, .. } => Some(format!("p{phase_id} {} -> {}", from.map(|f| f.as_db_str()).unwrap_or("read"), to.as_db_str())),
                RouteEvent::AwaitingApproval { phase_id, what } => Some(format!("p{phase_id} awaits: {what}")),
                _ => None,
            })
            .collect()
    }

    /// Done-when "A phase left as is updates the pane": the worker stops
    /// without finishing after the phase was moved by hand. The failure
    /// path leaves it as is and sends running -> that status, plus the
    /// merge wait when it is in review. Done-when "A phase left in review
    /// carries the merge hint": the Failed why then says how to merge it,
    /// and the result stored by hand stays as it was.
    #[test]
    fn a_phase_left_as_is_sends_its_status_and_the_merge_wait_when_in_review() {
        for (status, result) in [("in_review", "a report, by hand"), ("failed", "failed by hand")] {
            let r = Repo::new(1, true);
            let id = r.phases[0];
            let (root, plan) = (r.root().to_path_buf(), r.plan);
            let mut w = worker(&r, vec![turn()], vec![], Box::new(move |_, _, _| {
                StorePlans { root: root.clone() }.set_status(plan, id, json!({ "status": status, "result": result })).unwrap();
            }));
            let mut one = settings();
            one.max_turns = 1;
            let mut notes = Notes::default();
            let ended = Executor { root: r.root(), store: &mut StorePlans { root: r.root().into() }, driver: &mut w, handoffs: &mut fakes(vec![], vec![]).1, clock: &mut fakes(vec![], vec![]).2, notifier: &mut notes, settings: one }.run(r.plan, None, "main", Agent::ClaudeCode).unwrap();
            let why = failed_why(ended);
            assert!(why.contains(&format!("is {status} now, so it was left as is")), "{why}");
            assert_eq!(r.phase(id).result.as_deref(), Some(result), "left as is");
            let wait = merge_wait(r.plan, id, &r.head(&branch_name(r.plan, id)));
            assert_eq!(why.contains(&wait), status == "in_review", "{status}: {why}");
            assert!(!r.phase(id).result.unwrap().contains(&wait), "{status}: the stored result is the hand-set one");
            let mut want = vec![format!("p{id} read -> pending"), format!("p{id} pending -> running"), format!("p{id} running -> {status}")];
            if status == "in_review" {
                want.push(format!("p{id} awaits: {wait}"));
            }
            assert_eq!(plan_events(&notes), want, "{status}");
        }
    }

    /// Done-when "A lost reply is told apart from a refusal" (gotcha
    /// 589360): only a remote call can lose a reply, and a remote reply
    /// with an HTTP status is a refusal.
    #[test]
    fn store_plans_takes_only_a_remote_transport_error_for_a_lost_reply() {
        let dir = tempfile::tempdir().unwrap();
        let store = StorePlans { root: dir.path().into() };
        let transport = anyhow!("error sending request for url (https://agentops.example/api/plans/1/phases/2/status): connection reset");
        let refused = anyhow!("POST https://agentops.example/api/plans/1/phases/2/status returned 409: phase 2 is running");
        for e in [&transport, &refused, &anyhow!("the store is locked")] {
            assert!(!store.lost_reply(e), "no remote marker: {e:#}");
        }
        std::fs::create_dir_all(dir.path().join(".context")).unwrap();
        std::fs::write(crate::remote_marker::remote_marker_path(dir.path()), json!({ "server_url": "https://agentops.example", "connection_id": "c1", "api_key": "test" }).to_string()).unwrap();
        assert!(store.lost_reply(&transport), "a transport error may hide a committed move");
        assert!(!store.lost_reply(&refused), "an answered 409 is a refusal");
        assert!(!store.lost_reply(&refused.context("starting phase 2")), "also under context");
    }

    /// The plan pane's events: the plan as first read, each move, and the
    /// merge wait once the phase is in review; a failed run ends in a move
    /// to failed and waits for nothing.
    #[test]
    fn a_run_sends_each_phase_status_change_and_the_merge_wait() {
        let r = Repo::new(2, true);
        let (p1, p2) = (r.phases[0], r.phases[1]);
        let mut w = worker(&r, vec![report(&["p1 works"])], vec![], Box::new(|root, _, _| commit(root, "src/p1/lib.rs")));
        let mut notes = Notes::default();
        let head = match run_noted(&r, &mut w, &mut StorePlans { root: r.root().into() }, r.plan, &mut notes).unwrap() {
            Ended::InReview { head, .. } => head,
            other => panic!("{other:?}"),
        };
        // Done-when "The approval wait outlives the screen": the event
        // carries the helper's text, which `route --plan` prints after it.
        let wait = format!("p{p1} awaits: {}", merge_wait(r.plan, p1, &head));
        assert_eq!(plan_events(&notes), [format!("p{p1} read -> pending"), format!("p{p2} read -> pending"), format!("p{p1} pending -> running"), format!("p{p1} running -> in_review"), wait]);
        let started = notes.events.iter().position(|e| matches!(e, RouteEvent::PhaseStatus { to: PhaseStatus::Running, .. })).unwrap();
        assert!(notes.events[started..].iter().any(|e| matches!(e, RouteEvent::TurnStarted { .. })), "the worker's turns follow the start, so the pane can put its agent on the phase");

        // A send-back that breaks the owned paths fails.
        let mut w = worker(&r, vec![report(&["p1 works"])], vec![], Box::new(|root, _, _| commit(root, "src/elsewhere.rs")));
        let mut notes = Notes::default();
        let ended = Executor { root: r.root(), store: &mut StorePlans { root: r.root().into() }, driver: &mut w, handoffs: &mut fakes(vec![], vec![]).1, clock: &mut fakes(vec![], vec![]).2, notifier: &mut notes, settings: settings() }.run(r.plan, Some(p1), "main", Agent::ClaudeCode).unwrap();
        assert!(matches!(ended, Ended::Failed { .. }));
        assert_eq!(plan_events(&notes), [format!("p{p1} read -> in_review"), format!("p{p2} read -> pending"), format!("p{p1} in_review -> running"), format!("p{p1} running -> failed")]);
    }

    #[test]
    fn owned_violations_cover_new_files_under_an_owned_dir_and_forbidden_beats_owned() {
        let owned = vec!["src/p1".to_string(), "docs/a.md".to_string()];
        let forbidden = vec!["src/p1/secret".to_string()];
        let paths = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(owned_violations(&paths(&["src/p1/new/deep.rs", "src/p1", "docs/a.md"]), &owned, &forbidden).is_empty(), "an owned dir covers new files under it");
        assert_eq!(owned_violations(&paths(&["src/p1/secret/key.rs", "src/p1/secret"]), &owned, &forbidden), paths(&["src/p1/secret", "src/p1/secret/key.rs"]), "forbidden beats owned");
        assert_eq!(owned_violations(&paths(&["src/p10/x.rs", "docs/a.md.bak", "src/p2.rs", "src/p2.rs"]), &owned, &forbidden), paths(&["docs/a.md.bak", "src/p10/x.rs", "src/p2.rs"]), "a prefix isn't a parent; each path once");
        assert!(owned_violations(&paths(&["src/p1/x.rs"]), &["src/p1/".to_string()], &[]).is_empty(), "a trailing slash is a directory");
        assert_eq!(owned_violations(&paths(&["src/p1/Secret/x.rs", "src/p1/SECRET"]), &owned, &forbidden), paths(&["src/p1/SECRET", "src/p1/Secret/x.rs"]), "forbidden ignores case");
        assert_eq!(owned_violations(&paths(&["SRC/p1/x.rs"]), &owned, &[]), paths(&["SRC/p1/x.rs"]), "owned doesn't");
    }

    /// Done-when "A commit outside owned paths fails its phase", in the
    /// harness: a committed file outside owned_paths, a forbidden one, and
    /// an uncommitted one outside them all count.
    #[test]
    fn a_commit_outside_owned_paths_fails_its_phase_and_lists_the_paths() {
        let r = Repo::new(1, true);
        let id = r.phases[0];
        let mut w = worker(&r, vec![report(&["p1 works"])], vec![], Box::new(|root, _, _| {
            commit(root, "src/p1/lib.rs");
            commit(root, "src/elsewhere.rs");
            commit(root, "src/p1/secret/key.rs");
            std::fs::write(root.join("notes.txt"), "uncommitted").unwrap();
        }));
        let why = failed_why(run(&r, &mut w, None).unwrap());
        for path in ["- src/elsewhere.rs", "- src/p1/secret/key.rs", "- notes.txt"] {
            assert!(why.contains(path), "{path} listed: {why}");
        }
        assert!(!why.contains("- src/p1/lib.rs") && why.contains("Have a worker fix these paths: rerun with `agentops route --plan"), "{why}");
        assert!(!why.contains("send the phase back"), "a failed phase can't be sent back: {why}");
        let p = r.phase(id);
        assert_eq!(p.status, PhaseStatus::Failed);
        let result = p.result.unwrap();
        assert!(result.contains("src/elsewhere.rs"), "the stored result lists the path");
        assert_eq!(current_branch(r.root()), "main");
        assert!(uncommitted(r.root()).unwrap().is_empty(), "the leftover is stashed, not carried onto the base");

        // M1: the failed head is saved, named in the result, and a rerun
        // that recreates the branch leaves it reachable and intact.
        let refs = saved_refs(&r);
        assert_eq!(refs.len(), 1, "{refs:?}");
        assert!(result.contains(&format!("saved at {}", refs[0])), "{result}");
        let failed_head = r.head(&refs[0]);
        let mut w = worker(&r, vec![report(&["p1 works"])], vec![], Box::new(|root, _, _| commit(root, "src/p1/lib.rs")));
        assert!(matches!(run(&r, &mut w, Some(id)).unwrap(), Ended::InReview { .. }));
        assert_eq!(r.head(&refs[0]), failed_head, "the rerun left the saved ref alone");
        let files = sh(r.root(), &["ls-tree", "-r", "--name-only", &failed_head]);
        assert!(files.contains("src/elsewhere.rs") && files.contains("src/p1/lib.rs"), "the old commits are intact: {files}");
        assert_eq!(saved_refs(&r), refs, "the same head isn't saved twice");
    }

    /// Done-when "A quota handoff mid-phase keeps the phase going" and "The
    /// worker's session gets the scope": a forced quota outcome hands the
    /// worker to Codex through the real store; Codex finishes on the same
    /// branch; its first prompt (the router's takeover prompt) carries the
    /// done-when table and the report instruction; each session had its
    /// owned-only scope before its first turn returned. A refused handoff is
    /// never adopted (gotcha 589360).
    #[test]
    fn a_quota_handoff_mid_phase_keeps_the_phase_going_on_the_same_branch() {
        let r = Repo::new(1, true);
        let id = r.phases[0];
        let mut n = 0;
        let mut w = worker(&r, vec![turn(), limit(Some(1_000_000 + 4 * 3600))], vec![report(&["p1 works"])], Box::new(move |root, agent, _| {
            n += 1;
            commit(root, &format!("src/p1/{}-{n}.rs", agent.as_str()));
        }));
        let ended = run_on(&r, &mut w, &mut StoreHandoffs { path: r.root().into() }, &mut StorePlans { root: r.root().into() }, None).unwrap();
        let head = match ended {
            Ended::InReview { head, .. } => head,
            other => panic!("{other:?}"),
        };
        let files = sh(r.root(), &["ls-tree", "-r", "--name-only", &head]);
        assert!(files.contains("src/p1/claude-code-1.rs") && files.contains("src/p1/codex-3.rs"), "both agents' work is on the branch: {files}");
        let takeover = &w.prompts.iter().find(|(a, _)| *a == Agent::Codex).unwrap().1;
        assert!(takeover.contains("| p1 works | a test |") && takeover.contains(agentops_mcp::handoff::PHASE_REPORT_INSTRUCTION), "the takeover prompt carries the plan guide: {takeover}");
        let sessions: Vec<&str> = w.scoped.iter().map(|(s, _)| s.as_str()).collect();
        let claude = match &w.inner.calls[0].1 {
            Session::New(Some(s)) => s.clone(),
            other => panic!("Claude Code starts on a chosen session: {other:?}"),
        };
        assert!(sessions.contains(&claude.as_str()) && sessions.iter().any(|s| s.starts_with("codex-")), "both sessions were scoped: {sessions:?}");
        assert!(w.scoped.iter().all(|(_, paths)| paths == &vec!["src/p1".to_string()]), "with the phase's owned paths: {:?}", w.scoped);
        assert_eq!(r.phase(id).status, PhaseStatus::InReview);

        // A refused handoff isn't adopted: the phase fails and Codex never runs.
        let r = Repo::new(1, true);
        let mut w = worker(&r, vec![turn(), limit(Some(1_000_000 + 4 * 3600))], vec![report(&["p1 works"])], Box::new(|_, _, _| {}));
        let mut refusing = fakes(vec![], vec![]).1;
        refusing.refuse = true;
        let why = failed_why(run_on(&r, &mut w, &mut refusing, &mut StorePlans { root: r.root().into() }, None).unwrap());
        assert!(why.contains("stopped without finishing"), "{why}");
        assert!(w.prompts.iter().all(|(a, _)| *a == Agent::ClaudeCode), "codex never starts");
        assert_eq!(r.phase(r.phases[0]).status, PhaseStatus::Failed);
    }

    /// Done-when "Nothing merges without approval".
    #[test]
    fn nothing_merges_without_approval_and_a_merge_records_both_shas_and_keeps_the_result() {
        let r = Repo::new(1, true);
        let id = r.phases[0];
        let mut w = worker(&r, vec![report(&["p1 works"])], vec![], Box::new(|root, _, _| commit(root, "src/p1/lib.rs")));
        let Ended::InReview { head, .. } = run(&r, &mut w, None).unwrap() else { panic!("in review") };
        let base_sha = r.phase(id).base_sha.unwrap();
        let unchanged = |why: &str| {
            assert_eq!(r.head("main"), base_sha, "{why}: the base is unchanged");
            assert_eq!(r.phase(id).status, PhaseStatus::InReview, "{why}");
        };
        assert!(merge(&r, id).unwrap_err().to_string().contains("no merge approval"));
        unchanged("no approval");
        r.approve_merge(id, &base_sha);
        assert!(merge(&r, id).unwrap_err().to_string().contains("but the approved head is"));
        unchanged("an older sha");

        r.approve_merge(id, &head);
        commit(r.root(), "README.later.md");
        let moved = r.head("main");
        assert!(merge(&r, id).unwrap_err().to_string().contains("main moved"));
        assert_eq!((r.head("main"), r.phase(id).status), (moved, PhaseStatus::InReview), "a moved base: nothing merged");
        sh(r.root(), &["reset", "-q", "--hard", &base_sha]);

        let result = r.phase(id).result;
        let merged = merge(&r, id).unwrap();
        assert_eq!(parents(r.root(), &merged).unwrap(), [base_sha.clone(), head.clone()]);
        let p = r.phase(id);
        assert_eq!((p.status, p.merge_approved_sha.as_deref(), p.merged_sha.as_deref()), (PhaseStatus::Done, Some(head.as_str()), Some(merged.as_str())));
        assert_eq!(p.result, result, "the stored result is unchanged");
    }

    /// Done-when "A failed done move after a landed merge recovers".
    #[test]
    fn a_failed_done_move_after_a_landed_merge_is_retried_without_a_second_merge() {
        let r = Repo::new(1, true);
        let id = r.phases[0];
        let mut w = worker(&r, vec![report(&["p1 works"])], vec![], Box::new(|root, _, _| commit(root, "src/p1/lib.rs")));
        let Ended::InReview { head, .. } = run(&r, &mut w, None).unwrap() else { panic!("in review") };
        let base_sha = r.phase(id).base_sha.unwrap();
        r.approve_merge(id, &head);
        let mut store = Flaky { fail_done: 1, ..Flaky::new(&r) };
        // S4: its own outcome (exit 3 in `cmd`), not a refusal.
        let Merged::Landed { merged, why } = merge_phase(r.root(), &mut store, r.plan, id, "main").unwrap() else { panic!("landed") };
        assert!(why.contains("keeps the merge") && why.contains("retry only the done move"), "{why}");
        let landed = r.head("main");
        assert_eq!(merged, landed);
        assert_eq!(parents(r.root(), &landed).unwrap(), [base_sha, head.clone()], "the base keeps the merge");
        assert_eq!(r.phase(id).status, PhaseStatus::InReview);
        let commits = sh(r.root(), &["rev-list", "--count", "main"]);

        assert_eq!(merge_phase(r.root(), &mut store, r.plan, id, "main").unwrap(), Merged::Done { merged: landed.clone() });
        assert_eq!(sh(r.root(), &["rev-list", "--count", "main"]), commits, "no second merge commit");
        let p = r.phase(id);
        assert_eq!((p.status, p.merge_approved_sha.as_deref(), p.merged_sha.as_deref()), (PhaseStatus::Done, Some(head.as_str()), Some(landed.as_str())));
    }

    /// Done-when "An unapproved milestone or a dirty tree can't start".
    #[test]
    fn an_unapproved_milestone_or_a_dirty_tree_or_a_head_off_the_base_cant_start() {
        let no_branch = |r: &Repo| assert!(branch_head(r.root(), &branch_name(r.plan, r.phases[0])).is_none(), "no branch created");
        let r = Repo::new(1, false);
        let err = format!("{:#}", run(&r, &mut worker(&r, vec![], vec![], Box::new(|_, _, _| {})), None).unwrap_err());
        assert!(err.contains("isn't approved"), "{err}");
        no_branch(&r);
        assert_eq!(r.phase(r.phases[0]).status, PhaseStatus::Pending);

        let r = Repo::new(1, true);
        std::fs::write(r.root().join("stray.txt"), "untracked").unwrap();
        let err = run(&r, &mut worker(&r, vec![], vec![], Box::new(|_, _, _| {})), None).unwrap_err().to_string();
        assert!(err.contains("isn't clean") && err.contains("stray.txt"), "{err}");
        no_branch(&r);
        assert_eq!(r.phase(r.phases[0]).status, PhaseStatus::Pending);
        std::fs::remove_file(r.root().join("stray.txt")).unwrap();

        sh(r.root(), &["checkout", "-q", "-b", "elsewhere"]);
        let err = run(&r, &mut worker(&r, vec![], vec![], Box::new(|_, _, _| {})), None).unwrap_err().to_string();
        assert!(err.contains("not the base branch main"), "{err}");
        no_branch(&r);
        assert_eq!(r.phase(r.phases[0]).status, PhaseStatus::Pending);
    }

    /// Done-when "The report is stored, and an incomplete one fails".
    #[test]
    fn the_report_is_stored_verbatim_and_an_incomplete_one_fails_listing_the_missing_item() {
        let r = Repo::new(1, true);
        let id = r.phases[0];
        let message = "# Phase report\n\n  The   phase   is done:\n| p1    works | ok |\n\nDONE".to_string();
        let mut w = worker(&r, vec![TurnOutcome { last_message: message.clone(), done: true, ..Default::default() }], vec![], Box::new(|root, _, _| commit(root, "src/p1/lib.rs")));
        assert!(matches!(run(&r, &mut w, None).unwrap(), Ended::InReview { .. }));
        assert_eq!(r.phase(id).result.as_deref(), Some(message.as_str()), "stored byte for byte");

        let r = Repo::new(2, true);
        let id = r.phases[0];
        let mut w = worker(&r, vec![done("# Phase report\n\nAll good, trust me.")], vec![], Box::new(|root, _, _| commit(root, "src/p1/lib.rs")));
        let why = failed_why(run(&r, &mut w, None).unwrap());
        assert!(why.contains("report incomplete") && why.contains("- p1 works"), "{why}");
        let p = r.phase(id);
        assert_eq!(p.status, PhaseStatus::Failed);
        assert!(p.result.unwrap().contains("report incomplete"));
        assert_eq!(missing_items("| p1 works | ok |", &[DoneWhen { item: "p1  works".into(), proof: String::new() }, DoneWhen { item: "p2 works".into(), proof: String::new() }]), vec!["p2 works".to_string()]);
    }

    /// Done-when "A killed run recovers": a phase this checkout's dead run
    /// left running (its run marker names a pid that is gone, and its lock
    /// is stale) is failed by the next run, which then retries it on a
    /// branch recreated from the base, after saving the old head.
    #[test]
    fn a_killed_run_is_failed_by_the_next_run_which_retries_on_a_recreated_branch() {
        let r = Repo::new(1, true);
        let id = r.phases[0];
        let base = r.head("main");
        StorePlans { root: r.root().into() }.set_status(r.plan, id, json!({ "status": "running", "base_sha": base })).unwrap();
        let branch = branch_name(r.plan, id);
        sh(r.root(), &["checkout", "-q", "-b", &branch]);
        commit(r.root(), "src/p1/half-done.rs");
        let stray = r.head("HEAD");
        sh(r.root(), &["checkout", "-q", "main"]);
        std::fs::create_dir_all(r.root().join(".context")).unwrap();
        std::fs::write(r.root().join(".context/agentops-route.lock"), "999999").unwrap();
        std::fs::write(marker_path(r.root(), r.plan), json!({ "plan_id": r.plan, "phase_id": id, "pid": 999999, "started": 1 }).to_string()).unwrap();

        // The next run takes the dead holder's lock, as `cmd` does.
        let _lock = crate::router::cmd::RouteLock::take(r.root()).unwrap();
        let mut w = worker(&r, vec![report(&["p1 works"])], vec![], Box::new(|root, _, _| commit(root, "src/p1/lib.rs")));
        let (_, _, mut clock) = fakes(vec![], vec![]);
        let mut notes = Notes::default();
        let ended = Executor { root: r.root(), store: &mut StorePlans { root: r.root().into() }, driver: &mut w, handoffs: &mut fakes(vec![], vec![]).1, clock: &mut clock, notifier: &mut notes, settings: settings() }.run(r.plan, None, "main", Agent::ClaudeCode).unwrap();
        assert!(notes.lines.iter().any(|l| l.contains(&format!("phase {id} was left running"))), "it was failed first: {:?}", notes.lines);
        let Ended::InReview { head, .. } = ended else { panic!("retried to in review: {ended:?}") };
        assert!(git(r.root(), &["merge-base", "--is-ancestor", &stray, &head]).is_err(), "the branch was recreated from the base");
        assert_eq!(parents(r.root(), &head).unwrap(), [base], "cut from the base head");
        assert_eq!(r.phase(id).status, PhaseStatus::InReview);
        let refs = saved_refs(&r);
        assert!(refs.len() == 1 && notes.lines.iter().any(|l| l.contains(&format!("saved at {}", refs[0]))), "the old head's ref is printed: {refs:?} {:?}", notes.lines);
        assert_eq!(r.head(&refs[0]), stray, "and the old head is reachable from it");
        assert!(sh(r.root(), &["ls-tree", "-r", "--name-only", &refs[0]]).contains("src/p1/half-done.rs"));
        assert!(!marker_path(r.root(), r.plan).exists(), "the run removed its marker");
    }

    /// S2: a phase moved to running by hand (or by another checkout) is left
    /// alone by a run for another phase, and so is a live marker's phase.
    #[test]
    fn a_hand_started_running_phase_is_left_alone_by_a_run_for_another_phase() {
        let r = Repo::new(2, true);
        let (first, second) = (r.phases[0], r.phases[1]);
        StorePlans { root: r.root().into() }.set_status(r.plan, second, json!({ "status": "running", "base_sha": r.head("main") })).unwrap();
        std::fs::create_dir_all(r.root().join(".context")).unwrap();
        std::fs::write(marker_path(r.root(), r.plan), json!({ "plan_id": r.plan, "phase_id": second, "pid": std::process::id(), "started": 1 }).to_string()).unwrap();
        let mut w = worker(&r, vec![report(&["p1 works"])], vec![], Box::new(|root, _, _| commit(root, "src/p1/lib.rs")));
        let (_, _, mut clock) = fakes(vec![], vec![]);
        let mut notes = Notes::default();
        let ended = Executor { root: r.root(), store: &mut StorePlans { root: r.root().into() }, driver: &mut w, handoffs: &mut fakes(vec![], vec![]).1, clock: &mut clock, notifier: &mut notes, settings: settings() }.run(r.plan, None, "main", Agent::ClaudeCode).unwrap();
        assert!(matches!(ended, Ended::InReview { phase_id, .. } if phase_id == first), "{ended:?}");
        assert_eq!(r.phase(second).status, PhaseStatus::Running, "left alone");
        assert!(notes.lines.iter().any(|l| l.contains(&format!("phase {second} is running and wasn't started by a dead run in this checkout; leaving it"))), "{:?}", notes.lines);
    }

    /// S1: the in_review move commits but its reply is lost. The run
    /// re-reads the phase, finds it in review with the report, and keeps
    /// it: the report isn't overwritten by a failure.
    #[test]
    fn a_lost_reply_on_the_in_review_move_keeps_the_report() {
        let r = Repo::new(1, true);
        let id = r.phases[0];
        let message = "# Phase report\n\n| p1 works | ok |\n\nDONE".to_string();
        let mut w = worker(&r, vec![TurnOutcome { last_message: message.clone(), done: true, ..Default::default() }], vec![], Box::new(|root, _, _| commit(root, "src/p1/lib.rs")));
        let mut store = Flaky { lose_in_review: true, ..Flaky::new(&r) };
        let ended = run_on(&r, &mut w, &mut fakes(vec![], vec![]).1, &mut store, None).unwrap();
        assert!(matches!(ended, Ended::InReview { .. }), "{ended:?}");
        let p = r.phase(id);
        assert_eq!((p.status, p.result.as_deref()), (PhaseStatus::InReview, Some(message.as_str())), "the verbatim report stays");
    }

    /// S3: a hand merge with the right parents but an edited tree isn't
    /// taken as the landed merge: `--merge` refuses, and the phase stays in
    /// review.
    #[test]
    fn a_hand_merge_with_the_right_parents_but_an_edited_tree_is_refused() {
        let r = Repo::new(1, true);
        let id = r.phases[0];
        let mut w = worker(&r, vec![report(&["p1 works"])], vec![], Box::new(|root, _, _| commit(root, "src/p1/lib.rs")));
        let Ended::InReview { head, .. } = run(&r, &mut w, None).unwrap() else { panic!("in review") };
        r.approve_merge(id, &head);
        sh(r.root(), &["merge", "--no-ff", "--no-commit", "-q", &branch_name(r.plan, id)]);
        std::fs::write(r.root().join("README.md"), "edited during the merge\n").unwrap();
        sh(r.root(), &["commit", "-q", "-a", "-m", "a hand merge"]);
        let hand = r.head("main");
        assert_eq!(parents(r.root(), &hand).unwrap(), [r.phase(id).base_sha.unwrap(), head.clone()], "the parents look right");
        let err = merge_phase(r.root(), &mut StorePlans { root: r.root().into() }, r.plan, id, "main").unwrap_err().to_string();
        assert!(err.contains("main moved") && err.contains("nor a clean merge"), "{err}");
        assert_eq!((r.head("main"), r.phase(id).status), (hand, PhaseStatus::InReview));
    }

    /// Done-when "A send-back continues the same branch".
    #[test]
    fn a_send_back_continues_the_same_branch_and_base_and_clears_the_approval() {
        let r = Repo::new(1, true);
        let id = r.phases[0];
        let mut w = worker(&r, vec![report(&["p1 works"])], vec![], Box::new(|root, _, _| commit(root, "src/p1/lib.rs")));
        let Ended::InReview { head: first, .. } = run(&r, &mut w, None).unwrap() else { panic!("in review") };
        let base_sha = r.phase(id).base_sha.unwrap();
        r.approve_merge(id, &first);
        commit(r.root(), "README.base-moved.md");
        let (probe, plan) = (r.root().to_path_buf(), r.plan);
        let approval = std::rc::Rc::new(std::cell::RefCell::new(Some(Some(String::new()))));
        let seen = approval.clone();
        let mut w = worker(&r, vec![report(&["p1 works"])], vec![], Box::new(move |root, _, _| {
            *seen.borrow_mut() = Some(stored(&probe, plan, id).merge_approved_sha);
            commit(root, "src/p1/fix.rs");
        }));
        let Ended::InReview { head: second, .. } = run(&r, &mut w, Some(id)).unwrap() else { panic!("in review") };
        assert_eq!(*approval.borrow(), Some(None), "the send-back cleared the approval");
        assert_eq!(parents(r.root(), &second).unwrap(), [first], "the same branch, continued");
        assert_eq!(r.phase(id).base_sha.as_deref(), Some(base_sha.as_str()), "and its base_sha, though the base moved");
    }

    /// Done-when "A status changed under the run fails the phase".
    #[test]
    fn a_rev_change_under_the_run_fails_the_phase() {
        let r = Repo::new(1, true);
        let id = r.phases[0];
        let (probe, plan) = (r.root().to_path_buf(), r.plan);
        let mut w = worker(&r, vec![report(&["p1 works"])], vec![], Box::new(move |root, _, _| {
            commit(root, "src/p1/lib.rs");
            let store = agentops_mcp::open_store(&probe).unwrap();
            let repo = agentops_mcp::repo_name(&probe);
            let m = plans::get(store.as_ref(), &repo, plan).unwrap().milestones[0].id;
            plans::update(store.as_ref(), &repo, &json!({ "plan_id": plan, "milestone": { "id": m, "title": "M, edited mid-run" } })).unwrap();
        }));
        let rev = r.rev();
        let why = failed_why(run(&r, &mut w, None).unwrap());
        assert!(why.contains("changed under the run") && why.contains(&format!("started running at rev {rev}")), "{why}");
        assert_eq!(r.phase(id).status, PhaseStatus::Failed);
    }

    /// Every exit path moves running to failed and puts HEAD back on the
    /// base: a panic, max turns, and a lost plan handoff reply, which isn't
    /// retried and says its receipt may be left unbound.
    #[test]
    fn a_panic_max_turns_or_a_lost_handoff_reply_fails_the_phase_and_restores_head() {
        let r = Repo::new(1, true);
        let mut w = worker(&r, vec![], vec![], Box::new(|root, _, _| {
            commit(root, "src/p1/lib.rs");
            panic!("worker bug");
        }));
        let why = failed_why(run(&r, &mut w, None).unwrap());
        assert!(why.contains("panicked: worker bug"), "{why}");
        assert_eq!((r.phase(r.phases[0]).status, current_branch(r.root())), (PhaseStatus::Failed, "main".to_string()));

        let r = Repo::new(1, true);
        let mut w = worker(&r, vec![turn(), turn()], vec![], Box::new(|_, _, _| {}));
        let (_, _, mut clock) = fakes(vec![], vec![]);
        let mut few = settings();
        few.max_turns = 2;
        let ended = Executor { root: r.root(), store: &mut StorePlans { root: r.root().into() }, driver: &mut w, handoffs: &mut fakes(vec![], vec![]).1, clock: &mut clock, notifier: &mut Notes::default(), settings: few }.run(r.plan, None, "main", Agent::ClaudeCode).unwrap();
        assert!(failed_why(ended).contains("MaxTurns"));
        assert_eq!((r.phase(r.phases[0]).status, current_branch(r.root())), (PhaseStatus::Failed, "main".to_string()));

        let r = Repo::new(1, true);
        let mut w = worker(&r, vec![], vec![], Box::new(|_, _, _| {}));
        let mut store = Flaky { fail_handoff: true, ..Flaky::new(&r) };
        let why = failed_why(run_on(&r, &mut w, &mut fakes(vec![], vec![]).1, &mut store, None).unwrap());
        assert!(why.contains("isn't retried") && why.contains("left unbound"), "{why}");
        assert!(w.prompts.is_empty(), "no worker ran");
        assert_eq!((r.phase(r.phases[0]).status, current_branch(r.root())), (PhaseStatus::Failed, "main".to_string()));
    }
    /// Round 3, MF1 (gotcha 589360): a phase started by hand is never taken
    /// over by a plain run: the pick refuses a running phase, and nothing
    /// changes.
    #[test]
    fn a_plain_run_refuses_a_hand_started_phase_and_changes_nothing() {
        let r = Repo::new(1, true);
        let id = r.phases[0];
        let base = r.head("main");
        StorePlans { root: r.root().into() }.set_status(r.plan, id, json!({ "status": "running", "base_sha": base })).unwrap();
        let branch = branch_name(r.plan, id);
        sh(r.root(), &["checkout", "-q", "-b", &branch]);
        commit(r.root(), "src/p1/by-hand.rs");
        let hand_head = r.head("HEAD");
        sh(r.root(), &["checkout", "-q", "main"]);
        let mut w = worker(&r, vec![report(&["p1 works"])], vec![], Box::new(|root, _, _| commit(root, "src/p1/lib.rs")));
        let err = run(&r, &mut w, None).unwrap_err().to_string();
        assert!(err.contains(&format!("phase {id} is running (started elsewhere or by hand)")), "{err}");
        let p = r.phase(id);
        assert_eq!((p.status, p.result), (PhaseStatus::Running, None), "still running, result unchanged");
        assert_eq!(r.head(&branch), hand_head, "its branch is untouched");
        assert!(saved_refs(&r).is_empty() && w.prompts.is_empty(), "no ref saved, no worker started");
        assert!(!marker_path(r.root(), r.plan).exists());
    }

    /// Round 3, MF1: a start whose error is a refusal (`lost_reply` false)
    /// is never re-read and adopted, even when the phase is running from
    /// the same base; with `lost_reply` true the run goes on (a lost reply).
    #[test]
    fn a_refused_start_is_not_adopted_and_a_lost_start_reply_goes_on() {
        let r = Repo::new(1, true);
        let mut w = worker(&r, vec![report(&["p1 works"])], vec![], Box::new(|root, _, _| commit(root, "src/p1/lib.rs")));
        let mut store = Flaky { start_then_err: true, lost: false, ..Flaky::new(&r) };
        assert!(run_on(&r, &mut w, &mut fakes(vec![], vec![]).1, &mut store, None).unwrap_err().to_string().contains("connection reset"));
        assert!(w.prompts.is_empty(), "the run didn't go on");
        assert!(branch_head(r.root(), &branch_name(r.plan, r.phases[0])).is_none() && !marker_path(r.root(), r.plan).exists());

        let r = Repo::new(1, true);
        let mut w = worker(&r, vec![report(&["p1 works"])], vec![], Box::new(|root, _, _| commit(root, "src/p1/lib.rs")));
        let mut store = Flaky { start_then_err: true, ..Flaky::new(&r) };
        assert!(matches!(run_on(&r, &mut w, &mut fakes(vec![], vec![]).1, &mut store, None).unwrap(), Ended::InReview { .. }));
        assert_eq!(r.phase(r.phases[0]).status, PhaseStatus::InReview);
    }

    /// Round 3, SF1: when moving the phase to failed fails too, the run
    /// marker stays, and the next run (another process) recovers the phase.
    #[test]
    fn a_phase_that_couldnt_be_failed_keeps_its_marker_for_the_next_run() {
        let r = Repo::new(1, true);
        let id = r.phases[0];
        let mut w = worker(&r, vec![done("no report")], vec![], Box::new(|root, _, _| commit(root, "src/p1/lib.rs")));
        let mut store = Flaky { fail_failed: 1, ..Flaky::new(&r) };
        let why = failed_why(run_on(&r, &mut w, &mut fakes(vec![], vec![]).1, &mut store, None).unwrap());
        assert!(why.contains("the run marker stays"), "{why}");
        assert_eq!(r.phase(id).status, PhaseStatus::Running);
        let marker = read_marker(r.root(), r.plan).expect("the marker stays");
        assert_eq!(marker.phase_id, id);
        // This process is alive; the next run is another one, so its pid is gone.
        std::fs::write(marker_path(r.root(), r.plan), json!({ "plan_id": r.plan, "phase_id": id, "pid": 999999, "started": marker.started }).to_string()).unwrap();
        let mut w = worker(&r, vec![done("no report again")], vec![], Box::new(|root, _, _| commit(root, "src/p1/lib.rs")));
        let mut notes = Notes::default();
        failed_why(run_noted(&r, &mut w, &mut StorePlans { root: r.root().into() }, r.plan, &mut notes).unwrap());
        assert!(notes.lines.iter().any(|l| l.contains(&format!("phase {id} was left running"))), "{:?}", notes.lines);
        assert_eq!(r.phase(id).status, PhaseStatus::Failed);
        assert!(!marker_path(r.root(), r.plan).exists());
    }

    /// Round 3, SF2: markers are per plan: a dead plan-A marker survives a
    /// full run of plan B, and A's next run recovers A's phase.
    #[test]
    fn a_dead_marker_for_one_plan_survives_a_run_of_another() {
        let r = Repo::new(1, true);
        let a = r.phases[0];
        let store = agentops_mcp::open_store(r.root()).unwrap();
        let repo = agentops_mcp::repo_name(r.root());
        let plan_b = plans::create(store.as_ref(), &repo, &json!({ "title": "B", "milestones": [{ "title": "M", "phases": [{ "title": "b", "contract": { "goal": "b", "done_when": [{ "item": "b works", "proof": "a test" }], "owned_paths": ["src/b"], "risk": "low" } }] }] })).unwrap();
        let mb = &plan_b.milestones[0];
        plans::approve(store.as_ref(), &repo, plan_b.id, &[(mb.id, mb.rev)], "me", None, &plans::render(&plan_b, None)).unwrap();
        drop(store);
        StorePlans { root: r.root().into() }.set_status(r.plan, a, json!({ "status": "running", "base_sha": r.head("main") })).unwrap();
        std::fs::create_dir_all(r.root().join(".context")).unwrap();
        std::fs::write(marker_path(r.root(), r.plan), json!({ "plan_id": r.plan, "phase_id": a, "pid": 999999, "started": 1 }).to_string()).unwrap();

        let mut w = worker(&r, vec![report(&["b works"])], vec![], Box::new(|root, _, _| commit(root, "src/b/lib.rs")));
        let mut notes = Notes::default();
        assert!(matches!(run_noted(&r, &mut w, &mut StorePlans { root: r.root().into() }, plan_b.id, &mut notes).unwrap(), Ended::InReview { .. }));
        assert!(marker_path(r.root(), r.plan).exists(), "plan A's marker survives plan B's run");
        assert!(!marker_path(r.root(), plan_b.id).exists(), "plan B's own marker is gone");
        assert_eq!(r.phase(a).status, PhaseStatus::Running);

        let mut w = worker(&r, vec![report(&["p1 works"])], vec![], Box::new(|root, _, _| commit(root, "src/p1/lib.rs")));
        let mut notes = Notes::default();
        assert!(matches!(run_noted(&r, &mut w, &mut StorePlans { root: r.root().into() }, r.plan, &mut notes).unwrap(), Ended::InReview { .. }));
        assert!(notes.lines.iter().any(|l| l.contains(&format!("phase {a} was left running"))), "{:?}", notes.lines);
    }

    /// Round 3, SF3: the in_review move commits, its reply is lost, and the
    /// first re-read still shows the phase running. The failure path's later
    /// re-read finds it in review with the report: the run ends InReview
    /// (exit 0), and the report stays verbatim.
    #[test]
    fn a_lost_in_review_reply_seen_only_by_the_failure_path_ends_in_review() {
        let r = Repo::new(1, true);
        let id = r.phases[0];
        let message = "# Phase report\n\n| p1 works | ok |\n\nDONE".to_string();
        let mut w = worker(&r, vec![TurnOutcome { last_message: message.clone(), done: true, ..Default::default() }], vec![], Box::new(|root, _, _| commit(root, "src/p1/lib.rs")));
        let mut store = Flaky { lose_in_review: true, stale_reads: 1, ..Flaky::new(&r) };
        let ended = run_on(&r, &mut w, &mut fakes(vec![], vec![]).1, &mut store, None).unwrap();
        assert!(matches!(ended, Ended::InReview { phase_id, .. } if phase_id == id), "{ended:?}");
        assert_eq!(store.stale_reads, 0, "the first re-read was the stale one");
        let p = r.phase(id);
        assert_eq!((p.status, p.result.as_deref()), (PhaseStatus::InReview, Some(message.as_str())));
        assert!(saved_refs(&r).is_empty() && !marker_path(r.root(), r.plan).exists());
    }
}
