# idevice 0.1.68, changed for SquirCast

The published crate (crates.io 0.1.68, upstream commit `d32c8189c51c2789496b0768039419c3705498c3`,
MIT, see `LICENSE.txt`), taken in through `[patch.crates-io]` in the workspace `Cargo.toml`.
`Cargo.toml.orig` and `Cargo.lock` were left out. Changes:

| File | Change |
|---|---|
| `src/sni.rs` | The device's TLS certificate must carry the public key of `DeviceCertificate` in the pairing record, and the handshake signature is verified. Upstream accepted anything. Adapted from https://github.com/Derrors/idevice, tag `v0.1.68-9` (MIT) |
| `src/provider.rs`, `src/usbmuxd/mod.rs` | `TCP_NODELAY` on the connections to the device and to Apple's device service |
| `Cargo.toml` | Deprecation warnings off |

Tests: `crates/link/src/identity.rs`. When upstream checks the device itself, remove this folder and
the patch entry; the tests must still pass. To update, copy the new crate here and redo the changes.
