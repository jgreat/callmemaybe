# callmemaybe

On call clone app - call me when we see an alert come in.

A small, single-binary pager. Grafana sends alerts to it as webhooks, and it
calls whoever is on call. The callee presses 1 to acknowledge; if nobody
acknowledges, it calls again and escalates through a configured chain. Paging
by text message is optional (see [Texting](#texting-optional)).

```
Grafana ──webhook──▶ callmemaybe ──REST──▶ Twilio ──☎ / SMS──▶ on-call engineer
                         ▲                                        │
                         └──── /callbacks (pressed 1, reply) ◀────┘
```

## How it works

- **Incidents.** One incident is opened per Grafana alert group (`groupKey`).
  Repeat `firing` notifications update it without paging again. A `resolved`
  notification closes it and stops any pending pages. Each incident also gets a
  short `number` (#1, #2, ...) for replying to texts.
- **Schedule.** A rotation steps through `rotation.members` once per
  `shift_length`, starting at `rotation.start`. `overrides` replace the rotation
  for a time window.
- **Escalation.** Each step pages a target (`oncall`, `next` (the next person in
  rotation), or a person's name) `attempts` times, by phone call (`via: call`,
  the default) or, if [texting](#texting-optional) is on, by text (`via: sms`).
  It waits `ack_timeout` after each page; a step can set its own. After the
  last step, the whole chain runs again `repeat` more times, then paging stops.
- **Silences.** A [silence](#silences) holds all paging for a while, for
  planned maintenance or an outage that is already being worked. Incidents are
  still opened, acknowledged and resolved; when the silence ends, whatever is
  still unacknowledged pages from where its escalation left off.
- **Durability.** Incidents and escalation progress are stored in SQLite, so a
  restart picks up where it left off.
- **Providers.** Calls and texts go through the `Provider` trait
  ([src/provider/mod.rs](src/provider/mod.rs)). Two providers are included:
  `twilio`, and `log`, a dry run that places no calls and sends no texts.

## Configuration

See [config.example.yaml](config.example.yaml). Anywhere in the file, `${VAR}`
is replaced with the value of environment variable `VAR`; use this for
secrets. The config path comes from the first CLI argument, then
`$CALLMEMAYBE_CONFIG`, and defaults to `config.yaml`.

### Grafana

Create a **Webhook** contact point:

- URL: `https://<public_url>/webhook/grafana`
- Authorization header: scheme `Bearer`, credentials = `webhook_token`

Route the alerts that should page someone to that contact point. Grafana's
group-by setting controls what counts as one incident.

### Twilio

In the [Twilio console](https://console.twilio.com):

1. **Buy a phone number** with Voice capability (Phone Numbers → Buy a number).
   Put it in `provider.from_number` in E.164 format (`+15551234567`). Leave the
   number's "A call comes in" setting alone: callmemaybe only places outgoing
   calls.
2. **Copy the Account SID and Auth Token** from the console's home page into
   `provider.account_sid` and `provider.auth_token`. Use the main Auth Token,
   not an API key: it also checks the signature on Twilio's callbacks.
3. **Allow calls to your on-call numbers' countries** under Voice → Settings →
   Geo permissions.
4. **On a trial account**, Twilio only calls numbers listed under Phone Numbers
   → Verified Caller IDs, and plays a trial message that asks the callee to
   press a key before the alert is read. Upgrade the account to remove both.

You don't set a callback URL in Twilio for calls. Each call carries its own,
`<public_url>/callbacks/twilio/gather/<incident id>`, which Twilio POSTs the
keypress to. For that to work:

- `server.public_url` must be reachable from the internet, with the exact scheme
  and host Twilio will call.
- A proxy in front must pass `/callbacks/...` through without rewriting the
  path. Twilio signs the full URL, and callmemaybe checks the signature
  against `public_url` plus the request path. Rewriting the Host header is fine.

To test, page yourself with `POST /api/incidents` (see [API](#api)) and press 1.
If the log shows `rejected Twilio callback with invalid signature`, compare the
URL in that warning with the request URL in Twilio's logs (Monitor → Logs →
Calls). If Twilio can't reach the callback, its log shows error 11200.

### Texting (optional)

callmemaybe can also page by text message, and people acknowledge by replying.
It's off by default because texting US phones needs carrier registration (see
below), which asks for a registered business. Calls work without any of this.

While texting is off, `via: sms` steps call instead, so you can write the
escalation you want now and switch texting on once registration is approved.
Replies that reach the messaging webhook are rejected (404) and acknowledge
nothing.

**How it works.** A text reads like `[callmemaybe #42] DiskFull ... Reply ACK
to acknowledge.` Each incident has a short number (#1, #2, ...). Replying `ACK`
(any case) acknowledges every unacknowledged incident that has been paged to
you, by call or text, so one reply covers several alerts firing at once.
`ACK 42` acknowledges only #42, for example to take over a teammate's incident.
Only numbers listed under `people` can acknowledge by text. A call can be
acknowledged by text and a text by call.

**To turn it on:**

1. **Give the Twilio number SMS capability** (most local and toll-free numbers
   have it) and allow your on-call numbers' countries under Messaging →
   Settings → Geo permissions. Texts come from the same `from_number` as calls.
2. **Set the number's messaging webhook.** On the number's configuration page,
   under Messaging, set "A message comes in" to Webhook,
   `<public_url>/callbacks/twilio/sms`, HTTP POST. Replies arrive there.
3. **Register for US texting.** Texts to US phones need A2P 10DLC registration
   for a 10-digit number (Messaging → Regulatory Compliance), or toll-free
   verification for a toll-free number. Unregistered texts are blocked. This
   applies to internal alerts too, not only marketing. Both forms ask for
   links to SMS terms and a privacy policy, and how people opt in; callmemaybe
   can serve all three (see below).
4. **Switch it on and use it:**

   ```yaml
   provider:
     type: twilio
     # ...
     sms: true
   people:
     - { name: carol, phone: "+15550000003", sms: false }  # never texted
   escalation:
     steps:
       - target: oncall
         via: sms
         ack_timeout: 2m
       - target: oncall
         attempts: 2
   ```

On a trial account, Twilio only texts verified numbers and prefixes texts with
a trial notice.

Twilio handles STOP, START and HELP itself; someone who replies STOP gets no
more texts from the number until they reply START. Set `sms: false` on a person
who replied STOP or hasn't agreed to texts: `via: sms` steps call them instead,
still waiting that step's `ack_timeout`.

To test, page yourself with `POST /api/incidents` and reply `ACK`. Rejected
replies show in Twilio's logs under Monitor → Logs → Messaging.

#### SMS terms, privacy policy and consent form

Registering to send texts to US phones (A2P 10DLC, or toll-free verification)
requires public links to SMS terms and a privacy policy, and a description of
how people opt in. callmemaybe serves simple versions of all three when
`legal` is set in the config:

```yaml
legal:
  organization: Example Corp
  support_email: oncall@example.com
```

| Page | URL |
|---|---|
| Terms and conditions | `<public_url>/legal/sms-terms` |
| Privacy policy | `<public_url>/legal/sms-privacy` |
| Consent form, to print and sign | `<public_url>/legal/sms-consent` |

The text is in [templates/legal/](templates/legal/) and is compiled into the
binary. Review it against your organization's own policies before you submit
the links; to change it, edit the templates and rebuild. Without `legal`, these
pages return 404.

## API

Requires `Authorization: Bearer <api_token>`. If `api_token` is unset or empty,
the API is disabled.

| Method | Path | |
|---|---|---|
| GET | `/api/oncall` | who is on call now, until when, the backup, and the active silence (`silenced`, or null) |
| GET | `/api/incidents[?all=true]` | open incidents (or all) |
| GET | `/api/incidents/{id}` | incident plus its page attempts (`calls`, each with `channel`: `call` or `sms`) |
| POST | `/api/incidents` | `{"title": "...", "summary": "..."}`: page now (useful for testing) |
| POST | `/api/incidents/{id}/ack` | acknowledge (`{"by": "name"}` optional) |
| POST | `/api/incidents/{id}/resolve` | resolve |
| POST | `/api/silences` | hold all paging; see [Silences](#silences) |
| GET | `/api/silences[?all=true]` | active silences (or all, newest first) |
| DELETE | `/api/silences/{id}` | end a silence now (`{"by": "name"}` optional) |

`GET /healthz` is unauthenticated.

### Silences

A silence holds every page, calls and texts, until it ends. Give how long it
lasts (`for`, a whole number followed by `s`, `m`, `h` or `d`) or when it ends
(`until`, an RFC 3339 time), but not both. Each silence can last at most 7
days.
`reason` (up to 500 characters) and `by` (up to 100, default `api`) are
optional.

```sh
curl -X POST https://pager.example.com/api/silences \
  -H 'Authorization: Bearer <api_token>' -H 'Content-Type: application/json' \
  -d '{"for": "2h", "reason": "db maintenance", "by": "alice"}'
```

While a silence is active, incidents are still opened, updated, acknowledged
and resolved, but nobody is paged and escalation doesn't move on. A call or
text that was already being sent when the silence started still goes out.
When the silence expires, or is ended early with `DELETE /api/silences/{id}`,
every incident that is still unacknowledged pages at once, from the step it
had reached. If silences overlap, paging is held until the last one ends, so
removing one of them doesn't resume paging while another is still active.

Silences are kept in the database, so they survive a restart. Starting,
removing and the end of a silence are logged.

Silences apply to all paging. To stop one alert from reaching callmemaybe at
all, use a silence in Grafana instead.

## Development

The easiest setup is the dev container ([.devcontainer/](.devcontainer/)). Open
the repo in VS Code and choose **Reopen in Container**. You get the Rust
toolchain pinned in [rust-toolchain.toml](rust-toolchain.toml), plus clippy,
rustfmt, rust-analyzer, helm, kubectl, and the host's Docker.

```sh
cargo test
cargo run -- .devcontainer/config.dev.yaml   # log provider, no real calls

# Simulate Grafana firing an alert:
curl -X POST localhost:8080/webhook/grafana \
  -H 'Authorization: Bearer dev-webhook-token' -H 'Content-Type: application/json' \
  -d '{"status":"firing","groupKey":"demo","commonLabels":{"alertname":"DiskFull"},"alerts":[{"status":"firing"}]}'
curl localhost:8080/api/incidents -H 'Authorization: Bearer dev-api-token'
```

### Lint checks

[scripts/lint.sh](scripts/lint.sh) runs `cargo sort`, `cargo fmt`,
`cargo clippy -D warnings`, `cargo deny check advisories`, `helm lint`, hadolint
and actionlint. This script runs lint checks only, not CI's tests or image
build; `cargo sort` is an additional local-only check. The dev container
installs every tool it needs. Elsewhere you need `cargo`, `cargo-deny`, `helm`,
`hadolint` and `actionlint` on your PATH, plus `cargo install cargo-sort --locked`.

`cargo deny check advisories` fails on any dependency, direct or transitive,
with a RustSec advisory: a security vulnerability, or a crate flagged
unmaintained or unsound. It also fails on yanked crate versions. To accept a
specific advisory, add it to `ignore` in [deny.toml](deny.toml) with a reason.

```sh
scripts/lint.sh         # check everything
scripts/lint.sh --fix   # let cargo sort and cargo fmt fix files first
```

To run it before every commit: `ln -s ../../scripts/lint.sh .git/hooks/pre-commit`.

## CI

[.github/workflows/ci.yaml](.github/workflows/ci.yaml) runs on every PR and push
to `main`:

- `cargo fmt --check`, `clippy -D warnings`, and `cargo test`
- `cargo deny check advisories` (vulnerable, unmaintained, unsound or yanked crates)
- `helm lint`
- a Docker build

CI builds the Docker image but doesn't push it; images are published only by
releases.

### Releases

1. Each push to `main` (a merged pull request) runs [tag.yaml](.github/workflows/tag.yaml),
   which bumps the patch version and pushes the new tag, for example `v0.1.3` to
   `v0.1.4`. To bump further, put `#minor` or `#major` in the merge commit
   message.
2. The new tag runs [on_tag.yaml](.github/workflows/on_tag.yaml), which publishes:
   - the image `ghcr.io/jgreat/callmemaybe:<tag>` (and `:sha-<short>`)
   - the Helm chart `oci://ghcr.io/jgreat/charts/callmemaybe`, version `<tag>`
   - a GitHub release with generated notes

Tagging needs a repository secret named `ACTIONS_TOKEN`: a fine-grained personal
access token for this repository with **Contents: read and write**. GitHub does
not let a tag pushed with the default `GITHUB_TOKEN` trigger other workflows.

## Deploying (Kubernetes)

Each [release](https://github.com/jgreat/callmemaybe/releases) publishes a
public container image and Helm chart to GitHub's container registry, both
tagged with the release version (for example `v0.0.10`):

- Image: `ghcr.io/jgreat/callmemaybe:<version>`
- Chart: `oci://ghcr.io/jgreat/charts/callmemaybe`

```sh
VERSION=v0.0.10  # pick one from the releases page
CHART=oci://ghcr.io/jgreat/charts/callmemaybe

# Start from the chart's default values.
helm show values "$CHART" --version "$VERSION" > my-values.yaml

helm upgrade --install callmemaybe "$CHART" --version "$VERSION" \
  --namespace callmemaybe --create-namespace -f my-values.yaml
```

Always pass `--version`, including the leading `v`: Helm can't pick the latest
release on its own because the versions start with `v`. The chart runs the image
of the same version unless you set `image.tag`.

To deploy the chart from a checkout instead, set the image tag yourself, since
the chart's version in the repo isn't a published one:

```sh
helm upgrade --install callmemaybe charts/callmemaybe \
  --namespace callmemaybe --create-namespace \
  -f my-values.yaml --set image.tag="$VERSION"
```

Put the app config under `config:` in your values file. Secrets go in
`secret.values` or in an existing Secret (`secret.existingSecret`); its keys
become environment variables for `${VAR}` substitution. The Deployment is pinned
to one replica with the `Recreate` strategy because SQLite and the escalation
loop are single-instance.

The chart has two ingresses, each with its own `enabled`, `className`,
`annotations`, `host` and `tls`:

- `ingress.webhooks` routes `/webhook` (Grafana), `/callbacks` (the voice
  provider) and `/legal` (the SMS terms pages). It must be reachable from the
  internet, and `config.server.public_url` must point at its host.
- `ingress.api` routes `/api`. It can use a different host or ingress class to
  keep the API internal.

Nothing else, such as `/healthz`, is routed.
