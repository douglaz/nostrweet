# Workflows

| Workflow | Runs on | Purpose |
|----------|---------|---------|
| `ci.yml` | push, PR | Format, clippy, tests, release builds (glibc and static musl), audit |
| `docker.yml` | push, PR, tags | Build the image with Nix, smoke test it, push it to GHCR (not on PRs) |
| `release.yml` | `v*` tags, manual, PRs that change it | GitHub release with binaries and checksums (PRs only build) |
| `nix.yml` | flake changes | Check the flake and the development shell |
| `cargo-deny.yml` | dependency changes, weekly | Licenses, advisories and sources |
| `dependencies.yml` | weekly | Update `flake.lock` and audit crates |
| `check-nix-updates.yml` | scheduled | Report outdated flake inputs |
| `nightly.yml` | daily | Nightly binaries when there were commits |

Run `./scripts/ci-local.sh` before pushing; CI runs the same checks. Tests are offline and need
no secrets.
