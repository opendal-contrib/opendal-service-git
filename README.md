# Apache OpenDAL™ Git Service

[![CI](https://github.com/opendal-contrib/opendal-service-git/actions/workflows/ci.yml/badge.svg)](https://github.com/opendal-contrib/opendal-service-git/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](https://github.com/opendal-contrib/opendal-service-git/blob/main/LICENSE)

> **Note:** This project is maintained by the Apache OpenDAL™ PMC as a community-supported out-of-tree component under `opendal-contrib`. It is developed and released independently outside the Apache Software Foundation (ASF) release process. Apache OpenDAL, OpenDAL, and Apache are trademarks of the Apache Software Foundation.

`opendal-service-git` provides read-only access to a Git repository at a fixed
reference with optional Git LFS resolution. The crate and the `opendal`
`services-git` feature require Rust 1.95 or later.

The service resolves the configured reference once per operator and keeps that
immutable snapshot. It uses a temporary Git object database and does not create
or update a working tree. `HEAD` uses a shallow clone; an explicit branch, tag,
or commit uses a full clone.


## Use with `opendal-core`

Add the split crates directly:

```shell
cargo add opendal-core opendal-service-git
```

Pass a configured builder to `Operator::new`:

```rust
use opendal_core::{Operator, OperatorRegistry, Result};
use opendal_service_git::{register_git_service, Git};

fn build_operator(builder: Git) -> Result<Operator> {
    Operator::new(builder)
}

fn register_service() {
    register_git_service(OperatorRegistry::get());
}
```

Services that use HTTP also require an HTTP transport in `OperationContext`.
The Git fetch uses the transport configured by gix; LFS batch and payload
requests use the composed OpenDAL HTTP transport.

Git fetch and object access use `tokio::task::spawn_blocking`. Run this service
within a Tokio runtime.

## Notes

- A configured reference is resolved once and is not refreshed.
- `resolve_lfs=false` returns the LFS pointer file itself.
- `stat` and `list` set a file's ETag to its Git blob object ID. When LFS
  resolution is enabled, an LFS file's ETag is its LFS sha256 object ID
  instead. Directories have no ETag.
- LFS resolution requires an HTTPS repository URL without userinfo, a query,
  or a fragment. Use the username and password options for authentication.
- Git fetch supports local paths, `file://` URLs, and gix's HTTP(S) transport.
  Configured credentials are not sent over plain HTTP; use HTTPS for
  authenticated remotes.
- LFS payloads are streamed from the composed HTTP transport.
- Repository credentials are not sent to cross-origin LFS download actions.
- Submodule entries return `Unsupported`.
- No language binding is enabled for this service by this crate alone.

## Testing

Run the test suite with:

```shell
cargo test
```

The suite creates disposable Git repositories with the `git` CLI under
temporary directories. The HTTP fixture serves them through `git http-backend`
on an ephemeral loopback port. Tests require `git` on `PATH` (including
`git http-backend`) and need no network access, credentials, tokens, or an
Apache OpenDAL checkout.

The loopback fixture binds `127.0.0.1`. gix's reqwest-based HTTP transport
honors system proxy variables, so when `HTTP_PROXY`, `HTTPS_PROXY`, or
`ALL_PROXY` is set, exclude loopback in `NO_PROXY` (or `no_proxy` when
`NO_PROXY` is unset) while preserving existing exclusions:

```shell
export NO_PROXY="${NO_PROXY:-${no_proxy:-}}"
export NO_PROXY="${NO_PROXY:+$NO_PROXY,}127.0.0.1,localhost"
cargo test --test local_fixture
```

`.env.example` lists the sample `OPENDAL_GIT_*` variables used by OpenDAL's
environment-driven test harness. This crate does not load `.env` files
automatically: pass the values to `Git::default()` or pass the lowercase option
names (`repository`, `username`, `password`, `reference`, `root`,
`resolve_lfs`) to `Operator::via_iter("git", options)`. For a local check, point
`repository` at a temporary repository using a path or `file://` URL and use
`resolve_lfs=false` when reading LFS pointers. LFS resolution requires an
HTTPS repository URL; authenticated remotes also require HTTPS.

## Documentation

- [Service configuration and examples](https://opendal.apache.org/services/git)
- [Rust API documentation](https://docs.rs/opendal-service-git)
- [Apache OpenDAL documentation](https://opendal.apache.org/docs/)

## License

Licensed under the Apache License, Version 2.0. See [LICENSE](https://github.com/opendal-contrib/opendal-service-git/blob/main/LICENSE) and [NOTICE](https://github.com/opendal-contrib/opendal-service-git/blob/main/NOTICE).
