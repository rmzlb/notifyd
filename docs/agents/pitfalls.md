# Pitfalls — notifyd

Facts a reader of the code cannot see. Part of `../../AGENTS.md`; dated decisions are in `../decisions.md`.

## Deploying

- A push to `main`, even docs-only (CI skips those paths, Dokploy does not), redeploys every autodeploy instance in 4 to 8 minutes; the Dokploy queue can take more than 10 minutes. Check `/v1/health` (`commit`) on each instance afterwards.
- The sqare + HelmAI instance does not follow `main`: it deploys a feature branch with autodeploy off and no GitHub webhook, so a push triggers nothing there; trigger its compose from the Dokploy API (token read from stdin, never in argv), then check the compose checkout and a healthy container. ⚠ à vérifier : the inventory in `../DEPLOYMENTS.md` is stale on this point and lists no Renium instance (noted 2026-12-20, table not rewritten).
- In a Dokploy compose, the `environment:` block is an allowlist: a variable set in the panel but absent from `docker-compose.yml` never reaches the process.
- `build.rs` reads the commit with `git rev-parse` inside the build context: from a git worktree `.git` is a file and the image reports `unknown`; test `docker build` from a clone.
- sqlx 0.9 applies a missing migration version later but refuses two equal versions at boot: number new migrations around open PRs (026 was taken because another branch carried 025).
- Merging a stacked PR with `--delete-branch` closes the child PR: retarget the child on `main` before deleting its base.
- Over `ssh host 'bash -s' <<EOF`, a `docker exec -i` swallows the rest of the script: use `</dev/null` or drop `-i`.

## Clients and docs

- `sdk/dist` is committed; the `clients` CI job fails when `pnpm build:sdk` produces a diff. The client config key is `url` (`createNotifydClient({ url, apiKey })`), not `baseUrl`.
- TypeScript stays on 6.x (`package.json`): TypeScript 7 breaks tsup's `dts` generation.
- `clients/python`: `AsyncNotifyd` is generated from `Notifyd` (`_make_async`), so every public method of `Notifyd` must stay a single `return self._request(...)`.
- The workflow grammar is authoritative in `src/db.rs::WorkflowStep` (`send`, `delay {duration_secs}`, `condition {...}`, `digest {...}`), not in `docs/llms.txt`; for API docs, read the Rust handler.

## Providers

- Production SMS of the sqare + HelmAI instance go through Twilio (`SMS_PROVIDER=twilio`); the smsmode key is set but the switch was never made (verified 2026-11-02; decision in `../decisions.md` § SMS).
- smsmode: a key sends through the channel that carries it, and a channel's flow (MARKETING / TRANSACTIONAL / OTP) cannot change after creation; `GET /sms/v1/messages` without `searchBy[encoding]=UNICODE` returns GSM7 messages only; a reply is attached to the last MT sent to that phone, not to the one being answered.
- Resend's documented test recipients (`bounced`, `complained`, `delivered` at `resend.dev`, a `+label` allowed) cost no sender reputation. The Resend key exists only in the notifyd container.
