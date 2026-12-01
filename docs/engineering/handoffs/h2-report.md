# H2 handoff: prompt and write hygiene

**2026-12-01.** Covers milestone H2 of the Hermes plan (the doc "AgentOps × Hermes: patterns to adopt and improve", Milestones tab). Facts only, each tied to a commit or a command's output. Anything not verified is marked **unverified**.

**Result:** H2 shipped and holds live. Two changes from the doc were decided with the author before building: a trivial prompt keeps its pins, and a secret in a note is redacted rather than refused. The doc's noise gate couldn't be measured as written (see §3).

| Done when | Result | |
| --- | --- | --- |
| Table test: trivial in both languages; near-misses are not | `trivial::tests` covers "ok, gracias", "sigue", "/compact" as trivial, and "k8s", "note", "fix the dale parser", "/plan add a router" as not | Met |
| Prompt eval holds at 14/20 or better | 14/20, MRR 0.431; ranks, deep ranks and seeds identical across 5 processes | Met (14/20 is the no-regression baseline; m5b's 15/20 target remains unmet) |
| Noise falls below 136 non-target pointers in 150 | Not measurable as written: no eval case uses a trivial prompt, and the eval format refuses empty targets (`recall_eval.rs:279`) | **Not measured** |
| A note with a pasted API key is refused; editing one that already had one is not | Changed with the author: the key is **redacted** on every write, and the reply returns `redacted: N` | Met as changed |
| Shared gates hold | Rust 1396/0, web 202, marketing 7; work eval 6/20 ×3; prompt-hook p95 156–169 ms over 500 remote calls | Met |

## 1. What shipped

| Commit | What | Live check |
| --- | --- | --- |
| `4caac05` | **Trivial-prompt filter.** `agentops_retrieval::trivial::is_trivial_prompt` matches whole-prompt acks in English and Spanish, and bare slash commands. In `user_prompt_submit` it runs **before** `user_intent` is recorded, so "ok" never becomes the `last_prompt` that seeds subagents and the guide. Pins and the plan-flow text still go out. The prompt skips recall, the work cue and the personal seed, and records a `recall_skipped` event with its reason and mode. Because the event carries the mode, "ok" after leaving plan mode still ends the episode. `recall-stats` counts skips per reason. | "Ok, gracias" posted to `/hooks/userpromptsubmit` (probe session `h2-live-check`, not a prompt typed in Claude Code) came back with pins and no pointers; `recall/stats` then showed `skipped_by_reason: {ack: 1}` |
| `4caac05` | **Redaction in notes.** `add_note_with` runs `agentops_security::redact` on the title and the body before the slug, the file, the graph or the embedding see them. `retitle_note` redacts too. The tool's reply and its session event use the stored title. | A live `add_note` dry run with a fake AWS key in the title and body returned `redacted: 2`, with a masked slug (`...-redacted-aws-access-key-id.md`); nothing was written |
| `01e741e` | **`rust-src` is a required dependency** of the rust-analyzer pass (see §2). | The 7 LSP tests ran in 5.8 s on the rebuilt image |

## 2. The deploy gate failure

The first push (`4caac05`) failed autodeploy. Two `agentops-lsp-client` tests had nothing to do with H2, yet they timed out on every run.

- **Cause** (gotcha 465018): the CI image had rust-analyzer but not `rust-src`. rust-analyzer therefore runs `rustup component add rust-src` on every start, which took 23 s, and the tests' 30 s requests came back empty.
- **Fix:**
  - `~/agentops-ci/image/Dockerfile` on thedamnserver now installs `rust-src`. The previous file is kept as `Dockerfile.bak-20261201`.
  - `LspClient::spawn` refuses to start without `rust-src`.
  - A new test fails wherever rust-analyzer is installed but `rust-src` isn't. It failed on the old image and passes on the new one.
- **Side effect:** the rebuild took the cached `rust:1-trixie` base, which moved CI from rustc 1.99.0 to 1.100.1. That is the same base production builds from. The full gate passed on it.
- **Deploy:** `01e741e` deployed at 04:01 UTC. It was confirmed by behaviour only the new build has: `recall/stats` returns `by_writer` and `skipped_by_reason`. The container was created at 04:01.

## 3. Gaps

- **Noise gate.** The filter can't change the prompt eval's noise, because the eval has no trivial prompt. Its effect shows up only as `recall_skipped` counts in real sessions. Check `skipped_by_reason` after a week of use.
- **Secret rules.** No redaction rule matches `curl -u 'user:secret'` (gotcha 450213). Per the plan, H2 didn't widen the rules.
- **Live prompt typed in Claude Code.** **Unverified**: the live check went through the hook route with a probe session, not a prompt typed in this session.
