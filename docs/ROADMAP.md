# flintvm roadmap

## Public API features for external orchestrators

Orchestrators that drive flintvm (CI systems, agent sandboxes, fleet managers) need
these general features. Ranked by how much they unblock.

1. **Raw guest vsock port access.** PROTOCOL.md §2 (`--vsock-uds`, `CONNECT <port>`,
   `<uds>_<port>`) is a stable public interface, and flintvmd exposes it too:
   `POST /v1/vms/{id}/connect?port=N` upgrades to a raw byte stream. This lets any guest
   agent or protocol run alongside flint-agent.
2. **Snapshot management:** list, inspect, delete and prune snapshots, add labels, and
   fork a snapshot into new VMs with per-VM overrides (name, labels, resources where
   compatible).
3. **Disk image import:** register a prebuilt arm64 ext4 image (with digest, labels and
   arch) and clone it per VM, alongside OCI pulls.
4. **Console log and lifecycle events:** flintvmd owns console capture and emits
   created / started / ready / stopped / exited events (SSE), so supervisors don't
   need to watch processes themselves.
5. **Boot hooks / guest services:** run commands or long-lived services at boot
   (from image metadata or the create request) and detached exec.
6. **Port forwarding API:** `flintvmd` forwards host:port → guest:port as a managed
   resource with a lifecycle tied to the VM.
7. **Labels / metadata** on VMs that survive restarts and filter `list`.
8. **Guest-agnostic clock and RNG refresh after restore:** VMGenID in the VMM plus
   a documented hook, so guests without flint-agent stay safe after forks.
9. **Rich list / info:** state, uptime, resource usage, host capacity.

## Platform

- VMGenID device; diff snapshots by default; snapshot speed.
- Out-of-process network stack so the VMM sandbox can keep its network deny.
- IPv6, IP fragmentation.
- virtiofs host directory sharing (`flintvm run -v ./src:/src`).
- Multi-host placement (optional, outside the core).
