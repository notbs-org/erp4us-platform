<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://notbs.org/brand/horizontal-dark.svg">
  <img src="https://notbs.org/brand/horizontal-light.svg" alt="Not Another Business System" width="420">
</picture>

# Not Another Business System Platform

Self-host the open-source ERP [Not Another Business System](https://github.com/notbs-org/core) with `nabsctl`,
[`compose.yaml`](compose.yaml) and the images pinned in [`images.lock`](images.lock).
Early development: use synthetic data only.

## Quickstart

On an x86-64 Linux host with the local container daemon and Compose plugin:

```sh
git clone https://github.com/notbs-org/platform
cd platform
curl -fsSL -o nabsctl https://github.com/notbs-org/platform/releases/download/nabsctl-latest/nabsctl
sudo install -m 0755 nabsctl /usr/local/bin/nabsctl
nabsctl init
nabsctl up --profile all
nabsctl status
```

Trust `.nabs/stack/tls/ca.pem` locally. Open <https://nabs.localhost> as `admin`
with the temporary password from `.nabs/stack/admin-password`. `nabsctl down`
stops the stack and keeps the data.

Without your own AI provider the assistant is off: it says so instead of answering, and
everything else works (mail is sorted by rules, search ranks by keywords). To switch it on,
configure a provider as described in [operations](docs/operations.md#ai-provider).

See the [installation guide](https://notbs.org/docs/install/) and
[operations](docs/operations.md) for profiles, demo data, access, updates and recovery.

### Coolify and Portainer

Already running Coolify or Portainer Community Edition? Deploy
[`deploy/compose.yaml`](deploy/compose.yaml) from this repository at a release tag and set
`NABS_HOST` and `NABS_ADMIN_PASSWORD`; nothing else is installed on the host. Steps, updates
and backups: [docs/deploy.md](docs/deploy.md).

## Develop

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --locked -p nabsctl
python3 -B tests/integration/self_host.py --nabsctl target/debug/nabsctl --check-config
```

Licensed under [Apache-2.0](LICENSE). See [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md).
