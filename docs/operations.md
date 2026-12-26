# Operations

Installing, updating, backing up and stopping Not Another Business System (synthetic data only; no
production release yet). The release manifest is [`images.lock`](../images.lock): every
image pinned by digest, versioned together with `compose.yaml`. Each change
to `images.lock` on `main` gets a `YYYY.MM.DD.N` release tag. `nabsctl status`
shows the installed release, the checkout release and individual service differences.
There are three ways to install: `nabsctl` (recommended; this page), [Coolify](deploy.md#coolify)
and [Portainer CE](deploy.md#portainer-ce). Only `nabsctl` offers the operator panel, demo data
and one-command backups.

## Ground rules

- Linux amd64, Docker Engine 24 or newer with the Compose plugin 2.22 or newer, a local
  Unix-socket daemon, 8 GiB RAM and 20 GB of free disk space. `nabsctl init` warns about what
  is missing. Use one daemon and one Compose project name for the life of an installation.
- Images are pulled by the digests in `images.lock`; a normal install needs no build. Only the proxy
  publishes ports, on loopback unless `init --listen` says otherwise.
- Keep `.nabs/` (generated credentials, TLS keys) private (mode `0700`/`0600`),
  out of Git and logs.
- Never run `docker compose down --volumes` on a retained installation.

## Self-hosted install

The [quickstart](../README.md#quickstart) runs `nabsctl init` and `nabsctl up --profile all` in
the platform directory. `init` writes everything into `.nabs/` (git-ignored,
`0700`): `deployment.json` and `stack/` with

| File | Content |
|---|---|
| `compose.env` (`0600`) | Host, port, listen address and every database, NATS, Keycloak and S3 secret |
| `admin-password` (`0600`) | First-login password of the Keycloak user `admin` (temporary) |
| `install.json` (`0600`) | Host, port, listen address, the subject of `admin` and `company`, the random tenant and organization IDs of this installation. Installations made before `init` generated these IDs have no `company` and keep the fixed IDs |
| `secrets/` | Garage, model gateway and TLS keys, the mail and e-invoice hand-off keys, the Keycloak realm with `admin` |
| `tls/ca.pem` | Local CA of the site and gateway certificates; its key is not kept (see [Certificates](#certificates)) |
| `identity-policy.json` | Issuer, the first administrator `admin` and `principals_file`, where Registry keeps everyone's roles |
| `workspace-models.json`, `mail-analysis.json`, `embedding.json`, `approval.json`, `demo-oidc.json` | Assistant, mail analysis, search embeddings, observer and Workspace sign-in settings |

Files mounted into containers are `0644` inside the private directory because the
containers run as other users. `.nabs/` is the only copy of the secrets, so back it
up together with the volumes (see [Update, backup and restore](#update-backup-and-restore)). `init --host nabs.example.com [--port 443] [--listen 0.0.0.0]` sets the
public name; the certificate comes from the local CA, so import `tls/ca.pem` in browsers,
use [your own certificate](#certificates) or put a trusted TLS proxy in front. Running `init` again keeps the existing settings. Choose a new directory for
a different host, port or listen address.

`up [--profile sales|purchasing|inventory|manufacturing|diagnostics|all]` pulls the
images in `images.lock`, starts the core (MongoDB, NATS, Keycloak with PostgreSQL,
Master Data, Registry with the model gateway, Documents with Garage, Workspace UI, Caddy)
plus the profiles and waits until every health check passes. Only Caddy publishes
ports, and `up` prints the administration endpoints and whether they are exposed. `down` stops everything and keeps the data; `down --volumes` deletes it.
`compose -- ARGS` runs any Compose subcommand, e.g. `nabsctl compose -- logs keycloak`.

Users sign in through Keycloak at `https://HOST/` and are signed out after 2 hours without
activity, at the latest after 12 hours (set on every start by `identity-setup`). The Keycloak administration console and the
master realm are not served there: the console is at `https://HOST:8444/admin/`, published on 127.0.0.1 only (user
`admin`, password `KEYCLOAK_ADMIN_PASSWORD` in `compose.env`). From another machine, open
an SSH tunnel (`ssh -L 8444:127.0.0.1:8444 SERVER`) and let HOST resolve to 127.0.0.1 there.
`nabsctl up --expose-keycloak-admin` publishes it on the listen address instead; `update`
keeps the choice of the last `up`.

Users and roles are managed in the Workspace (Administration → Users and Roles) or with
the users API of Registry (`/v1/admin/users`, `/v1/admin/roles`). Keycloak keeps the
accounts; Registry keeps who has which role and writes the effective grants to the
`identity-principals` volume, which every owner re-reads within seconds. On its first
start Registry gives `admin` the Administrator role. Registry reaches Keycloak with the
client `nabs-users` (realm-management `view-users`, `manage-users`, `view-events`,
`view-clients`, `manage-clients`), whose secret `KEYCLOAK_USERS_CLIENT_SECRET` is in
`compose.env`; `identity-setup` creates or updates that client on every start.

Other systems (for example a CAD import) use **API accesses** (Administration → API
accesses, `/v1/admin/api-accesses`): Registry creates one Keycloak client per access with
the client credentials grant and gives it the chosen roles, never user management. The
secret is shown once; rotate or delete the access there. Such a system asks
`https://<host>/realms/nabs/protocol/openid-connect/token` for a token
(`grant_type=client_credentials`); see `docs/api-access.md` in core.

People can read with **their own AI program** over the Model Context Protocol (MCP). It is off until
an administrator switches it on per company (Administration → Companies): what a program reads
goes to the model set up in that program, not to the [AI provider](#ai-provider) configured here. Each
person then finds the address `https://<host>/mcp/<tenant>/<organization>` in the account menu under
**Own AI programs** and disconnects programs there. `identity-setup` creates the Keycloak client scope
and the client `nabs-mcp` on every start; `nabsctl update` is enough for existing installations.
Programs whose sign-in returns to a web address rather than to the person's own computer cannot
connect. With the installation's own certificate, the program must trust `.nabs/stack/tls/ca.pem`.
Registry logs each call as `mcp_tool_called` with the person, program and tool, without contents.

For the first administrator and for scripts, the same works on the command line while
the stack runs: `nabsctl user add --email E --first-name F --last-name L --role purchasing`
(prints once the link with which the person sets a password), `nabsctl user remove --email E`, `nabsctl user list` and
`nabsctl role list`. They run Registry's own checks inside its container, so the last user
administrator cannot be removed there either (exit status 10).

Start Sales and Inventory first, for example with `nabsctl up --profile all`.
`nabsctl demo-data [--users FILE]` loads the Backend's synthetic seed (articles, partners, stock, open quotations) through the owner APIs into three companies of the same tenant and applies roles and users from an operator file (see `--help`): the German machine builder Musterwerk in the installation's company, which the Workspace opens after sign-in, the English machine builder and the bookstore Buchhandlung am Beispielplatz (books with ISBN, author and publisher, stationery, a gift card, stock on shelves in one shop, one order waiting at the counter), both selectable in the company switcher. The installation's company must be empty; the file's roles and users apply to all three. A demo person, Lars Lager, books the stock and stays in all three with the warehouse role; nobody knows the password (the seed sets a random one). The file's users also get some working time of their own for the last days where a company records it. With an [AI provider](#ai-provider), `demo-data` also lets the other two companies use its models, on the same budget; if you connect the provider later, run `demo-data` again. `nabsctl reset` deletes the data volumes but keeps `.nabs/` and what the models cost this month, only on a deployment created with `nabsctl init --disposable`, and asks for the host name unless `--yes`.

On a disposable deployment the guided flows in the Workspace (help, then Guided flows) can fill in and save by themselves ("Show me"); anywhere else they only point, and the person saves. There the users file may also mark one user as the public demo account. Its password may be shorter than 12 characters, and the Keycloak login page shows "Demo access: EMAIL / PASSWORD" with a "Sign in as demo" button that fills in and submits the normal login form:

```json
{"roles": [{"name": "Visitor", "areas": {"*": "all", "administration": "read"}}],
 "users": [{"email": "demo@demo.example.com", "first_name": "Demo", "last_name": "User",
            "roles": ["Visitor"], "password_file": "demo.pw", "public_demo": true}]}
```

(`echo -n demo > demo.pw; chmod 600 demo.pw` next to the file.) The login name is the email. `demo-data` then sets the realm's password policy to `length(N) and notUsername` for a password of N < 12 characters, selects the login theme `nabs-demo-v1`, stores the account in the realm attributes that theme reads and sets the account's password from the file on every run, also for an existing account; its role comes from the file as for any user. Without `public_demo` in the file it puts back `length(12) and notUsername` and `nabs-v1`. `demo-data` refuses `public_demo` on a deployment that is not disposable, and more than one such user; those keep the standard policy. `nabsctl reset` starts with the standard realm again; run `demo-data --users` afterwards.

Open tasks ("Meine Aufgaben") belong to an area: the predefined roles `sales`, `purchasing` and `warehouse`, plus own roles that may do the step (such as `Visitor` above). With one person in an area everything is theirs; with two or more the tasks are shared, one person can take a task over and the others' tasks open again while that person is absent. To show this in the demo, give the file two people in purchasing, each with a password file:

```json
{"users": [{"email": "paula.purchase@demo.example.com", "first_name": "Paula", "last_name": "Purchase",
            "roles": ["purchasing"], "password_file": "paula.pw"},
           {"email": "ben.buyer@demo.example.com", "first_name": "Ben", "last_name": "Buyer",
            "roles": ["purchasing"], "password_file": "ben.pw"}]}
```

Roles are given by name or ID. The seed loads the open work (blocked and overdue purchase orders, unconfirmed ones, supplier invoices to check); a take-over or an absence is made by the people themselves in the Workspace (or an administrator sets an absence through `PUT /v1/admin/users/{id}/absence`), so `demo-data` loads none.

## AI provider

Without your own AI provider no model runs. The assistant then answers a few fixed questions
("Which quotations are open?") and prepares fixed requests ("Ship order 42") and clearly labelled
files; to anything else it says that model assistance is off. Everything else works (mail is
sorted by rules, search ranks by keywords). To connect a model, copy
`infrastructure/local-services/models.provider.example.yaml` outside Git, then set
`NABS_MODEL_GATEWAY_CONFIG` (the copy), `NABS_MODEL_PROVIDER_KEY_FILE` (a file with
the provider key) and `NABS_MODEL_EGRESS_INTERNAL=false` in `compose.env` and run
`nabsctl up` again with your usual profiles. `nabsctl` then starts the model gateway and adds
the model settings to `workspace-models.json`; set the prices there and run `nabsctl up`
once more. Removing `NABS_MODEL_GATEWAY_CONFIG` switches the model off again.

The deterministic test model (`infrastructure/local-services/models.mock.yaml`) gives
synthetic answers and is only for tests and development:
`NABS_MODEL_GATEWAY_CONFIG=./infrastructure/local-services/models.mock.yaml` chooses it.
Installations from before it needed a choice ran it by default; `nabsctl update` removes it
there and says so once.

With a provider configured, Documents also sorts each received mail with the gateway's
cheap, fast route `fast` (type, priority, a one-line summary, the articles a customer
asks for); give that route a small model in your copy. `nabsctl` switches this on by itself
once `NABS_MODEL_GATEWAY_CONFIG` is set. `DOCUMENTS_MAIL_ANALYSIS_CONFIG=off` in
`compose.env` switches it off (rules only). Route, monthly token limit and calls per minute
are in `mail-analysis.json` in the stack directory; edits stay. Without the model, or when
its budget is used up, mail is sorted by rules.

Document search ranks passages by meaning when your copy has the `embedding` route: add it
with your provider's embedding model (`model: openai/<model id>`, see the example) and run
`nabsctl up` again. `nabsctl` then switches the embeddings on by itself, and Documents takes
the vector size from the model's answers (`NABS_EMBEDDING_DIMENSIONS` in `compose.env` fixes
it instead). Without the route, search ranks by keywords. A model with another vector size
gets its stored vectors rebuilt in the background. `nabsctl update` renames the routes of earlier releases
(`erp-assistant`, `erp-reasoning`, `erp-fast`) once to `assistant`, `reasoning` and `fast`
in your copy and in the stack directory, and says so.

`model.scope` in `workspace-models.json` names the tenant and, in `organizations`, the companies
that may use the models. All of them share the routes, the limits and the monthly budget
(`model.budget.monthly_limit_micro_eur`, 20 EUR by default); data, permissions and conversations
stay separate per company, and a company that is not listed has no assistant. Add a company's ID
and run `nabsctl up` to release it. The budget covers the `assistant`, `reasoning` and `fast`
routes that Registry calls. Mail analysis has its own monthly token limit and search embeddings
have none, so set a limit at your provider or gateway for them.

Each model profile in `workspace-models.json` declares the input it accepts as
`openai.max_input_tokens`; the assistant sizes every prompt from it (about 2.5 bytes per
token, less the template), so no byte limit is needed. The `assistant` and `reasoning`
routes take up to 131,072, for example 64,000 for the assistant and 128,000 for reasoning
when the provider's models allow it; the `fast` route takes up to 32,768.
`model.assistant.limits` bounds one question. Without a value there, the defaults
apply: 8 model calls (`max_model_calls`, at most 12), 12 tool calls (`max_tool_calls`, at most
16), 90 s (`deadline_ms`: 90000, at most 120000), 1,536 output tokens per call
(`max_output_tokens`, 16–4,096), 131,072 tokens per question (`max_request_tokens`) and
1,048,576 per session (`session_token_limit`), 8 questions at a time (`max_concurrent`) and
120 model calls a minute (`model_calls_per_minute`). `max_input_bytes` (2,048–1,048,576) is
optional and only lowers the prompt size derived from the profile. A value written in the
file overrides its default. `nabsctl` writes 32,768 input tokens for the `assistant` and
`reasoning` routes, enough for the full description of what the assistant can do; below about
20,000 it gets a short one and understands less, so lower them only for a model with a smaller
context. The gateway file has its own
limits (`rpm`, `global_max_parallel_requests`): keep them at least as high. With a value outside these bounds the assistant stays off
(invalid limits).

For file-managed company mail, `secrets/mail.json` (or the file named by `NABS_DOCUMENTS_MAIL_FILE` in `compose.env`) lists the companies' mailboxes; keep it outside Git, then run `nabsctl up` with your usual profiles and test each mailbox in Administration. A company has 1 to 20 mailboxes, each with one or more purposes: `sales`, `purchasing`, `invoices_in` (supplier invoices), `invoices_out` (own invoices and reminders), `service` and `general`. Received mail is routed to the people of its purpose; sent mail leaves from the first enabled mailbox with the matching purpose, else from one with `general`; without either it is not sent. One mailbox may carry every purpose, or the company splits them:

```json
[{"tenant_id": "…", "organization_id": "…", "mailboxes": [
  {"id": "sales", "name": "Sales", "purposes": ["sales", "invoices_out", "general"],
   "imap": {"host": "imap.example.com", "port": 993, "tls": "tls", "user": "sales@example.com", "password": "…", "folder": "INBOX", "trash_folder": "Trash"},
   "smtp": {"host": "smtp.example.com", "port": 465, "tls": "tls", "user": "sales@example.com", "password": "…", "from": "sales@example.com"}},
  {"id": "invoices", "purposes": ["invoices_in"], "enabled": true,
   "imap": {…}, "smtp": {…}}]}]
```

`id` is 1–40 lowercase letters, digits or `-` and stays fixed for the mailbox; `name`, `enabled` (default `true`), `folder` (default `INBOX`) and `trash_folder` (default `Trash`; mail deleted in Not Another Business System is moved there and the folder is created when missing) are optional; `tls` is `tls`, `starttls` or `none`. The earlier form with one mailbox per company, `[{"tenant_id", "organization_id", "imap": {…}, "smtp": {…}}]`, stays valid: it is the mailbox `default` with every purpose.
Administrators can instead set a company's mailboxes in Administration → Mail; the passwords are encrypted with `secrets/documents-mail.key`, which nabsctl creates once and the backup keeps (without it they must be entered again), and the mail file still wins for the companies it lists. A mailbox set up before several mailboxes existed is taken over as `default`.

Supplier e-invoices attached to mail received in an `invoices_in` or `general` mailbox go to the supplier invoice check of Purchasing on their own. Documents signs each hand-off with `secrets/procurement-intake.key` (32 random bytes that nabsctl creates once, `nabsctl update` adds to older installations and the backup keeps), which Procurement reads to check it; without the `purchasing` profile the e-invoices stay with the mail. `documents-relay` publishes the mail events (received, matched, assigned, done, deleted) as `v1.business.<tenant>.documents.event.mail.<action>.v1` without the mail text.

For development only, `nabsctl up --build-from ../core --ui-from ../ui`
builds local images from sibling checkouts with `compose.build.yaml`.

## Update, backup and restore

`images.lock` is the release: a new platform checkout (`git pull`) brings new
image digests, Compose services and administrator permissions. `nabsctl update` applies it
to the installation: it adds settings that the new release generates and the installation
lacks to `compose.env` (existing values stay), gives the user `admin` the permissions of
`infrastructure/identity/administrator.json` in `identity-policy.json` (other users stay
as they are), pulls the images and recreates the remembered profiles, then waits for
health. It reports the new settings and the changed images. Back up and verify the bundle before pulling. Refresh the `nabsctl` binary as in the
[quickstart](../README.md#quickstart), then run `nabsctl update` and `nabsctl status`.

`nabsctl backup create` stops the stack for the time of the copy, writes
`.nabs/backups/TIMESTAMP/` (`0700`) and starts the stack again. The bundle holds
`stack.tar` (settings, secrets, certificates), one archive per volume (business and sign-in databases,
event streams, object storage, identity keys, managed grants and the Registry ledger), the `images.lock` it ran and
`backup.json` with the SHA-256 of every file. Copy the directory off the host.
`nabsctl backup verify DIR` checks the files against `backup.json` without Docker.

Quotations, order confirmations, delivery notes, invoices with their e-invoice and purchase orders
are stored as they were issued, in the databases the backup holds; no update changes them. The
first update to a release with this feature renders everything issued before once more and keeps
that from then on. If your own copy of an older document differs, for example because it printed a
time of day with the validity, the copy you sent counts. Quotations are valid through the whole day
they name: older ones that ended earlier that day now last until its end.

`nabsctl --root NEW backup restore DIR` restores into an empty deployment: it verifies the
bundle, requires the platform checkout to have the same `images.lock` (check out the
matching release first, then `update`), creates `NEW` if needed, refuses an existing
`stack/` or existing volumes, restores the files and volumes and starts the backed-up
profiles. Users sign in with their passwords from the time of the backup. To restore on
the same host, `down` the old deployment first; it keeps its data until
`down --volumes`.

## Certificates

The generated certificates of the site and the model gateway are valid for 825 days. `nabsctl up`,
`update` and `status` warn from 30 days before one expires. `nabsctl renew-certificates` issues new
ones and restarts the stack; users see the maintenance page meanwhile. The key of the local CA is
not kept, so this also makes a new CA: import the new `tls/ca.pem` wherever the old one was trusted
(browsers, [own AI programs](#self-hosted-install)).

To use a certificate from Let's Encrypt or your own CA for the site, copy the full chain and its
unencrypted key over the generated files and restart the proxy:

```sh
cp fullchain.pem .nabs/stack/tls/site.pem
cp privkey.pem .nabs/stack/secrets/site.key
nabsctl compose -- restart proxy
```

It must cover the installation's host name. Repeat this after each renewal, for example in a
certbot deploy hook. `up` and `status` warn about this certificate too; `renew-certificates` leaves it alone.

## Single services from the admin panel

With the `diagnostics` profile, the admin panel lists per service the installed image,
the one `images.lock` names and the previous one, and can restart, update or roll back
one service after a confirmation. Diagnostics hands these to the host agent:

```sh
nabsctl agent    # keep running, e.g. as a systemd service of the operator user
```

It listens on `.nabs/stack/agent/agent.sock` and admits only the Diagnostics
container (user 10001). An update pulls the image of the checked-out `images.lock`
(`git pull` first), recreates the service's containers and waits for health; if they do
not become healthy it returns them to the previous image. Master Data, Registry,
Documents, the Workspace UI, Sales, Purchasing, Inventory and Manufacturing are offered;
Diagnostics, Keycloak and the one-shot jobs follow `nabsctl update`. The agent logs every
operation with the acting user on stderr and keeps the latest 50 in
`stack/agent-history.json`, which the panel shows.

The agent is off unless started. It runs with the operator's Docker access, so it
limits individual service actions to these three operations. A confirmed release update
uses the separate sequence below. It takes the target image from
`images.lock` or the recorded previous image, never from the request. It listens on no
network port, and it admits only the Diagnostics container's user by kernel peer
credentials. A later `up` or `update` brings every service
to `images.lock` again.

### The whole stack to a newer release

Confirming a release automatically pauses access before the backup. No extra switch
or message is needed. A direct `nabsctl update` also pauses access. A healthy update
reopens access unless maintenance was already on. Meanwhile the maintenance page shows the
steps and which services wait, start or are ready, and opens the application at the end;
`/maintenance-progress.json` returns the same without sign-in. After failure or rollback, check
`nabsctl maintenance status` and service health before `nabsctl maintenance off`.
System can briefly lose its connection when its own services restart.

When platform `main` has a newer release (the agent looks every ten minutes), the admin panel
offers to update the whole installation after a confirmation. The agent runs one fixed
sequence: check free disk space (4 GiB), `nabsctl backup create`, fast-forward the platform
checkout to the release tag, download the `nabsctl` of `nabsctl-latest` (checked against its
SHA-256) into `stack/bin/nabsctl` and run its `update`, which waits for health. If applying the new release fails, it attempts to restore the checkout and run
`update` with the previous binary. Check `nabsctl status` and service health before resuming work. The backup stays.
If this happened with the release that made stock at locations part of the pool, update again
or restore the backup: located stock does not work with the older Inventory.
The agent updates only to the newest release it found itself, and only
from a checkout without local commits. After a verified update the agent exits so that
systemd starts it again; use the managed binary shown below to pick up the new version.

Before first starting the example unit, copy the installed binary as the operator:

```sh
install -Dm755 /usr/local/bin/nabsctl .nabs/stack/bin/nabsctl
```

Example unit `/etc/systemd/system/nabs-agent.service` (adjust user and paths):

```ini
[Unit]
Description=Not Another Business System host agent
After=docker.service

[Service]
User=nabs
WorkingDirectory=/opt/platform
ExecStart=/opt/platform/.nabs/stack/bin/nabsctl agent
Restart=always

[Install]
WantedBy=multi-user.target
```

## nabsctl

Build: `cargo build --locked --release -p nabsctl`. Global flags: `--root DIR`
(default `.nabs`, private, operator-owned), `--platform-dir DIR` (default `.`) and
`--output text|json`.
Errors go to stderr as text or, with `--output json`, as `{code, message}`; check the exit code first.

| Command | Purpose |
|---|---|
| `version`, `doctor` | CLI version; check config, the Docker and Compose versions and `/var/run/docker.sock`. |
| `init [--host NAME] [--port PORT] [--listen ADDR] [--disposable] [--dry-run]` | Create `deployment.json` (deployment ID) and the stack secrets in `stack/`. |
| `up [--profile …] [--build-from DIR --ui-from DIR] [--wait-timeout 600]`, `down [--volumes]`, `compose -- ARGS` | Run the self-hosted stack (see above). |
| `update [--wait-timeout 600]` | Bring the installation to this platform checkout. |
| `status` | Compare the installed release and services with the checkout; warn about expiring certificates. |
| `renew-certificates [--wait-timeout 600]` | Issue new certificates under a new local CA and restart the stack. |
| `maintenance on --reason "…" [--until 2030-01-02T18:00:00+01:00]` | Pause work. The reason and estimated end are public. The estimate never ends maintenance. |
| `maintenance status` / `maintenance off` | Inspect the hold or reopen access, even if the application is down. |
| `agent` | Handle confirmed service actions and whole-stack updates from Administration. |
| `user add`, `user remove`, `user list`, `role list` | Manage access through Registry. |
| `demo-data`, `reset` | Seed an empty company; reset only disposable deployments. |
| `backup create`, `backup verify DIR`, `backup restore DIR` | Back up, check and restore the whole installation. |
| `config validate`, `config show` | Inspect local metadata. |

Exit codes: `1` internal error, `2` usage, `3` I/O, `4` damaged backup, `5` images not published or backup of
another release, `6` invalid input, `7` not initialized, `8` conflict (also: restore target
not empty), `9` runtime or backup failure, `10` access refused, `11` reset refused,
`12` company already populated. The runtime and orchestration commands
print their own output, so the cause of a failure is on stderr.

## Network access

Only the proxy publishes ports: the Workspace on `127.0.0.1:443` by default and
the identity console separately on `127.0.0.1:8444`. Keep the console private.
For a separate TLS edge, verify upstream TLS against the installation CA, preserve
the configured host and origin, and keep the service and storage ports private.

## Container topology

`compose.yaml` holds the self-hosted stack; services without a profile are the core.
One MongoDB holds a logical database per owner (single-member replica set, no
failover); one NATS with JetStream carries events.

| Service | Role | Profile | Volume |
|---|---|---|---|
| `mongo` (+ `mongo-init`, `mongo-users`) | Database, replica set and per-owner users | core | `mongo-data` |
| `nats` (+ `delivery-init`), `article-relay`, `article-receipts` | Broker, streams; Article outbox → NATS → receipts | core | `jetstream-data` |
| `keycloak` (+ `keycloak-db`, `identity-keys`, `identity-setup`) | Login; realm keys published to the owners | core | `keycloak-db`, `identity-keys` |
| `master-data`, `documents` (+ `object-storage`), `documents-relay` | Articles, partners, images; private document storage and company mail; publishes mail events | core | `object-data` |
| `registry` (+ `registry-peer`) | Assistant, roles and managed grants | core | `registry-ledger`, `identity-principals` |
| `model-gateway`, `registry-ledger` (+ `model-mock`, the test model) | Model gateway and budget of the assistant | `model` (`model-mock`), chosen by `nabsctl` from `NABS_MODEL_GATEWAY_CONFIG` | — |
| `ui`, `proxy` | Workspace and TLS proxy | core | — |
| `sales`, `sales-relay`, `sales-shipments` | Quotations, orders; publishes confirmed orders | `sales` | — |
| `procurement`, `procurement-relay`, `procurement-purchase-receipts` | Purchase orders, supplier quotes and invoices | `purchasing` | — |
| `inventory`, `inventory-worker`, `inventory-purchase-worker`, `inventory-purchase-relay` | Stock, reservations, receipts, shipments | `inventory` | — |
| `manufacturing` | Articles, BOMs, production runs | `manufacturing` | — |
| `diagnostics` | Health checks and host agent requests | `diagnostics` | — |

Validate without starting:
`python3 -B tests/integration/self_host.py --nabsctl target/debug/nabsctl --check-config`.
