# Contributing

## Set up

    git config core.hooksPath .githooks   # once per clone: checks your commit messages
    cargo test                            # never needs the internet or Docker

## Commit messages

Every commit follows [Conventional Commits](https://www.conventionalcommits.org): `type(optional scope): what changed`.

| Type | For |
|---|---|
| `feat` | a new feature |
| `fix` | a bug fix |
| `docs` | documentation only |
| `test` | tests only |
| `refactor` | code change that neither fixes a bug nor adds a feature |
| `perf` | faster or smaller |
| `build` | Cargo, dependencies, release profile |
| `ci` | GitHub Actions |
| `chore` | anything else that does not touch the product |
| `style` | formatting only |
| `revert` | undoing an earlier commit |

A breaking change gets `!` after the type (`feat!: …`) or a `BREAKING CHANGE:` footer. The hook in `.githooks/` and CI both run `scripts/check-commit-msg.sh`.

## Before you push

    cargo fmt --check
    cargo clippy --all-targets -- -D warnings
    cargo test
    node --test review/logic.test.mjs

## The test blog

`dev/wordpress/` is a local WordPress blog in Docker with known answers in `expected.json`:

    dev/wordpress/seed.sh            # http://localhost:8080 (BLOG_PORT=8081 for another port)
    dev/wordpress/api.sh off         # close its REST API (on to open it again)

Tests that need it are `#[ignore]`: `BLOG_PORT=8081 cargo test --release -- --ignored`.

## Releasing

Automatic (semantic release): every push to `main` runs `release.yml` (CI itself runs on every pull request). If a commit since the last tag is a `feat` (minor), `fix` or `perf` (patch), or a breaking change (major), it sets that version in `Cargo.toml` (`scripts/next-version.sh`, `scripts/set-version.sh`), builds and tests every target with it, commits `chore(release): vX.Y.Z`, tags it and publishes the GitHub release: the 5 archives CI built, `SHA256SUMS`, the install scripts (with this repository's name filled in) and notes grouped from the commits (`scripts/release-notes.sh`). Then it installs the release on clean Linux, macOS and Windows runners and runs `pressreel version` and `pressreel status`. Only `docs`, `test`, `ci`… commits: no release. A failed release can be run again: what is done is skipped.

Once per repository:

- Settings > Actions > General > Workflow permissions: read and write (the version commit and tag on `main`; a ruleset on `main` must let GitHub Actions push).

## Never commit

Real blog addresses, videos, images or databases. CI rejects image, video and database files.
