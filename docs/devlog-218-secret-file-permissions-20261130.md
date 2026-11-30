# devlog-218: private secret files for the validator key, P2P key and keystore

Date: 2026-11-30. Branch `fix/secret-file-perms`, on main b549b3f.

## Background

Before the testnet cutover, n42-rs found that its validator took the BLS secret as a command-line flag, which every user on the host can read through `ps` and `/proc/<pid>/cmdline`. The coordinator asked every client to run the same check.

What n42-26 had on main:

- No secret reaches argv. The BLS key, the P2P key, the keystore password and the RPC admin token are all read from environment variables. `/proc/<pid>/environ` is mode 0400, so only the same uid and root can read it.
- `N42_VALIDATOR_KEY` and `N42_P2P_KEY` accept `@<path>` (since the gov5 qualification work). The file was read without any permission or owner check.
- `N42_KEYSTORE_PATH` was read the same way. `Keystore::save` wrote with the default umask, typically 0644.
- `N42_KEYSTORE_PASSWORD` could only be inline in the environment.
- No secret reaches logs:
  - the `BlsSecretKey` Debug output prints only the public key;
  - errors name the variable and path, never the value;
  - the 150 kept mixed-round logs contain neither the member BLS keys nor the P2P keys.

## Change

New module `bin/n42-node/src/secret_file.rs`:

- `read_private_file(label, path)` opens the file and checks the open handle (`File::metadata`), so the checked file is the one that is read. It refuses:
  - anything that is not a regular file (a symlink is checked at its target);
  - any group or other permission bit (`mode & 0o077 != 0`), so 0600 and 0400 are accepted;
  - an owner other than the effective uid (`libc::geteuid`).
  The error names the path, the mode or uid and `chmod 600`, never the contents.
- `resolve_secret(variable, configured)`: `@<path>` reads a private file, dropping one trailing line break; any other value is the secret itself. It also reports which form was used.

Callers:

- `read_secret_hex` (`N42_VALIDATOR_KEY`, `N42_P2P_KEY`) goes through `resolve_secret`. An inline value logs a WARN that the key is in the environment. Before, only the BLS key warned; now the P2P key does too.
- `N42_KEYSTORE_PASSWORD` accepts `@<path>`, and an inline password logs the same WARN.
- `Keystore::load` reads through `read_private_file`. `Keystore::save` creates the file 0600 and tightens an existing file before writing.
- On non-unix targets only the regular-file check applies (no uid there). `libc` is a `cfg(unix)` dependency of `n42-node-bin`.

Not changed:

- Inline env values still work. Tests, the e2e harness and the matrix launchers use them; they only log a WARN.
- The random-key fallback when no key is configured.
- `N42_ADMIN_TOKEN`.
- reth's own flags.
- The wire format: no protocol change, so no mixed round is needed.

Alternatives considered:

- A separate `N42_KEYSTORE_PASSWORD_FILE` variable. Rejected: the key variables already use `@<path>`, and one form is easier to document. A literal password that starts with `@` now has to go in a file.
- Refuse inline env values outside tests. Rejected for now: the test harnesses depend on them, and environ is not world-readable.

Operational note: `scripts/gov5-*-qualification.sh` pass gov5 key files through `@`. If such a file is group- or world-readable, the node now refuses to start until it is `chmod 600`.

## Tests

- `secret_file`:
  - 0600 and 0400 files are read;
  - 0644, 0640, 0604, 0660 and 0602 files are refused, and the error does not contain the contents;
  - another uid, a directory, and a symlink to an open file are refused;
  - `resolve_secret` handles inline values, `@`, an empty file and a CRLF ending.
- `keystore`: `save` tightens an existing 0644 file to 0600; `load` refuses 0640.
- `main.rs`: `read_secret_hex` refuses a 0644 key file without echoing the key.
- `cargo clippy -p n42-node-bin --all-targets -D warnings` is clean.

## Single-node run

Binary `n42-node-secret-wip`, sha256 91016f95…9c75. It is a release build of this branch, and its strings contain the new refusal text.

The run used chain 4242, one validator (deterministic key 0) and a legacy genesis. Each case ran to height 5 and was then stopped with SIGTERM, or was expected to exit. Logs are in `/data/n42-build/secret-n42-26/*.log`.

| Case | Result |
|------|--------|
| `N42_VALIDATOR_KEY=@bls.hex` (0600) | height 5 |
| `N42_VALIDATOR_KEY=@bls-open.hex` (0644) | exit 1: `... has mode 644; group and others must have no access (chmod 600)` |
| inline `N42_VALIDATOR_KEY` | height 5, WARN `holds the key inline in the environment` |
| keystore 0600 + `N42_KEYSTORE_PASSWORD=@pw` (0600) | height 5 |
| keystore 0600 + password file 0640 | exit 1, refused |
| keystore 0644 + password file 0600 | exit 1, refused |
| keystore 0600 + inline password | height 5, WARN |

None of the logs contains the key hex or the password.

The keystores were written by a Python scrypt + AES-256-GCM script in the same format as `Keystore`, which also confirms the format can be produced outside the node.

Seen in every run, including the main binary (ef7b0fc): reth logs 5× `ERROR ... Receipt root task dropped sender without result` on a single-node leader. It predates this change and is unrelated to it.

## Status

- [x] Private-file check for the key files, the keystore and the password file
- [x] `@file` for `N42_KEYSTORE_PASSWORD`
- [x] WARN for inline env secrets
- [x] Unit tests, clippy, single-node run
- [x] Profile-1 validator without a key refused (see below)
- [x] PR merge (owner's go)

## Addendum: no random-key fallback on Profile 1

With no key configured, the node used to fall back to a random BLS key, logging only a "dev mode" WARN.

- On Profile 1 that key is in no validator set, so a mis-configured validator started as a non-voting joiner. The live quorum margin shrank, and nothing failed.
- `ensure_random_key_allowed(profile1, observer)` now refuses that case: exit 1 with `no validator key configured on a Profile-1 genesis: set N42_VALIDATOR_KEY=@<file> or N42_KEYSTORE_PATH (...), or N42_FOLLOWER_MODE=1 for a non-voting node`.
- Followers (their own branch, before the fallback), observers and legacy (dev) geneses keep the random key.
- Unit test: `a_profile1_validator_without_a_key_is_refused`.
- Run on the P1 genesis of the QMDB A/B check: with no key, exit 1 with that message; with `N42_FOLLOWER_MODE=1`, the node started as a follower and exited 2 s after SIGTERM.
- The rule came from n42-58's cutover review. The owner approved it inside #89.

## Follow-up

- A key tool (generate a BLS key, write a 0600 hex file or a keystore) could replace the hand-made files.
