# Auth, teams and security

Who can call what, how each caller proves who it is, and how secrets and repo credentials are protected. Read this before touching authentication, roles, API keys, the MCP access mode, or any route reachable from the network.

Crate detail is in [02-crates/accounts-teams-integrations.md](02-crates/accounts-teams-integrations.md) and [02-crates/foundations.md](02-crates/foundations.md). Tool-level access rules are in [07-mcp-and-rest-contracts.md](07-mcp-and-rest-contracts.md).

> **Security fixes, 2026-10-13.** Findings F31, F35, F37 and F39 were fixed on branch `security/hosted-hardening` (`d9f447b`, `17a0407`, `ffd9c1e`, `2232420`); F38 is by design. This doc describes the code after those fixes. ADR 0036 records the design.

## Trust boundaries

```mermaid
flowchart LR
  subgraph client[Developer machine]
    agent[Coding agent]
    cli[agentops CLI]
    stdio[agentops-mcp-server stdio]
  end
  browser[Browser]
  web[Next.js web app]
  subgraph server[agentops-server process]
    mcp[POST /mcp]
    rest[Tenant REST routes]
    tools[REST /tools and /docbrain]
    hooks[Webhooks]
  end
  github[GitHub]
  linear[Linear]
  docs[Doc sites and registries]
  agent --> stdio
  agent -- session or personal key --> mcp
  cli -- personal key --> rest
  browser -- httpOnly cookie --> web
  web -- session token --> rest
  github -- HMAC --> hooks
  linear -- HMAC --> hooks
  tools -. instance key .- cli
  server -- deploy key or App token --> github
  server -- fetch --> docs
```

| Boundary | Trusted side | Rule |
| --- | --- | --- |
| Local stdio MCP | The developer's own process | `path` is a literal filesystem path. No auth. |
| Hosted `/mcp` | Server | Caller is a session or personal API key. `path` is resolved inside the caller's tenant (`resolve_connection_path`). |
| Tenant REST routes | Server | Session or personal key gives a server-derived tenant. The instance key gives full access to a client-named tenant. |
| `/tools`, `/docbrain/*` | Server | Instance key only. Operator surface with literal paths. |
| Browser | Web app | The session token lives in an httpOnly cookie and never reaches browser JavaScript (`apps/web/src/lib/auth/session.ts`). |
| Webhooks | Server | HMAC signature header, no bearer token. |
| Outbound fetches | Remote sites | Scraping, registries, GitHub releases, LLM APIs. Responses are untrusted content. |

## Callers and credentials

| Credential | Issued by | Stored as | Identifies | Accepted by |
| --- | --- | --- | --- | --- |
| Session token | `POST /auth/login`, `POST /auth/signup` | hash in `sessions`, 30 days (`SESSION_LIFETIME_DAYS`) | a user | tenant REST routes, `/mcp` |
| Personal API key | `POST /auth/api-keys`, device flow | hash in `user_api_keys` | a user and their tenant | tenant REST routes, `/mcp` |
| Instance API key | `agentops api-key generate` | `AGENTOPS_API_KEY_HASH` env var | no user, no tenant | tenant REST routes, `/tools`, `/docbrain/*` |
| Login challenge | password step of a 2FA login | hash in `login_challenges` | a half-finished login | `POST /auth/login/2fa` only |
| Webhook secret | GitHub App, Linear | config and vault | the sender | `/webhooks/github`, `/webhooks/linear` |

All tokens and keys are random, opaque, hashed at rest and looked up by hash. They reuse `agentops_security::api_key` (`agentops-core/crates/agentops-accounts/src/lib.rs` module doc). Raw values are shown once.

### How a request is authenticated

`require_api_key_or_session` (`agentops-core/crates/agentops-heavy-api/src/lib.rs`) gates the tenant REST routes. It tries, in order:

1. A session token → the `User` is attached to the request.
2. A personal API key → its owner's `User` is attached. The user's *current* tenant applies, not the tenant the key was created in. `/mcp` uses the key's own tenant instead (`resolve_tenant_caller`).
3. Otherwise `require_api_key`: the instance key, checked by `check_bearer_api_key`.

`resolve_tenant` then decides the tenant. With a `User`, the tenant comes from the user and any client-supplied value is ignored. So "a session can't spoof another tenant by editing a query param" (doc comment). Without a `User`, the request must name a `tenant` itself.

`require_session_capability` checks the role matrix only on the session path. With no `User` it returns OK: "a valid API key already implies full access" (doc comment).

`/mcp` uses `require_tenant_auth` instead (`agentops-core/crates/agentops-heavy-api/src/tenant_repo.rs`). It accepts a session or personal key only, never the instance key, because the instance key carries no tenant.

### Unset instance key

`check_bearer_api_key` returns OK when no hash is configured. Combined with the rules above, an anonymous request would reach step 3, pass, name any `tenant`, and skip every capability check; `/tools` and `/docbrain/*` would be open with literal paths too. That was live in production until 2026-10-13 (`findings.md` F37).

`agentops-server` now refuses to start in that state (`startup_auth_check` in `agentops-core/crates/agentops-server/src/lib.rs`). Before binding, it requires `AGENTOPS_API_KEY_HASH` unless `AGENTOPS_ADDR` resolves only to loopback addresses or `AGENTOPS_ALLOW_UNAUTHENTICATED` is `1` or `true`. An address that doesn't resolve counts as non-loopback. `agentops init` and the `/setup` page generate a key (`BootstrapConfig::ensure_instance_key`) and show the raw key once.

## Accounts and sessions

`AccountStore` (`agentops-core/crates/agentops-accounts/src/lib.rs`, file `accounts.sqlite`):

- **Passwords** are hashed with Argon2.
- **Signup** follows `AGENTOPS_SIGNUP_MODE`: `open` or `first-user-only`. An `invite_token` lets a person sign up when signup is otherwise closed. Signup does not accept the invite; the user accepts it separately (decision "Signup's invite_token gates open signup, but must NOT accept/consume the invite itself").
- **Sessions** last 30 days. The web app sets the cookie `httpOnly`, `sameSite: lax`, with `secure` only when the request arrived over HTTPS. Keying `secure` on `NODE_ENV` broke logins on plain-HTTP self-hosts silently (gotcha 54081).
- **Two-factor** is TOTP. The secret is encrypted with the per-tenant AES-256-GCM scheme. A correct password without the code yields a short-lived challenge token, not a session (decision "2FA login flow uses separate challenge token, not real session"). Backup codes can be regenerated.
- **Not implemented**: email verification and password reset (module doc).

### Rate limits

`FixedWindowLimiter` (`agentops-core/crates/agentops-heavy-api/src/rate_limit.rs`) keeps in-memory counters per key. Over a limit, the route returns 429 with `Retry-After`. Counters reset on restart, which fits the single-instance deployment (`findings.md` F42).

| Route | Key | Limit |
| --- | --- | --- |
| `POST /auth/login` | lowercased email | 10 per 15 min |
| `POST /auth/login` | client address | 30 per 15 min |
| `POST /auth/login/2fa` | client address | 30 per 15 min |
| `POST /auth/login/2fa` | challenge token | 5 wrong codes, then the challenge is revoked (`revoke_login_challenge`) |
| `POST /auth/signup` | client address | 10 per hour |
| `POST /auth/cli/device/approve` | user | 10 per 15 min |
| `POST /auth/me/password`, `/auth/2fa/confirm`, `/auth/2fa/disable`, `/auth/2fa/backup-codes/regenerate` | user, per route | 5 per 15 min |
| `POST /auth/api-keys` | user | 20 per hour |

The client address comes from `client_ip` (`agentops-core/crates/agentops-heavy-api/src/client_ip.rs`). It trusts `X-Real-IP` only when the TCP peer is loopback or private, which needs `agentops-server` to serve with connect info. The first `X-Forwarded-For` hop is never used, because behind an appending proxy it is client-controlled. The web auth proxy forwards the browser's address as `X-Real-IP` (`clientIpHeaders` in `apps/web/src/lib/server/auth-proxy.ts`). The reverse proxy must set `X-Real-IP` to the real peer and overwrite any client value. The same address now feeds the Active Sessions list.

Authenticated account routes are limited per user, to cap password and code guessing from a hijacked session (`findings.md` F46).

## Device-flow login

`agentops connect --remote <url>` (with or without `--global`) can get a personal API key without the user pasting one. They use the browser flow when the user picks it, or always with `--device-login` (used by `connect.sh`, which has no stdin). The flow is `device_flow_login` in `agentops-core/crates/agentops-cli/src/main.rs`:

```mermaid
sequenceDiagram
  participant C as agentops CLI
  participant S as agentops-server
  participant B as Browser on cli-auth
  C->>S: POST /auth/cli/device with device_name
  S-->>C: device_code, user_code XXXX-XXXX, 15 minutes
  C->>B: open the cli-auth page with user_code
  B->>S: POST /auth/cli/device/approve as the logged-in user
  loop until not pending
    C->>S: POST /auth/cli/device/token with device_code
  end
  S-->>C: new personal API key, row deleted
```

- `device_code` is a full random secret, stored hashed. `user_code` is 8 characters for a person to compare.
- Approval only stamps the row with the user and status. The API key is minted during the successful poll and the row is deleted, so no raw key is stored, even briefly (`poll_device_auth_code` doc comment).
- Codes expire after 15 minutes (`DEVICE_CODE_LIFETIME_MINUTES`). Denied and expired codes are deleted when polled.

## Organizations and roles

An organization is a tenant. The `tenant` string on a user is the organization id (decision "Team model reuses tenant as organization ID, relaxes users.tenant uniqueness"). A user can belong to several organizations and switch with `POST /me/switch-tenant`.

`TeamStore` (`agentops-core/crates/agentops-teams/src/lib.rs`, file `teams.sqlite`) holds organizations, memberships, custom roles, invites, per-repo access overrides and the audit log. `users` and `memberships` are in different files, so they are merged in Rust, never joined in SQL.

### Roles

- **Owner** is a column on `organizations`, not a role. Ownership moves with `POST /team/transfer-ownership`.
- **Fixed roles**: `admin`, `member`, `viewer` (`ROLES`). A `billing` role was removed; `migrate_drop_billing_role` moves its rows to `viewer` (ADR 0043).
- **Custom roles** live in `custom_roles`. A role name is valid if it is fixed or custom (decision "Roles are fixed + custom, validated at both hardcoded enum and database table").
- **Membership rows are created lazily.** `ensure_membership` runs before every capability check. Without it, a fresh signup was refused on every `/repos` route (gotcha 53997; comment in `require_session_capability`).

### Permissions matrix

`PERMISSIONS_MATRIX` drives both the Roles & Permissions screen and enforcement through `has_capability` (decision "Permissions matrix is the single source of truth for both display and enforcement").

| Capability | admin | member | viewer |
| --- | --- | --- | --- |
| `repos.connect` | ✓ | | |
| `repos.reindex` | ✓ | ✓ | |
| `repos.view` | ✓ | ✓ | ✓ |
| `search.query`, `graph.view`, `gotchas.view`, `libraries.view` | ✓ | ✓ | ✓ |
| `gotchas.comment` | ✓ | ✓ | |
| `libraries.manage` (scrape and sync on the web, ADR 0041) | ✓ | ✓ | |
| `api_keys.personal` | ✓ | ✓ | |
| `api_keys.org`, `team.manage_members`, `team.manage_roles` | ✓ | | |
| `integrations.manage`, `mcp.manage_access_mode` | ✓ | | |
| `plans.edit` (create and edit plans, phases and contracts; ADR 0060) | ✓ | ✓ | |
| `plans.approve` (approve plan milestones, sent by the approval gate hook; ADR 0060) | ✓ | ✓ | |

`gotchas.resolve` and `team.billing` were removed (ADR 0043; `findings.md` F12, F13).

Where the matrix does not reach:

- **Curation.** `POST /repos/{id}/nodes/{node_id}/curation` checks `repos.view`, so a viewer can reduce or pin a gotcha (`tenant_and_capability` in `agentops-core/crates/agentops-heavy-api/src/dashboard.rs`).
- **MCP.** `/mcp` checks no capability. Any member, including a viewer, can call every tool the org's access mode allows, including `add_note` and, in Full mode, `scan_repo`.

Both are intended: any authorized member may write knowledge and curate, since that knowledge comes from working on the codebase (author decision, 2026-10-13; `findings.md` F38).
- **The instance key.** It bypasses the matrix by design.

### Invites

Invites are copyable links, created, resent and revoked under `/team/invites`. Accepting one returns the invite's tenant and role, from which the membership is created (`accept_invite`). Audit events cover invite, resend, revoke and join.

## MCP access mode

The access mode limits which tools an MCP client sees and may call; see [07-mcp-and-rest-contracts.md](07-mcp-and-rest-contracts.md), "Access modes". On hosted `/mcp` it is the org's `mcp_access_mode`, default `advisor`. An admin changes it with `PUT /team/mcp-access-mode` (`mcp.manage_access_mode`), and the change is audited.

The mode is not a permission system:

- It applies to every caller in the org equally, regardless of role.
- Advisor mode still allows knowledge writes (`add_note`, `ingest_notes`, `persist_blueprint_doc`) and the docbrain reads and registrations. On hosted `/mcp` it refuses `unregister_repo`, `scrape_library` and `sync_changelogs` (ADR 0041).
- REST `/tools` uses the process-wide `AGENTOPS_ACCESS_MODE` instead: its only caller is the operator holding the instance key (ADR 0039).
- The web Libraries page ignores the mode; scraping and syncing there need the `libraries.manage` capability (admin and member by default).

## Secrets

`SecretsProvider` (`agentops-core/crates/agentops-repo-access/src/secrets.rs`) derives every key from one master key, `AGENTOPS_SECRETS_MASTER_KEY`, which must be at least 32 bytes. Each derivation uses its own domain-separation label fed first into an HMAC:

| Key | Scope | Protects |
| --- | --- | --- |
| `repo_passphrase` | tenant + repo | the SSH deploy key's private half |
| `integration_key` | tenant | org-wide integration credentials (Linear, LLM keys, Firecrawl) and 2FA secrets |
| personal credential key | tenant + user | a member's personal integration credentials |

Personal credentials use their own key. One member's key cannot decrypt another's (decision "Personal integration credentials encrypted under a genuinely different key").

Credentials are encrypted, not hashed, because AgentOps must send the plaintext to the third party (`agentops-integrations` module doc). The master key is not KMS-backed. The module docs call that acceptable for one self-hosted deployment, not for real multi-tenant customers.

`agentops init` and the web `/setup` page generate a master key through `generate_master_key` (`agentops-core/crates/agentops-manifest/src/bootstrap.rs`).

### Redaction

Repo content passes `agentops_security::redact` before it is stored or shown. Credential-shaped strings become `[REDACTED:<rule>]` markers. The scanner also skips secret-bearing files entirely (`is_secret_bearing_filename`). An unquoted `KEY=value` once slipped past the generic rule (gotcha 54063). The rules cover:
- vendor keys by prefix: AWS `AKIA`/`ASIA`, GitHub `gh*_` and `github_pat_`, Slack, Google, Anthropic `sk-ant-`, OpenAI `sk-`, Stripe `sk_`/`rk_`, GitLab `glpat-`, npm, Hugging Face;
- private-key headers and JWTs;
- `Authorization: Bearer`/`Basic` and API-key headers (quoted JSON keys included);
- `scheme://user:password@` URLs and `curl -u user:password`;
- quoted credential assignments, and unquoted `KEY=value` at the start of a line (after `export`/`env` or other assignments; the bare keyword counts).

Headers, flags and unquoted names stay readable (`Bearer [REDACTED:bearer-token]`, `API_KEY=[REDACTED:…]`); the quoted-assignment rule replaces the whole assignment, name included. Each rule repeats while it still matches (up to 8 passes), so adjacent secrets don't hide each other. Where an unquoted value ends, and what it deliberately leaves alone, is documented once, next to the rule in `agentops-security/src/lib.rs`. `agentops redaction-scan <files>` reports where secrets sit (rule, path, line, count; `*` for a match across lines) without printing them.

Known gaps and over-matches: a raw `@` or `/` inside a URL password and URL passwords under 3 characters aren't caught; an unquoted value containing `:` or followed by `,`, `)` or `:` isn't caught (deliberately; the rule's comment in `lib.rs` says why); shell assignments written with spaces around `=` aren't caught. Placeholders like `api-key: your-api-key-here` and `postgres://u:$PGPASSWORD@h` are masked although they hold no secret (a `${PASSWORD}` placeholder isn't). Coverage depends on callers (gotcha 862708): the redactor runs where a caller calls it. Not yet: `store-open`'s `redact_credentials` path, server writers other than `add_note` that store client text as given, and the logs of the detached children `hook-capture` starts at session end (`.context/usage-sync.log`, `.context/consolidate.log`). Those children are the agentops binary itself (`usage sync`, `consolidate`), so the fix is to redact where they print; until then those logs can hold unredacted text. `wrap_repo_content` frames untrusted repo text before it reaches a prompt.

## Repository access

Hosted indexing reaches a repo in one of two ways (`agentops-core/crates/agentops-repo-access/src/lib.rs`):

| Method | Credential | Notes |
| --- | --- | --- |
| SSH deploy key | one Ed25519 keypair per repo, never shared | The user adds the public key to the repo. The private key is stored encrypted under `repo_passphrase`. |
| GitHub App | short-lived installation token per job | `fresh_installation_token` mints one for each clone. |

A private key is decrypted only for one git subprocess. It sits in a `0600` temp file that `UnlockedKey`'s `Drop` overwrites and deletes. git runs with an isolated SSH config, because the caller's own `~/.ssh/config` once overrode the deploy key (gotcha 54093). A leaked key exposes exactly one repo.

Webhook verification:

- `/webhooks/github` checks `X-Hub-Signature-256`, an HMAC-SHA256 of the body (`agentops-core/crates/agentops-heavy-api/src/github_app_routes.rs`). A missing header is a 401.
- `/webhooks/linear` checks `linear-signature` the same way (`agentops-core/crates/agentops-heavy-api/src/linear_webhook.rs`).

## Audit log

`record_audit_event` writes `audit_log` rows: tenant, actor (nullable for system actions), action, target, IP address and metadata. The log is insert-only (decision "Audit log is insert-only by design"). Only Owner and Admin can read it, outside the matrix (decision "Audit log visibility is hardcoded Owner/Admin-only, not part of toggleable matrix").

Audited actions are team actions only: `member_invited`, `invite_resent`, `invite_revoked`, `member_joined`, `member_removed`, `role_changed`, `repo_access_changed`, `ownership_transferred`, `mcp_access_mode_changed`, `org_deleted`. Logins, API-key creation, 2FA changes, repo connections, curation and MCP writes are not audited.

## Hosted exposure checklist

Every network-reachable input that names a file, a URL or a tenant must be checked on the server. Current status, from reading the code:

| Input | Where | Status |
| --- | --- | --- |
| `path` on `/mcp` | `resolve_connection_path` | Resolved within the caller's tenant. |
| `notes_path` on `/mcp` | `add_note`, `ingest_notes`, `init_agents_md` | Refused (`HOSTED_FORBIDDEN_ARGS` in `mcp_http.rs`). |
| `docs_url` via `register_library`, `discover_library`, then `scrape_library` | `validate_docs_url`, `DOC_AGENT` | http(s) only; every fetch resolves through `PublicOnlyResolver`, which refuses non-public addresses, including on redirects. |
| `max_pages` on `scrape_library` | `MAX_SCRAPE_PAGES` | Capped at 200; at most 4 background jobs run at once (`JobSlot`). |
| `tenant` query parameter | `resolve_tenant` | Ignored with a session or personal key; trusted with the instance key. |
| Missing instance key | `startup_auth_check` | The server refuses to start on a non-loopback address. |
| Client address | `client_ip` | `X-Real-IP` trusted only from a loopback or private peer. |
| `local_id` on `register_repo` | `register_repo` | Restricted to 1–128 letters, digits, `-` and `_`. |
| Connection id in a checkout path | `checkout_path` | Tenant suffix keeps tenants apart, tested against delimiter tricks. |

## Known gaps

- `/docbrain/*` still serves one global store (gotcha 30341); tenants use `/libraries*` and `/mcp` instead ([08-docbrain.md](08-docbrain.md)).
- Qdrant has no tenant concept, so the semantic-index tools stay off hosted `/mcp` ([05-retrieval.md](05-retrieval.md)).

## Open questions

None. Q5b and Q6 were answered (ADRs 0039, 0041).
