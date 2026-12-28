# AGENTS.md — notifyd

Self-hosted notification server: email, SMS, RCS, WhatsApp, push (APNs, Web Push, FCM) and in-app inbox from one API call (`POST /v1/send`, `/v1/batch`, `/v1/schedule`), plus an operator surface (`GET /v1/admin/digest`, `/v1/admin/*`, MCP server on `POST /mcp`, the same binary as CLI). One Rust binary, PostgreSQL as the only dependency; no dashboard by design. MIT, repository `rmzlb/notifyd`.

## Stack

- Rust 2021 (`Cargo.toml` version `0.6.0`), axum 0.8, tokio, sqlx 0.9 (Postgres, raw queries with bind params, no ORM), reqwest 0.13 (rustls), lettre (SMTP), jsonwebtoken, prometheus. No `unsafe`.
- `src/api/` routes; `src/connectors/` one module per provider (email resend / cloudflare / smtp / agentmail / log, sms, rcs, whatsapp, push, apns, chat, in_app); `src/worker.rs` claims jobs by priority with `FOR UPDATE SKIP LOCKED`; `src/pacing.rs`, `src/failover.rs`, `src/ops.rs` (digest), `src/mcp.rs`, `src/sse.rs` (Postgres `NOTIFY` fan-out), `src/send_window.rs`, `src/unsubscribe.rs`, `src/redaction.rs`, `src/pii.rs`, `src/cli.rs`.
- `migrations/*.sql` embedded with `sqlx::migrate!` and applied at start-up (`build.rs` re-runs on a new file).
- Clients: `sdk/` (TypeScript, built to `sdk/dist`, committed), `clients/python/`; `skills/` (Agent Skills operate / integrate / deploy); `server.json` (MCP registry); `flake.nix` (package, devShell, NixOS module); `dist-workspace.toml` (cargo-dist).
- Config: environment variables first (`src/config.rs` `from_env`); a `notifyd.toml` (`NOTIFYD_CONFIG`, default `./notifyd.toml`) is read instead when the file exists. Required: `DATABASE_URL`, `JWT_SECRET`, `ADMIN_API_KEY`; then one provider. Every variable: `docker-compose.yml`, `docs/CONNECTORS.md`, `notifyd.toml.example`.

## Commands

```bash
cargo run                                   # server on :3400, migrations at boot
cargo test                                  # unit tests in the same files; CI runs cargo test --locked
cargo test api::send                        # one module (RUST_LOG=notifyd=debug for logs)
docker compose up -d                        # notifyd + Postgres 16 (local or Dokploy)
docker build -t notifyd .                   # image, pins by digest, .git in the context
pnpm install --frozen-lockfile && pnpm run build:sdk   # TypeScript client; commit sdk/dist
cd clients/python && uv venv && uv pip install -e . pytest pytest-asyncio && .venv/bin/python -m pytest -q
notifyd digest | jobs | job <id> | retry <id> | cancel <id> | send-test   # operator CLI, src/cli.rs
```

No lint or format gate exists (no `rustfmt.toml`, `clippy.toml`, hooks or CI lint step); the devShell ships `rustfmt` and `clippy`.

## Deploy and release

- **Every push to `main` is a production deployment.** Each company has its own instance, built by its Dokploy from this repository's `docker-compose.yml` on autodeploy of `main` (inventory and runbook: `docs/DEPLOYMENTS.md`; two instances do not follow `main`: an image-pinned one and the sqare + HelmAI one, `docs/agents/pitfalls.md`). Accumulate a complete change, run `cargo test` and `docker build .` locally, push `main` once.
- GitHub Actions (`.github/workflows/`): `ci.yml` runs `cargo test --locked` against Postgres 16 on PRs and pushes to `main` (docs-only paths skipped), builds the image on PRs only, builds both clients and fails when `sdk/dist` is stale. `image.yml` publishes `ghcr.io/rmzlb/notifyd` (amd64 + arm64) on a `v*` tag; `release.yml` (cargo-dist) makes the GitHub Release, installers and Homebrew formula on a version tag; `publish-clients.yml` publishes npm and PyPI on a `clients-vX.Y.Z` tag (OIDC trusted publishing, versions of `package.json` and `clients/python/pyproject.toml` must match); `mcp-registry.yml` is manual, after the image is public.
- `/v1/health` exposes `version`, `commit` and `built_at_epoch` (`build.rs`: `GIT_COMMIT_SHA` or `git rev-parse`) to compare deployed instances. Bump `Cargo.toml` when the API contract changes.
- Pins (Rust and Alpine images by digest in the `Dockerfile`) move on purpose, together with `Cargo.lock`.

## Invariants

- **Migrations are additive only**: every instance migrates at boot on the same push; never drop or rename in the release that stops using a column.
- **Postgres only**: queue, SSE tickets (`sse_tickets`) and inbox fan-out (`NOTIFY`) live in the database, so replicas are allowed; outbound pacing (`EMAIL_RATE_PER_SEC`…) is per replica and `rate × replicas` stays under the provider limit.
- **Priority and pacing**: lanes `critical` / `normal` / `bulk`; a provider 429 pauses the channel for `Retry-After` without consuming an attempt; transient errors retry 30 s → 2 m → 10 m → 30 m → 2 h with jitter (`WORKER_MAX_ATTEMPTS`, default 5); permanent 4xx and suppressed recipients fail at once; a fallback email provider sits behind a circuit breaker.
- **Project isolation**: every row is scoped by `project_id`; a send on a channel outside the project's `channels` is refused (`channel_not_allowed`); the database stores only SHA-256 hashes of project keys (migration 020), keys are shown once and rotated with `rotate-key` / `revoke-secondary`.
- **Content retention**: a job's message content is dropped once sent (migration 026, `src/redaction.rs`), or at its delivery report for an SMS the fallback may still have to send (`src/sms_relay.rs`; without a report, at the hourly sweep past ten minutes); `failed` and `cancelled` jobs keep it 7 days for a retry, then are redacted.
- **Governance**: RFC 8058 one-click unsubscribe on marketing email, suppression scopes `all` / `marketing`, topics honoured at enqueue, send windows in the subscriber's timezone, audit log of every mutation and every MCP call, per-project rate limit.
- **Outbound URLs** (webhooks, Web Push endpoints) pass `validate_outbound_url` (`src/webhooks.rs`): loopback, private, link-local, CGNAT/Tailscale and multicast targets are refused.
- **Logs**: recipients masked (`src/pii.rs`), request paths logged without their query string, callback bodies and tokens never logged or stored.
- A `JWT_SECRET` left empty or at its placeholder is replaced by an ephemeral one at start-up: subscriber tokens then die with the process.

## Never

- Never write a secret value, a chat id or a token in this repository: variable names only (`docs/DEPLOYMENTS.md`, `docs/CONNECTORS.md`).
- Never put a JWT or an API key in a stream URL: the SSE stream accepts a one-time ticket only (`POST /v1/inbox/:id/stream-ticket`).
- Never fail over a `Permanent` error (invalid recipient, unverified sender): it would fail at any provider.
- Never add a dashboard, A/B testing or inbound email: deliberate non-goals (`docs/ROADMAP.md`).
- Never call a real provider from a test; mock the connector.

## Conventions

- Conventional commits (`feat:`, `fix:`, `docs:`, `chore:`…), default branch `main`. Files under 400 lines, functions under 50, explicit names, `anyhow::Result` inside, HTTP status codes at the API boundary (`CONTRIBUTING.md`).
- An API change updates `docs/API.md`, `docs/llms.txt` and, for a key endpoint, the README table. A new connector follows `CONTRIBUTING.md` § Adding a New Connector, `notifyd.toml.example` and `docs/CONNECTORS.md` included.

## Read before touching

- Deployments, inventory, instance creation, N-instance rules: `docs/DEPLOYMENTS.md`.
- Queue, retries, SSE tickets, workflow engine, key rotation: `docs/ARCHITECTURE.md`.
- Providers and their variables, switching provider, delivery callbacks: `docs/CONNECTORS.md`.
- Digest, MCP tools, read-only key, operating runbook: `docs/AGENT.md`, `skills/notifyd-operate/SKILL.md`.
- Endpoints: `docs/API.md`; plain-text contract for agents: `docs/llms.txt`.
- `SPEC.md` is the historical v1 design; the code and `docs/` win where they differ.
- Product and technical decisions, dated with their reason: `docs/decisions.md`. Read the relevant section before changing a behaviour; every new decision by rmzlb is added there in the same change.
- Pitfalls a reader of the code cannot see (deploy, clients, providers): `docs/agents/pitfalls.md`.
