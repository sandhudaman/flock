# Flock

Flock is a personal two-way calendar sync on one Cloudflare Worker. It is not Sync Penguin and does not send data to them.

The worker stores account credentials as encrypted blobs in D1. The database stores ids, hashes, and cursors, not guest lists. Attendees are never copied.

## Prerequisites

- rustup
- `rustup target add wasm32-unknown-unknown`
- Node
- npx wrangler

## Commands

Run these from `/Users/dsingh/Developer/flock`:

```
cargo test -p flock-core
npx wrangler d1 create flock
npx wrangler d1 migrations apply flock --local
npx wrangler d1 migrations apply flock --remote
cp .dev.vars.example .dev.vars
npx wrangler dev
npx wrangler secret put APP_PASSWORD
npx wrangler secret put TOKEN_KEY
npx wrangler secret put GOOGLE_CLIENT_ID
npx wrangler secret put GOOGLE_CLIENT_SECRET
npx wrangler secret put MICROSOFT_CLIENT_ID
npx wrangler secret put MICROSOFT_CLIENT_SECRET
npx wrangler deploy
```

`npx wrangler d1 create flock` prints a database id. Paste that value over `local-dev-placeholder` in `database_id` in `wrangler.toml`.

`.dev.vars` is for `npx wrangler dev`. `APP_PASSWORD` is the login password. `TOKEN_KEY` signs the session cookie and encrypts account secrets. Use a long random string for each. Production uses the `npx wrangler secret put` commands above.

## OAuth

Register these redirect URIs on the Google and Microsoft apps:

- `https://<worker>/oauth/google/callback`
- `https://<worker>/oauth/microsoft/callback`

## Calendars and sync

iCloud uses an app-specific password and the server `https://caldav.icloud.com`.

ICS is read-only.

Preview a flow before the first write. More than 25 deletes in one run is refused. The flow stays unwritten and `last_summary` is `needs review`.

Recurrence is a simple rule: frequency, interval, weekdays, until, and count.

The cron trigger is every 15 minutes (`*/15 * * * *`). Some plans only allow hourly crons. If deploy rejects the 15-minute schedule, change that entry in `wrangler.toml` to `0 * * * *`.

`at`, `next_run_at`, and `last_run_at` are unix seconds stored as text.
