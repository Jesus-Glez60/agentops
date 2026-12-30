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
//! The caller holds the route lock (`cmd`), so a phase still running when
//! a run starts has no live lock holder: its run died, and it is failed
//! first. Codex runs no AgentOps hooks (gotcha 552170), so for a Codex
//! turn the owned-path check here is the only enforcement.

use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agentops_graph::PhaseStatus;
use agentops_mcp::plans::{DoneWhen, PhaseContract};
use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{Agent, AgentDriver, Clock, Exit, Handoffs, Notifier, Router, Settings, Start};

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
}

/// The paths that break a phase's contract: in a forbidden path, or in no
/// owned one. A path is in `p` when it is `p` or under the directory `p`,
/// so an owned directory covers new files under it; forbidden beats
/// owned. Sorted, each once.
pub(crate) fn owned_violations(paths: &[String], owned: &[String], forbidden: &[String]) -> Vec<String> {
    let within = |path: &str, p: &str| {
        let p = p.trim_end_matches('/');
        path == p || path.strip_prefix(p).is_some_and(|rest| rest.starts_with('/'))
    };
    let mut bad: Vec<String> = paths.iter().filter(|path| forbidden.iter().any(|f| within(path, f)) || !owned.iter().any(|o| within(path, o))).cloned().collect();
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

/// How a phase run ended. A refusal before the phase started is an `Err`
/// instead, and changed nothing.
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
        // The caller holds the route lock, so nothing live runs these.
        for (_, p) in self.store.plan(plan_id)?.phases().into_iter().filter(|(_, p)| p.status == PhaseStatus::Running) {
            let why = "the run that started it ended without finishing it (no live route lock holder), so it was failed before the next run";
            self.store.set_status(plan_id, p.id, json!({ "status": "failed", "result": format!("Phase failed (agentops route --plan): {why}.") }))?;
            self.notifier.notify(&format!("phase {} was left running: {why}", p.id));
        }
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
                (m, p)
            }
        };
        let phase = phase.clone();

        // Before any git change.
        let dirty = uncommitted(self.root)?;
        anyhow::ensure!(dirty.is_empty(), "the working tree isn't clean (untracked files count): {}; commit or remove them first", dirty.join(", "));
        let on = current_branch(self.root);
        anyhow::ensure!(on == base, "HEAD is on {}, not the base branch {base}; check out {base} first", if on.is_empty() { "a detached commit" } else { &on });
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
        let rev = self.store.set_status(plan_id, phase.id, json!({ "status": "running", "base_sha": base_sha }))?;

        // From here every exit restores HEAD and fails the phase unless it
        // reached in_review.
        let worked = match phase.status {
            PhaseStatus::InReview => git(self.root, &["checkout", "-q", &branch]),
            // Pending cuts the branch; failed recreates it from the base.
            _ => git(self.root, &["checkout", "-q", "-B", &branch, &base_sha]),
        }
        .and_then(|_| match std::panic::catch_unwind(AssertUnwindSafe(|| self.work(plan_id, &phase, &branch, &base_sha, rev, agent))) {
            Ok(result) => result,
            Err(panic) => Err(anyhow!("the executor panicked: {}", panic.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| panic.downcast_ref::<String>().cloned()).unwrap_or_default())),
        });
        let restored = self.restore(base, phase.id);
        match worked {
            Ok(head) => {
                if let Err(e) = restored {
                    self.notifier.notify(&format!("{e:#}"));
                }
                Ok(Ended::InReview { phase_id: phase.id, head })
            }
            Err(e) => {
                let mut why = format!("{e:#}");
                if let Err(r) = restored {
                    why += &format!("\n\n{r:#}");
                }
                if let Err(m) = self.store.set_status(plan_id, phase.id, json!({ "status": "failed", "result": format!("Phase failed (agentops route --plan): {why}") })) {
                    self.notifier.notify(&format!("couldn't mark phase {} failed: {m:#}", phase.id));
                }
                Ok(Ended::Failed { phase_id: phase.id, why })
            }
        }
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
        anyhow::ensure!(p.status == PhaseStatus::Running && m.rev == rev, "phase {} changed under the run: it is {} at milestone rev {}, and it started running at rev {rev}", phase.id, p.status.as_db_str(), m.rev);
        let on = current_branch(self.root);
        anyhow::ensure!(on == branch, "the worker left HEAD on {}, not {branch}", if on.is_empty() { "a detached commit" } else { &on });
        let head = git(self.root, &["rev-parse", "HEAD"])?;
        let left = uncommitted(self.root)?;
        let mut paths: Vec<String> = git(self.root, &["diff", "--name-only", "--no-renames", "-z", &format!("{base_sha}...{head}")])?.split('\0').filter(|p| !p.is_empty()).map(String::from).collect();
        paths.extend(left.iter().cloned());
        let bad = owned_violations(&paths, &c.owned_paths, &c.forbidden_paths);
        anyhow::ensure!(bad.is_empty(), "changed paths outside the owned paths, or in forbidden ones:\n{}\nHave the worker fix these paths on {branch} (revert them, or move the change into an owned path), then send the phase back.", bad.iter().map(|p| format!("- {p}")).collect::<Vec<_>>().join("\n"));
        anyhow::ensure!(left.is_empty(), "the worker left uncommitted changes, which a merge wouldn't carry:\n{}", left.iter().map(|p| format!("- {p}")).collect::<Vec<_>>().join("\n"));
        let missing = missing_items(&report, &c.done_when);
        anyhow::ensure!(missing.is_empty(), "report incomplete: the final message doesn't carry these done-when items:\n{}\n\nThe final message:\n{report}", missing.iter().map(|i| format!("- {i}")).collect::<Vec<_>>().join("\n"));
        self.store.set_status(plan_id, phase.id, json!({ "status": "in_review", "result": report }))?;
        Ok(head)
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

/// Merges an in-review phase whose merge the author approved, and moves it
/// to done (`route --plan <id> --merge <phase>`). Refused on a dirty tree,
/// a missing base branch, HEAD off it, a base head other than the phase's
/// base_sha (no rebase: it would void the approval), or a branch head
/// other than merge_approved_sha. A merge whose parents aren't base_sha
/// and the head is undone, as is a failed one: the base is reset to its
/// prior head and the phase stays in review. When the merge has landed
/// but the done move failed, the base keeps it, and the next call sees the
/// landed merge and retries only the done move. Returns the merged sha.
pub(crate) fn merge_phase(root: &Path, store: &mut dyn PlanStore, plan_id: i64, phase_id: i64, base: &str) -> Result<String> {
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
    let done = |store: &mut dyn PlanStore, merged: &str| store.set_status(plan_id, phase_id, json!({ "status": "done", "head_sha": approved, "merged_sha": merged }));
    if base_head != base_sha {
        // An earlier --merge landed and only its done move failed.
        anyhow::ensure!(parents(root, &base_head)? == [base_sha.clone(), approved.clone()], "{base} moved: its head is {base_head}, not phase {phase_id}'s base_sha {base_sha}. A rebase would void the merge approval; nothing was merged");
        done(store, &base_head).with_context(|| format!("the merge {base_head} is on {base}, but moving phase {phase_id} to done failed again"))?;
        return Ok(base_head);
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
    // A failed done move doesn't reset: the merge stands, and the next
    // --merge retries only the move.
    done(store, &merged).with_context(|| format!("the merge {merged} landed on {base}, but moving phase {phase_id} to done failed; {base} keeps the merge and the phase stays in review. Run --merge {phase_id} again to retry only the done move"))?;
    Ok(merged)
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

    fn run(r: &Repo, w: &mut Worker, want: Option<i64>) -> Result<Ended> {
        run_on(r, w, &mut fakes(vec![], vec![]).1, &mut StorePlans { root: r.root().into() }, want)
    }

    fn merge(r: &Repo, id: i64) -> Result<String> {
        merge_phase(r.root(), &mut StorePlans { root: r.root().into() }, r.plan, id, "main")
    }

    /// The store, failing chosen calls.
    struct Flaky {
        inner: StorePlans,
        fail_done: u32,
        fail_handoff: bool,
    }

    impl PlanStore for Flaky {
        fn plan(&mut self, plan_id: i64) -> Result<PlanView> {
            self.inner.plan(plan_id)
        }
        fn set_status(&mut self, plan_id: i64, phase_id: i64, args: Value) -> Result<i64> {
            if args["status"] == "done" && self.fail_done > 0 {
                self.fail_done -= 1;
                anyhow::bail!("the store is unreachable");
            }
            self.inner.set_status(plan_id, phase_id, args)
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
        assert!(!why.contains("- src/p1/lib.rs") && why.contains("Have the worker fix these paths"), "{why}");
        let p = r.phase(id);
        assert_eq!(p.status, PhaseStatus::Failed);
        assert!(p.result.unwrap().contains("src/elsewhere.rs"), "the stored result lists the path");
        assert_eq!(current_branch(r.root()), "main");
        assert!(uncommitted(r.root()).unwrap().is_empty(), "the leftover is stashed, not carried onto the base");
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
        let mut store = Flaky { inner: StorePlans { root: r.root().into() }, fail_done: 1, fail_handoff: false };
        let err = format!("{:#}", merge_phase(r.root(), &mut store, r.plan, id, "main").unwrap_err());
        assert!(err.contains("keeps the merge") && err.contains("retry only the done move"), "{err}");
        let landed = r.head("main");
        assert_eq!(parents(r.root(), &landed).unwrap(), [base_sha, head.clone()], "the base keeps the merge");
        assert_eq!(r.phase(id).status, PhaseStatus::InReview);
        let commits = sh(r.root(), &["rev-list", "--count", "main"]);

        assert_eq!(merge_phase(r.root(), &mut store, r.plan, id, "main").unwrap(), landed);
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

    /// Done-when "A killed run recovers": a phase left running, with the
    /// lock of a process that is gone, is failed by the next run, which
    /// then retries it on a branch recreated from the base.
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
        let mut store = Flaky { inner: StorePlans { root: r.root().into() }, fail_done: 0, fail_handoff: true };
        let why = failed_why(run_on(&r, &mut w, &mut fakes(vec![], vec![]).1, &mut store, None).unwrap());
        assert!(why.contains("isn't retried") && why.contains("left unbound"), "{why}");
        assert!(w.prompts.is_empty(), "no worker ran");
        assert_eq!((r.phase(r.phases[0]).status, current_branch(r.root())), (PhaseStatus::Failed, "main".to_string()));
    }
}
