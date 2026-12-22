<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://notbs.org/brand/horizontal-dark.svg">
  <img src="https://notbs.org/brand/horizontal-light.svg" alt="Not Another Business System" width="420">
</picture>

# Not Another Business System Platform

Self-host the open-source ERP [Not Another Business System](https://github.com/notbs-org/core) with `nabsctl`,
[`compose.yaml`](compose.yaml) and the images pinned in [`images.lock`](images.lock).
Early development: use synthetic data only.

## Install

| Method | For | Guide |
|---|---|---|
| `nabsctl` (recommended) | Any Linux host with Docker; one-command backups, guided updates, demo data, operator panel | [Quickstart](#quickstart), [operations](docs/operations.md) |
| Coolify | You already run Coolify: deploy from this repository | [docs/deploy.md](docs/deploy.md#coolify) |
| Portainer CE | You already run Portainer: a stack from this repository | [docs/deploy.md](docs/deploy.md#portainer-ce) |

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

Without your own AI provider no language model runs. The assistant then answers a few fixed
questions ("Which quotations are open?") and prepares fixed requests and clearly labelled files,
such as a customer's inquiry with article numbers and quantities. Everything else works (mail is
sorted by rules, search ranks by keywords). To connect a model, configure a provider as described
in [operations](docs/operations.md#ai-provider).

See the [installation guide](https://notbs.org/docs/install/) and
[operations](docs/operations.md) for profiles, demo data, access, updates and recovery.

## Develop

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --locked -p nabsctl
python3 -B tests/integration/self_host.py --nabsctl target/debug/nabsctl --check-config
```

Licensed under [Apache-2.0](LICENSE). See [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md).
