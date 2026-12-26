# Releasing trames-run

`trames-run` distributes self-contained static Linux musl archives for `amd64`
and `aarch64`. Each archive bundles `bin/trames-run` (Hosted default with the
embedded Guest kernel), `bin/trames-run-guest` (Guest launcher), `manifest.json`,
product documentation, and third-party license notices.

## 1. Verify the checkout and Runtime pin

Start from a clean commit on `main` with `runtime` initialized at the pinned
revision in `runtime-version.json`:

```sh
git status --short
python3 scripts/check-pin.py
cargo test --workspace --locked
```

## 2. Build both static musl targets

On Linux (or using a configured musl cross-compilation toolchain), build the
guest CLI, embedded freestanding Guest kernel, and release executable for each
architecture:

```sh
for arch in amd64 aarch64; do
  case "$arch" in
    amd64) target=x86_64-unknown-linux-musl ;;
    aarch64) target=aarch64-unknown-linux-musl ;;
  esac
  python3 runtime/scripts/build-guest-cli.py --arch "$arch"
  python3 scripts/build-guest.py --arch "$arch"
  cargo build --locked --release --target "$target"
done
```

Validate both release executables on matching Linux KVM hosts (see
[README.md](README.md#validation-and-scope) and
[docs/validation/oci-database-20261226.md](docs/validation/oci-database-20261226.md)).

## 3. Package and verify archives

Run `scripts/package.py` from the clean release commit (so `manifest.json`
records `"modified": false` and the exact commit SHA):

```sh
python3 scripts/package.py --binary target/x86_64-unknown-linux-musl/release/trames-run
python3 scripts/package.py --binary target/aarch64-unknown-linux-musl/release/trames-run
(
  cd target/dist
  cat trames-run-linux-aarch64.tar.gz.sha256 trames-run-linux-amd64.tar.gz.sha256 > SHA256SUMS
  sha256sum -c SHA256SUMS
)
```

Verify that `manifest.json` inside each tarball reports `"modified": false` and
matches the validated `binary_sha256`, `guest_image_sha256`, and
`runtime_revision`.

## 4. Tag and publish a GitHub Release

Update `[workspace.package].version` in `Cargo.toml` when cutting a new version
and refresh `Cargo.lock` if needed, then tag and publish:

```sh
version="0.1.0"
git tag "v$version"
git push origin main "v$version"
gh release create "v$version" \
  target/dist/trames-run-linux-amd64.tar.gz \
  target/dist/trames-run-linux-amd64.tar.gz.sha256 \
  target/dist/trames-run-linux-aarch64.tar.gz \
  target/dist/trames-run-linux-aarch64.tar.gz.sha256 \
  target/dist/SHA256SUMS \
  --title "trames-run v$version" \
  --notes-file <release-notes.md>
```
