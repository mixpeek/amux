# A local microVM for throwaway code runs

Research note for item 18 of the Athena comparison
(`athena-vs-amux-2026-12-20.md`, MSG-159163). Nothing was downloaded or installed
for it. Facts about libkrun and microsandbox come from their public descriptions
and from Athena's bundle (`Helpers/microsandbox/msb`, `libkrunfw.5.dylib`, guest
`node:22-bookworm` plus Bun, a pinned `VM_IMAGE`, a 15 minute idle stop). They were
not measured on this Mac.

## The question

Should amux run short, untrusted code (a script a model wrote, a package's install
step, a repro) inside a local microVM, as Athena does, beside the options it has?

## What amux has today

| Option | Isolation | Start | Where | Fits |
|---|---|---|---|---|
| CLI sandbox (`api/cli_sandbox.rs`) | Seatbelt on macOS, bwrap on Linux, from the worker's capabilities; same kernel | none (wraps each shell) | this Mac | confining a worker's own shell: folders, secrets, home credential files, network domains |
| Customer boundary (`api/customer_isolation.rs`) | mount namespace (bwrap) or a docker container per boundary | seconds | this Mac or Linux host | keeping one customer's worker out of another's files |
| Colima VMs | a Linux VM on Apple's Virtualization framework, docker inside | 10 to 30 s cold | this Mac (already installed; several profiles exist, all stopped when checked) | anything that needs Linux or docker locally |
| amux box (`docs/design/amux-box.md`) | a whole cloud machine, its own service account, no public IP | about a minute | GCP | long or heavy runs, GPUs, anything that should not touch this Mac |

## What a libkrun microVM adds

libkrun is a library VMM: the host process links it and the guest kernel ships as a
library (`libkrunfw`). On Apple silicon it uses Hypervisor.framework. microsandbox
wraps it with an `msb` CLI and server that boot OCI images. Claimed properties:

- a separate guest kernel, so a kernel or container escape is still inside a VM;
- boot in well under a second, so one VM per run is affordable;
- a folder shared over virtio-fs, and network through the host's sockets (TSI) or a
  user-mode stack.

## Comparison for "run this throwaway code"

| | libkrun / microsandbox | Colima (have it) | Apple `container` (macOS 26) | CLI sandbox (have it) | amux box (have it) |
|---|---|---|---|---|---|
| Kernel boundary | yes | yes (one VM shared by all containers in it) | yes, one VM per container | no | yes, separate machine |
| Cold start | sub-second (claimed) | tens of seconds for the VM, then fast | about a second (claimed) | none | about a minute |
| New software on this Mac | yes: a VMM dylib, a guest kernel, an image store, a daemon | no | the OS ships the framework; the `container` CLI would need installing | no | no |
| Linux only guest | yes | yes | yes | n/a | n/a |
| Cost | local CPU and memory | local | local | none | cloud spend |
| Supervision amux must add | lifecycle, idle stop, image pinning, cleanup, crash recovery | same, partly done by colima | same | none | done |

## Recommendation: no, not now

1. **The gap is narrow.** The risky part of a model's throwaway run on this Mac is
   reading credentials and other workers' files, and the CLI sandbox now covers that
   (including the home credential deny list added with this note). Work that needs a
   real kernel boundary or Linux already has Colima locally and amux box remotely.
2. **It is a third runtime to supervise.** Every durable harness feature owes crash
   recovery (`docs/harness-recovery.md`): a VM killed mid-run, an orphaned disk, a
   stuck idle timer. amux already carries that cost for tmux workers and boxes.
3. **The operating system is catching up.** macOS 26 runs each Linux container in its
   own lightweight VM through Apple's Containerization framework. If a per-run VM
   becomes worth having, that is the path with no third-party hypervisor on the
   owner's Mac, and it should be measured first (start time, memory per VM, folder
   sharing speed) before any code.

Revisit when one of these is true: a worker type routinely runs code nobody reviewed
(package installs from untrusted sources, user-uploaded scripts), the CLI sandbox
misses a class of escape that a VM would stop, or the owner wants amux box's
"throwaway machine" without the cloud. The first step then is a measured prototype
on Apple `container` behind a scope key, reported like `cli_sandbox` (mode, runtime
check, counters with `measured` and `n_considered`).
