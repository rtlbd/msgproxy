---
name: update-deps
description: Update msgproxy's Rust toolchain, crate dependencies and Docker base images to their latest versions and verify nothing broke. Use when asked to update or upgrade dependencies, Rust, or images, when cargo-deny reports an advisory, or when a new stable Rust ships.
---

# Update the toolchain, crates and images

The project tracks the latest stable releases. Update all three together, then run the `check`
skill.

## 1. Rust toolchain

```bash
curl -sS https://static.rust-lang.org/dist/channel-rust-stable.toml | grep -A1 '^\[pkg.rust\]'
```

Set that version in `rust-toolchain.toml` (`channel = "1.x.y"`) and `rust-version` in `Cargo.toml`
(`"1.x"`). New lints may fire: fix them, do not allow them.

## 2. Crates

See what is behind (`max_stable_version` from crates.io):

```bash
for c in $(cargo metadata --no-deps --format-version 1 | jq -r '.packages[0].dependencies[].name' | sort -u); do
  printf '%-20s %s\n' "$c" "$(curl -sS -H 'User-Agent: msgproxy-deps' https://crates.io/api/v1/crates/$c | jq -r .crate.max_stable_version)"
done
```

- Compatible updates: `cargo update`.
- New major versions: `cargo add <crate>@<version>` keeps the features already listed; then
  read the crate's changelog. A major release can **rename features** (sqlx and reqwest do):
  check `[features]` in `~/.cargo/registry/src/*/<crate>-<version>/Cargo.toml` and fix
  `Cargo.toml` so the same capability stays enabled.
- TLS must stay on rustls with **one** crypto provider (aws-lc-rs for both sqlx and reqwest).
  `cargo tree -i ring` must answer "nothing to print"; `deny.toml` bans OpenSSL.
- When an API changed, read the new source in `~/.cargo/registry/src/` rather than guessing.

Commit `Cargo.toml` and `Cargo.lock` together.

## 3. Docker base images

Both `FROM` lines in `Dockerfile` pin a tag **and** a digest. Get the current digest:

```bash
docker buildx imagetools inspect rust:1.x-slim-trixie --format '{{json .Manifest.Digest}}'
docker buildx imagetools inspect gcr.io/distroless/cc-debian13:nonroot --format '{{json .Manifest.Digest}}'
```

The official `rust` image can lag a new patch release by a few days. Use the `1.x` minor tag;
`rust-toolchain.toml` makes rustup install the exact patch during the build. If Docker Hub
answers `429`, `mirror.gcr.io/library/rust` serves the same digests.

Also bump the PostgreSQL image digest in `compose.yaml` and in the `test` job of
`.github/workflows/ci.yml` together.

## 4. Verify

Run the `check` skill, then build the image:

```bash
docker build -t msgproxy:dev . && docker run --rm msgproxy:dev --version
```

In the PR description, list the updated versions and anything that needed a code change.
