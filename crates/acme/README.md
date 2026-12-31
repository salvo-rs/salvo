<div align="center">
<p><img alt="Salvo" width="132" style="max-width:40%;min-width:60px;" src="https://salvo.rs/images/logo-text.svg" /></p>
<p>
    <a href="https://github.com/salvo-rs/salvo/blob/main/README.md">English</a>&nbsp;&nbsp;
    <a href="https://github.com/salvo-rs/salvo/blob/main/README.zh.md">简体中文</a>&nbsp;&nbsp;
    <a href="https://github.com/salvo-rs/salvo/blob/main/README.zh-hant.md">繁體中文</a>
</p>
<p>
<a href="https://github.com/salvo-rs/salvo/actions">
    <img alt="build status" src="https://github.com/salvo-rs/salvo/workflows/ci-linux/badge.svg" />
</a>
<a href="https://github.com/salvo-rs/salvo/actions">
    <img alt="build status" src="https://github.com/salvo-rs/salvo/workflows/ci-macos/badge.svg" />
</a>
<a href="https://github.com/salvo-rs/salvo/actions">
    <img alt="build status" src="https://github.com/salvo-rs/salvo/workflows/ci-windows/badge.svg" />
</a>
<br>
<a href="https://discord.gg/G8KfmS6ByH">
    <img src="https://img.shields.io/discord/1041442427006890014.svg?logo=discord">
</a>
<a href="https://crates.io/crates/salvo"><img alt="crates.io" src="https://img.shields.io/crates/v/salvo" /></a>
<a href="https://docs.rs/salvo"><img alt="Documentation" src="https://img.shields.io/docsrs/salvo.svg" /></a>
<a href="https://github.com/rust-secure-code/safety-dance/"><img alt="unsafe forbidden" src="https://img.shields.io/badge/unsafe-forbidden-success.svg" /></a>
<a href="https://github.com/rust-lang/rust/releases/tag/1.100.0"><img alt="Rust Version" src="https://img.shields.io/badge/rust-1.100%2B-blue" /></a>
<br>
<a href="https://salvo.rs">
    <img alt="Website" src="https://img.shields.io/badge/https-salvo.rs-%23f00" />
</a>
<a href="https://codecov.io/gh/salvo-rs/salvo"><img alt="codecov" src="https://codecov.io/gh/salvo-rs/salvo/branch/main/graph/badge.svg" /></a>
<a href="https://crates.io/crates/salvo"><img alt="Download" src="https://img.shields.io/crates/d/salvo.svg" /></a>
<img alt="License" src="https://img.shields.io/crates/l/salvo.svg" />
</p>
</div>

Salvo is an extremely simple and powerful Rust web backend framework. Only basic Rust knowledge is required to develop backend services.

# salvo-acme

Automatic HTTPS/TLS certificate management for Salvo via the ACME protocol, powered by [`certon`](https://crates.io/crates/certon).

This is an official crate, so you can enable it in `Cargo.toml` like this:

```toml
salvo = { version = "*", features = ["acme"] }
```

## In-Memory Certificate Cache Capacity

`AcmeConfig::cache_capacity` and `AcmeListenerBuilder::cache_capacity` configure the maximum number of certificates retained in `certon`'s in-memory `CertCache`:

- **Default & `0` (unlimited)**: Defaults to `0` (unlimited capacity, no capacity-based eviction). Passing `0` explicitly also disables eviction limits.
- **Evictable scope**: Eviction applies exclusively to **managed** certificates (`managed = true`) in the in-memory `CertCache`. When `capacity > 0` and the cache is full, `certon` uses Clock (second-chance) eviction, evicting On-Demand TLS certificates (issued at handshake time via `OnDemandConfig`) before pre-configured statically managed ACME domains (`domains` / `add_domain`). When no On-Demand entry is available to evict, Clock second-chance prefers unreferenced statically managed entries first (clearing `referenced` bits on the first sweep and evicting on the second sweep if all candidates were recently referenced). Persisted certificates and private keys in `Storage` (such as `FileStorage` at `cache_path`) are **never** deleted when evicted from memory and are reloaded from storage on demand without re-issuing from the CA.
- **Sizing for static domains**: To keep all pre-configured static `domains` permanently resident in memory (avoiding cache-miss reload handshakes and keeping all static domains continuously in the in-memory renewal loop), set `cache_capacity` to `0` (unlimited), `>= domains.len()` (without On-Demand TLS), or `>= domains.len() + 1` (when combined with `OnDemandConfig`). When `0 < cache_capacity <= domains.len()`, an evicted static domain's persisted certificate in `Storage` is preserved and reloaded into memory in the background on a subsequent TLS handshake for that domain without CA re-issuance.
- **When total cached certificates may exceed `cache_capacity`**: Unmanaged static certificates (`managed = false`, such as certificates manually imported into `CertCache`) are **protected** from eviction. If protected unmanaged certificates alone exceed `cache_capacity`, all of them stay resident; additionally, when all resident entries at or above `cache_capacity` are protected unmanaged certificates, a subsequent managed or On-Demand admission can still add one evictable managed entry (`unmanaged_count + 1`), while further managed admissions evict from the managed pool without removing protected entries.

## Key Directory Access Boundaries & Deployment Verification

When [`cache_path`](https://docs.rs/salvo-acme/latest/salvo_acme/struct.AcmeConfig.html#method.cache_path) is configured, `salvo-acme` persists ACME account private keys, certificate private keys (`.key`), certificates (`.crt`), and advisory lock files through `certon::FileStorage`. On Unix, `FileStorage` creates directories with mode `0700` and private keys/lock files with mode `0600`, while ancestor directories retain their existing permissions; on Windows, ACLs must be configured by the operator on the cache directory before first startup.

Follow and verify all four deployment boundaries below:

### 1. Dedicated Service Account & Restricted Root Directory

Never place `cache_path` inside `/tmp`, `%TEMP%`, or any shared/untrusted directory tree (`FileStorage` rejects lexical traversal keys, but OS filesystem calls do not confine an attacker who can replace symlinks, junctions, or ancestor directories).

- **Unix (Linux / macOS)**: Create `cache_path` under root- or service-owned non-world-writable ancestors, owned by the dedicated service account with mode `0700`:
  ```sh
  install -d -m 0700 -o salvo-svc -g salvo-svc /var/lib/salvo-svc/acme
  ```
- **Windows**: Create `cache_path`, strip inherited broad principals (`BUILTIN\Users`, `Authenticated Users`, `Everyone`), and grant inheritable full control `(OI)(CI)F` only to the dedicated service account, `SYSTEM`, and `Administrators`:
  ```powershell
  New-Item -ItemType Directory -Force -Path "C:\ProgramData\salvo-svc\acme" | Out-Null
  icacls "C:\ProgramData\salvo-svc\acme" /inheritance:r /grant:r `
    "<ServiceAccount>:(OI)(CI)F" `
    "SYSTEM:(OI)(CI)F" `
    "Administrators:(OI)(CI)F"
  ```
  (On localized Windows installations, well-known SIDs `*S-1-5-18:(OI)(CI)F` for `SYSTEM` and `*S-1-5-32-544:(OI)(CI)F` for `Administrators` can be used in place of localized account names.)

### 2. Directory Inheritance (`certificates/`, `acme/`, `locks/`)

During startup and issuance, `FileStorage` creates nested `certificates/`, `acme/` (ACME account registrations and private keys under `acme/<issuer>/users/...`), and `locks/` subdirectories beneath `cache_path`:

- On **Unix**, verify newly created subdirectories carry mode `0700` (`drwx------`) and `locks/*.lock` files carry `0600`.
- On **Windows**, `(OI)` (Object Inherit) and `(CI)` (Container Inherit) on the root `cache_path` ensure every newly created `certificates\`, `acme\`, and `locks\` subdirectory inherits `(I)(OI)(CI)(F)` for `<ServiceAccount>`, `SYSTEM`, and `Administrators` only, with no `BUILTIN\Users` or `Authenticated Users` ACEs.

### 3. Temporary Staging Files (`.certon-write-*.tmp`) Before Atomic Rename

`FileStorage` writes private keys atomically by creating a sibling `.certon-write-<random>.tmp` file in the destination directory, syncing it, and renaming it over the target `.key`:

- On **Unix**, staging files for `.key` entries are created via `OpenOptions` with `create_new(true)` and mode `0600` before any key material is written.
- On **Windows**, staging files are created inside the same destination subdirectory and inherit the directory's private `(OI)(CI)` DACL from creation time, preventing local disclosure prior to rename.

### 4. Post-Issuance & Post-Rotation Verification (Service Account vs. Unrelated Account)

Because certificate renewal and key rotation replace `.key` files with brand-new `.certon-write-*.tmp` inodes via atomic rename, file-only ACL tweaks that are not backed by directory `(OI)(CI)` inheritance would be lost on renewal. Verify **both** after initial issuance and after forcing a renewal/key rotation:

- **Service account verification (must read, write, and rotate)**:
  - Unix:
    ```sh
    sudo -u salvo-svc sh -c '
      found=0
      for f in /var/lib/salvo-svc/acme/certificates/*/*/*.key; do
        [ -e "$f" ] || continue
        test -r "$f" || exit 1
        found=1
      done
      [ "$found" -eq 1 ] &&
      touch /var/lib/salvo-svc/acme/.write-check &&
      rm /var/lib/salvo-svc/acme/.write-check
    '
    ```
  - Windows (run under `<ServiceAccount>`, e.g. via `PsExec -u "<ServiceAccount>"` or a service check task): verify reading `certificates\*\*\*.key` and writing/renaming a probe file inside `cache_path` succeed, and inspect `icacls "C:\ProgramData\salvo-svc\acme\certificates" /t` to confirm rotated `.key` files carry `(I)(F)` only for `<ServiceAccount>`, `SYSTEM`, and `Administrators`.
- **Unrelated ordinary account verification (must be denied)**:
  - Unix (using an unprivileged non-service account such as `nobody` or `acme-audit`; avoid outer-shell globs beneath restricted directories):
    ```sh
    # Both commands must fail with "Permission denied" (not "No such file or directory"):
    sudo -u nobody ls /var/lib/salvo-svc/acme
    sudo -u nobody cat /var/lib/salvo-svc/acme/certificates/<issuer>/<domain>/<domain>.key
    ```
  - Windows (run as a standard local user not in `Administrators` and distinct from `<ServiceAccount>`):
    ```powershell
    # Both directory listing and reading any .key or .certon-write-*.tmp file must fail with AccessDenied:
    Get-ChildItem "C:\ProgramData\salvo-svc\acme"
    Get-Content "C:\ProgramData\salvo-svc\acme\certificates\<issuer>\<domain>\<domain>.key"
    ```


## Documentation & Resources

- [API Documentation](https://docs.rs/salvo-acme)
- [Example Projects](https://github.com/salvo-rs/salvo/tree/main/examples)


## ☕ Donate

Salvo is an open source project. If you want to support Salvo, you can ☕ [**buy me a coffee here**](https://ko-fi.com/chrislearn).

## ⚠️ License

Salvo is licensed under [Apache License, Version 2.0](LICENSE) ([http://www.apache.org/licenses/LICENSE-2.0](http://www.apache.org/licenses/LICENSE-2.0)).
