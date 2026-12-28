# ADR-0157: The node API takes user-data, and the node keeps it in memory

- **Status:** **Proposed** (2026-12-28), built and tested. Awaits the owner's decision. Measured
  through the node API on libvirt 10.0, emulated without KVM: the content was found nowhere under the
  state root, `/tmp`, `/var`, `/root` or `/etc`, and cloud-init 26.2 read the seed and made the account.
  With the real Cloud Hypervisor v53.0 on aarch64, as an ordinary user: it opened the seed in memory,
  the content was in no file of the state root or the journal, a stop replaced the seed and freed the
  memory, a delete freed it too. Its kernel was loaded directly in some of those runs, not by the
  firmware. **Not measured: a guest that boots to the end**, so the script running once, and not again
  after a reboot, rests on cloud-init's own rule. The nested KVM of a busy Mac never got past the kernel.
- **Date:** 2026-12-28
- **Deciders:** Walter Angolar (owner)
- **Relates to:** ADR-0042 (operations and replays), ADR-0098 (authorization), ADR-0151 (suspend),
  ADR-0107 (Proposed; this change is additive under it).

## Context

`CreateVirtualMachine` has `cloud_init.user_data` and refuses it. Without it a client can give a VM a
hostname and SSH keys, and nothing to run at its first boot.

The refusal was about files: the engine takes user-data as a path, and an interface must not read a
path for its caller. Content in the request has no such problem. It has another one. User-data carries
passwords and tokens, and the engine's seed is written in clear beside the VM's disk, for as long as
the VM exists: `user-data` and `seed.iso`. And a create that is retried is recognized by a 64-bit hash
of its content without a key, which lets who reads it confirm a guess.

## Decision

**D1. `user_data` is accepted: text, up to 64 KiB,** in one of the forms cloud-init knows by its first
line (`#cloud-config`, `#!`, `#cloud-boothook`, `#include`, `#cloud-config-archive`, `#part-handler`,
`## template:`). Anything else is `INVALID_ARGUMENT`: cloud-init would ignore it without a word.
`user`, a new field, names the account of the keys; it was always `delonix`.

**D2. It is added to the engine's own data, and wins.** The guest gets two parts. A top-level key the
client writes (`users`, `bootcmd`) replaces the engine's whole; everything else stays.

**D3. On the node it exists only in memory.** The seed that carries it is built and kept in a new
directory, readable by its owner, on the `tmpfs` at `/dev/shm`. Not under `/run`: Cloud Hypervisor
is started where the engine's network lives, and that place has an empty `/run` of its own. The
filesystem is checked, not assumed, and without it the create fails (`DX-6516`): never on disk
instead. What stays beside the VM is a link. Neither the record, the operation, a log
nor a backup carries the content, and no read returns it.

**D4. It is for the first boot.** When the VM stops, the memory is freed and the seed is rebuilt
without it, with the same instance id, so cloud-init does not run a second time. Until then it stays:
the hypervisor reads the file again when the guest reboots.

**D5. A retry is compared with a key.** The digest of the content uses a random key that is itself only
in memory. When the node has rebooted and the key is gone, the rest of the request is compared and the
content is not.

**D6. Local providers only.** A provider with its own storage, and an image that does not run
cloud-init, refuse it.

## Consequences

- **The guest keeps its own copy.** cloud-init writes what it received to `/var/lib/cloud`, on the
  VM's disk, which is a file of the node in clear. This decision keeps the engine from adding a second
  copy; it does not make user-data a safe place for a lasting secret. That takes an encrypted disk, or
  a guest that fetches the secret with a token that expires.
- A `tmpfs` can be swapped. A node that must not write it to disk runs without swap, or with it
  encrypted.
- A node that loses power before the guest read its data has lost them: the VM starts without, and the
  client has to create it again.
- systemd removes what a user has in `/dev/shm` when their last session ends, unless lingering is
  on, as running VMs of a user need anyway.
- `vm create --user-data` is unchanged: a file the operator already has on that disk.

## Left open

- Telling the client that the first boot finished, and whether its data failed.
- A client part that is itself MIME, or compressed.
- The key of an encrypted disk, given with the request.

## Alternatives considered

- **A private file under the state root,** as manifests are. Rejected: it is still in clear on disk,
  and in the backups of that disk.
- **Encrypted on disk with a key in memory.** Rejected: the hypervisor needs a plain file, so the clear
  one would exist all the same.
- **The client's data in place of the engine's,** as `--user-data` does. Rejected: a script alone would
  leave a VM with no account and no key.
