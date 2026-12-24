# Keycloak login theme

`themes/nabs-v1` is the Keycloak login theme with the logo, the installation's own
text (Administration → letterhead; kept as the description of the client
`nabs-workspace`), a link to the documentation below the form and, on wide screens, a decorative process
panel: quotation, order, purchase, goods receipt, shipment and invoice as
[Lucide](https://lucide.dev) icons (ISC) whose lines slowly move between three
layouts (`process-flow.svg`, SMIL; `process-flow-still.svg` under
`prefers-reduced-motion`). It inherits `keycloak.v2` and only adds local CSS,
SVGs, the footer hook (`footer.ftl`) and EN/DE texts; Keycloak supplies the
templates, translations, recovery and required-action screens. It contains no
authentication configuration.

It is the default for every `nabsctl init` installation: `compose.yaml` mounts
it into Keycloak, and the realm that `nabsctl init` writes
(`crates/nabsctl/src/stack/generate.rs`) sets `loginTheme: nabs-v1`. To go
back to Keycloak's own theme, choose `keycloak.v2` under Realm settings →
Themes in the Keycloak admin console.

`themes/nabs-demo-v1` extends it for a public demo: its `login.ftl` (Keycloak
26.8.2's `keycloak.v2` template plus one block) shows a hint card with "Demo access: USER /
PASSWORD", "Data resets every night." and a "Sign in as demo" button that fills in the normal form and
submits it. The account comes from the realm attributes
`nabsPublicDemoUsername` and `nabsPublicDemoPassword`; without them the
block is hidden. Only `nabsctl demo-data` selects this theme and sets them, for a
`public_demo` user on a disposable deployment (see
[operations](../../docs/operations.md)). Compare `login.ftl` with the new
`keycloak.v2` one when Keycloak is updated.

The nabs-v1 files come from the core repository
([`e6cbbd1`](https://github.com/notbs-org/core/tree/e6cbbd1b7d1e3123eae76d59e3f5396799d10f54/infrastructure/keycloak/themes/nabs-v1))
and are licensed under [Apache-2.0](../../LICENSE).

## Browser test

On a disposable Linux amd64 host with Docker Engine 28+, Node `24.22.3`,
Python 3, OpenSSL and Playwright's Chromium dependencies, from the repository
root:

```sh
(cd tests/integration/keycloak-theme && npm ci && npx --no-install playwright install chromium)
sh tests/integration/keycloak-theme.sh
```

The script builds Keycloak from
[`../preview-identity/Dockerfile`](../preview-identity/Dockerfile), starts a
fresh `theme-check` realm on `127.0.0.1:29443` with a callback on
`127.0.0.1:29444` (override with `NABS_THEME_PORT` and
`NABS_THEME_CALLBACK_PORT`), and removes its container, volumes and fixture
files afterwards. Screenshots go to
`tests/integration/keycloak-theme/test-results/`.

It checks English sign-in and local assets, rejected credentials, the S256
authorization-code redirect, German at 320 px, keyboard focus, axe, password
recovery and required password update. It does not exchange the code, send
mail or test MFA/passkeys.

[`keycloak-theme-rehearsal.yml`](../../.github/workflows/keycloak-theme-rehearsal.yml)
runs the same test on pull requests that touch the theme.
