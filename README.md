# Modkist

Modkist is a desktop mod manager for Zeepkist. It installs mods from [mod.io](https://mod.io), manages BepInEx, and supports local sideload files.

The app uses Tauri 2, Nuxt 4 (Vue), and Rust.

## Features

- Browse, install, and update mods from mod.io.
- Install and manage BepInEx in the Zeepkist game directory.
- Switch mod profiles.
- Sideload local `.dll`, `.zeeplevel`, and `.zip` files.
- Detect Zeepkist from Steam or from a Wine prefix.
- Launch Zeepkist from the app.
- Check GitHub Releases on startup and install app updates in the background.

## Requirements

You need:

- Node.js 20 or later
- Rust, at the version pinned in `src-tauri/rust-toolchain.toml`. With [rustup](https://rustup.rs) (any version except 1.28.0), cargo installs and uses that version on its own when you build in `src-tauri`. CI, Build, and Release use the same file, so a new stable Rust release does not change their compiler. To bump it, change `channel` to the new version in its own pull request, and fix any new clippy or rustfmt findings in that pull request.
- A mod.io game API key and game ID for Zeepkist
- Zeepkist installed (Steam app ID `1440670`)

On Linux, install the system packages that Tauri needs for your distribution. See the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/).

## Get started

1. Clone this repository.
2. Copy `.env.example` to `.env`.
3. Set `MODIO_API_KEY` and `MODIO_GAME_ID` in `.env`.
4. Run `npm install`.
5. Run `npm run tauri dev`.

The app window opens. If the setup page asks for a path, select your Zeepkist directory. If you need subscriptions or account features, sign in with mod.io.

## Configuration

Modkist reads these values from `.env` or from the environment:

| Variable | Required | Purpose |
| --- | --- | --- |
| `MODIO_API_KEY` | Yes | Game API key from the mod.io dashboard |
| `MODIO_GAME_ID` | Yes | Numeric game ID from the mod.io dashboard |
| `MODIO_API_HOST` | No | Custom API host from the game dashboard |
| `MODIO_USE_TEST_ENV` | No | Set to `true` to use `api.test.mod.io` |
| `RUST_LOG` | No | Rust log level for `tauri dev` |
| `SENTRY_DSN` | No | Sentry DSN for error reports |

Use the game API key from your game dashboard on mod.io. Do not use the personal read-only key from https://mod.io/me/access.

Release builds embed `MODIO_API_KEY`, `MODIO_GAME_ID`, and `SENTRY_DSN` at compile time. Dev mode reads `.env` at runtime.

## Scripts

| Command | Action |
| --- | --- |
| `npm run tauri dev` | Run the desktop app in development mode |
| `npm run tauri build` | Build installers for the current platform |
| `npm run typecheck` | Run the TypeScript type check |
| `npm run test:scripts` | Run the tests for the release scripts in `.github/scripts/` |
| `cd src-tauri && cargo test` | Run the Rust tests |
| `cd src-tauri && cargo clippy --all-targets --locked -- -D warnings` | Run clippy as CI does |
| `cd src-tauri && cargo fmt --check` | Check the Rust formatting as CI does (`cargo fmt` fixes it) |

`vue-router` is a direct devDependency so that the type check can find the Volar plugin Nuxt adds (`vue-router/volar/sfc-route-blocks`). Keep its version range on the same major as the one Nuxt depends on. When you upgrade Nuxt, update it too. `npm ls vue-router` should show one copy.

## CI builds

GitHub Actions has four workflows:

- **CI** — runs on every pull request to `main` and every push to `main`. Runs the type check, the release script tests, the Rust tests, the Rust formatting check (`cargo fmt --check`, so unformatted Rust code fails the run), and clippy (`cargo clippy --all-targets --locked -- -D warnings`, so any clippy warning fails the run). Clippy runs on Linux, Windows, and macOS, so code that only builds on one platform is linted too. The other checks run on Linux only. Needs no secrets.
- **Build** — manual builds for macOS, Windows, and Linux. Bundles appear as workflow artifacts.
- **Release** — version bump, git tag, GitHub release, installer upload, and updater manifests. Linux releases are AppImage, deb, and rpm.
- **Sentry Issues** — every 30 minutes, opens a GitHub issue (label `sentry`) for each new GlitchTip issue and comments the latest event's JSON on it, with personal data removed. Issues last seen in a release older than `MIN_RELEASE` (set in the workflow) are skipped. Needs the secret `SENTRY_AUTH_TOKEN` (a read-only GlitchTip API token: `project:read`, `event:read`, `org:read`) and the repository variables `SENTRY_HOST` (the GlitchTip URL), `SENTRY_ORG` and `SENTRY_PROJECTS`.

Build and Release need the repository secrets `MODIO_API_KEY` and `MODIO_GAME_ID`. `SENTRY_DSN` is optional.

App auto-update also needs `TAURI_SIGNING_PRIVATE_KEY`. Generate a minisign keypair with `npm run tauri signer generate -- -w ~/.tauri/modkist.key --ci -p ""`, then paste the private key into that GitHub secret. If the key has a password, also set `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`. The public key is already in `src-tauri/tauri.conf.json`. Losing the private key means existing installs cannot receive updates.

Local `npm run tauri build` needs the same private key in `TAURI_SIGNING_PRIVATE_KEY` or `TAURI_SIGNING_PRIVATE_KEY_PATH`. `.env` files are ignored for signing.
