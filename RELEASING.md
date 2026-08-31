# Releasing

Releases are **tag-driven**. CI on `main` only validates. Pushing an annotated
`vX.Y.Z` tag runs `.github/workflows/release.yml`.

## multitrunk (CLI / crates.io)

1. On `main`, bump `version` in `Cargo.toml`.
2. Move `## Unreleased` notes into `## X.Y.Z — …` in `CHANGELOG.md`.
3. Commit, push `main`, then:

   ```bash
   git tag -a "vX.Y.Z" -m "vX.Y.Z"
   git push origin "vX.Y.Z"
   ```

4. The Release workflow:
   - checks `Cargo.toml` matches the tag
   - `cargo publish --locked` (needs repo secret `CARGO_REGISTRY_TOKEN`)
   - creates a GitHub Release

One-time: create a crates.io API token and add it as
`CARGO_REGISTRY_TOKEN` under the repo’s Actions secrets.

## multitrunk-herdr-plugin

1. Bump `version` in **both** `Cargo.toml` and `herdr-plugin.toml` (must match).
2. Update `CHANGELOG.md` the same way.
3. Tag and push `vX.Y.Z` as above.

The Release workflow creates a GitHub Release only (no crates.io). Herdr users
pick up `main` via reinstall, or pin with `--ref vX.Y.Z`.

## Versioning

- **Plugin-only fix** → bump the plugin; do not publish a new `multitrunk` crate.
- **CLI change the plugin relies on** → bump both; note `mt >= X.Y` in the plugin changelog.
- Do not publish crates.io from every merge to `main`.
