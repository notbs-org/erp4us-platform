# Coolify and Portainer

[`deploy/compose.yaml`](../deploy/compose.yaml) runs Not Another Business System from
this repository in Coolify or Portainer Community Edition, without `nabsctl`, Rust or
Python on the host. `nabsctl` stays the recommended installation: only it offers
backups with one command, guided updates, demo data and the operator panel.
Early development: use synthetic data only.

The file is generated from [`compose.yaml`](../compose.yaml) and
[`images.lock`](../images.lock) and runs the same pinned images. Its first service,
`nabs-init`, is the published image `ghcr.io/notbs-org/nabs-init` pinned in `images.lock`
(built from `deploy/Dockerfile` by `.github/workflows/init-image.yml`), so nothing is built
on your server. It runs once before every start: on the first start it creates the
installation and its secrets in the volume `nabs-state`, on every later start it keeps them
and places the configuration files into the services' volumes. It runs without network and
without access to the container daemon.

## Settings

| Variable | Default | Meaning |
|---|---|---|
| `NABS_HOST` | required | Host name users open, such as `erp.example.com`. Fixed after the first start. |
| `NABS_ADMIN_PASSWORD` | required | First password of the user `admin`, at least 12 characters. Used only on the first start. |
| `NABS_PORT` | `443` | Port in the address users open. Fixed after the first start. |
| `NABS_LISTEN` | `127.0.0.1` | Address the two published ports bind to. |
| `NABS_HTTP_PORT` | `8081` | Plain HTTP for a TLS proxy in front. |
| `NABS_HTTPS_PORT` | `8443` | HTTPS with the installation's own certificate. |

Everything else (database, storage, identity and service secrets) is generated once by
`nabs-init`; no secret is in the repository or in the compose file. Only `proxy`
publishes ports. Ports 80 and 443 stay free for Coolify or another proxy.

Requirements: x86-64 Linux, Docker Engine 24 or newer, 8 GiB RAM, 2 cores, 20 GB disk.
NABS_HOST must resolve to the host. All business areas run. Measured on a 4-core,
16 GiB test machine: the first deploy is healthy after about 1.5 minutes, and all
containers together use about 0.9 GiB of memory after the first sign-in.

## Coolify

1. Project → **Add Resource** → **Public Repository**:
   `https://github.com/notbs-org/platform`.
2. **Branch**: the release tag, such as `2026.12.21.1`. **Build Pack**: Docker Compose.
   **Base Directory** `/deploy`, **Docker Compose Location** `/compose.yaml`.
3. In the service list set the domain of `proxy` to `https://erp.example.com:8081`
   (Coolify terminates HTTPS and forwards to port 8081 in the container). Leave the
   other services without a domain.
4. **Environment Variables**: `NABS_HOST=erp.example.com` and `NABS_ADMIN_PASSWORD`.
5. **Deploy**. The first deploy takes a few minutes; Coolify shows the resource as
   healthy when all services are.

## Portainer CE

1. **Stacks** → **Add stack** → **Repository**.
2. Repository URL `https://github.com/notbs-org/platform`, reference
   `refs/tags/2026.12.21.1` (the release tag), compose path `deploy/compose.yaml`.
3. **Environment variables**: `NABS_HOST` and `NABS_ADMIN_PASSWORD`, and for the
   way users reach it:
   - Behind your reverse proxy on the same host: keep the defaults and forward
     `https://NABS_HOST` to `http://127.0.0.1:8081`. The proxy must pass `Host`
     and `X-Forwarded-Proto`.
   - To evaluate without a proxy: `NABS_PORT=8443` and `NABS_LISTEN=0.0.0.0` (or
     keep loopback on your own machine), then open `https://NABS_HOST:8443`. The
     browser warns about the installation's own certificate authority.
4. **Deploy the stack**. Portainer pulls the images and starts the services.

## First sign-in

Open `https://NABS_HOST` and sign in as `admin` with `NABS_ADMIN_PASSWORD`.
Keycloak asks for a new password right away; the first one stops working. The
`nabs-init` log shows the address, never the password.

`NABS_ADMIN_PASSWORD` is only this first password: after the first start it is not used
again. Coolify passes every variable of the application to every container, so it is
visible in their environment there; that is harmless once `admin` has chosen a new
password. Keep the variable set: the file requires it for every deploy.

## Update

Change the branch (Coolify) or the reference (Portainer) to the new release tag and
redeploy (Portainer: **Pull and redeploy**). `nabs-init` keeps the secrets and data
and places the new configuration. Back up first.

Changing `NABS_HOST` or `NABS_PORT` after the first start stops `nabs-init` with an
error; the services do not start. Set the old value again.

## Backup and restore

The data is in the named volumes `nabs-state`, `mongo-data`, `jetstream-data`,
`object-data`, `keycloak-db`, `identity-keys`, `identity-principals` and
`registry-ledger` (Coolify prefixes them with the resource UUID). The `config-*`
volumes are created again by `nabs-init` and need no backup.

To back up, stop the stack, copy every listed volume, for example with
`docker run --rm -v VOLUME:/v -v "$PWD":/b alpine tar -C /v -czf /b/VOLUME.tgz .`,
and start it again. Coolify's and Portainer's own backups do not cover these volumes.

To restore, deploy the same release with the same `NABS_HOST` and `NABS_PORT`, stop
it, unpack every archive into its empty volume and start it again. Users sign in with
their passwords from the time of the backup.

Rollback: deploy the earlier release tag and restore its backup. Releases before
`2026.12.20.2` cannot read newer data; going back across it needs the backup from
before the update.

## Troubleshooting

| Symptom | Cause and fix |
|---|---|
| Deploy fails with `Set NABS_HOST` or `Set NABS_ADMIN_PASSWORD` | Set the variable. |
| `nabs-init` exits with `cannot change` | `NABS_HOST` or `NABS_PORT` differ from the first start; set them back. |
| `nabs-init` exits with `is not mounted` | The compose file was edited; deploy it unchanged. |
| Sign-in loops or fails with an issuer error | The address users open must be exactly `https://NABS_HOST` (with `:NABS_PORT` when not 443), and the proxy in front must pass `Host` and `X-Forwarded-Proto`. |
| A service stays unhealthy | Check its log; services wait for MongoDB, NATS and Keycloak, which take up to two minutes on the first start. |

The assistant is off: the file has no model, and the Workspace says so instead of
answering. Business areas, search by keywords and mail without analysis work without it.
For your own AI provider, install with `nabsctl` for now (see
[operations](operations.md)). Also not available in this file: the operator panel (service
updates and diagnostics need the `nabsctl` host agent) and demo data. The Keycloak admin
console is not published.

Each service gets its configuration files in its own `config-*` volumes, one per directory
it reads them from. Fewer volumes would need volume subpaths (Docker 26 and newer), which
some hosts do not have yet.
